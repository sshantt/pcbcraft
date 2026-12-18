//! Symmetric 16×16 ERC pin-type and hierarchical-interface conflict table editor.
//!
//! Reads directly from the project's live effective [`ConflictTable`] and returns explicit
//! actions (`SetCell` or `Reset`) so the caller always mutates through the shared undoable,
//! revision-checked [`pcbcraft_engine::erc::SET_PIN_CONFLICT`] command.

use egui::{Align2, Color32, CornerRadius, FontId, Sense, Stroke, StrokeKind, Ui, vec2};
use pcbcraft_chrome::{Tokens, automation, shell};
use pcbcraft_engine::{
    erc::{ConflictPair, ConflictSeverity, ConflictTable, ConnectionKind},
    hierarchy::Direction,
    schematic::ElectricalType,
};

/// Preferred dialog width for the 16×16 conflict matrix; `shell::dialog_width` clamps to the viewport.
pub(super) const DIALOG_WIDTH: f32 = 680.0;

/// Width reserved for each row's connection-kind label and short code.
const ROW_HEADER_WIDTH: f32 = 156.0;
/// Size of one square-ish matrix cell button.
const CELL_WIDTH: f32 = 28.0;
const CELL_HEIGHT: f32 = 22.0;
/// Gap between adjacent cells in the matrix.
const CELL_GAP: f32 = 2.0;
/// Extra visual separation between component pin types (11) and hierarchical interfaces (5).
const GROUP_GAP: f32 = 4.0;
/// Index where hierarchical interface directions begin in [`ConnectionKind::ALL`].
const INTERFACE_START: usize = ConnectionKind::PIN_TYPES.len();

/// One explicit user action from the conflict table grid; dispatched by the dialog owner
/// through the shared engine command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    None,
    SetCell(ConflictPair, ConflictSeverity),
    Reset,
}

/// Short header code matching `docs/schematic/erc-pin-conflict-table.md`.
pub(super) fn short_code(kind: ConnectionKind) -> &'static str {
    match kind {
        ConnectionKind::Pin(ElectricalType::Passive) => "PAS",
        ConnectionKind::Pin(ElectricalType::Input) => "IN",
        ConnectionKind::Pin(ElectricalType::Output) => "OUT",
        ConnectionKind::Pin(ElectricalType::Bidirectional) => "IO",
        ConnectionKind::Pin(ElectricalType::PowerIn) => "PIN",
        ConnectionKind::Pin(ElectricalType::PowerOut) => "POU",
        ConnectionKind::Pin(ElectricalType::Unspecified) => "UNS",
        ConnectionKind::Pin(ElectricalType::TriState) => "HIZ",
        ConnectionKind::Pin(ElectricalType::OpenCollector) => "OC",
        ConnectionKind::Pin(ElectricalType::OpenEmitter) => "OE",
        ConnectionKind::Pin(ElectricalType::NoConnect) => "NC",
        ConnectionKind::Interface(Direction::Input) => "iIN",
        ConnectionKind::Interface(Direction::Output) => "iOU",
        ConnectionKind::Interface(Direction::Bidirectional) => "iIO",
        ConnectionKind::Interface(Direction::TriState) => "iHZ",
        ConnectionKind::Interface(Direction::Passive) => "iPA",
    }
}

/// Single-character glyph inside each matrix cell, matching the reference matrix.
fn glyph(severity: ConflictSeverity) -> &'static str {
    match severity {
        ConflictSeverity::Ok => ".",
        ConflictSeverity::Warning => "W",
        ConflictSeverity::Error => "E",
    }
}

/// Accessible label for one `(row, col)` matrix button, unique across all 256 coordinates.
pub(super) fn cell_label(row: ConnectionKind, col: ConnectionKind, severity: ConflictSeverity, customized: bool) -> String {
    if customized {
        format!("{} × {}: {} (customized)", row.label(), col.label(), severity.as_str())
    } else {
        format!("{} × {}: {}", row.label(), col.label(), severity.as_str())
    }
}

/// Blend `base` toward `tint` by `weight` in `[0.0, 1.0]` so severity fills adapt to both themes.
fn blend(base: Color32, tint: Color32, weight: f32) -> Color32 {
    let mix = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * weight).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgb(mix(base.r(), tint.r()), mix(base.g(), tint.g()), mix(base.b(), tint.b()))
}

/// Draw the live conflict table summary, legend and symmetric 16×16 interactive grid.
/// Returns at most one edit action per frame; resetting is handled by the dialog footer.
pub(super) fn show(ui: &mut Ui, table: &ConflictTable, can_edit: bool, read_only: bool, has_view: bool, report_stale: bool) -> Action {
    let t = Tokens::get();
    let customized_count = table.overrides().len();
    if customized_count == 0 {
        ui.label("Customized cells: 0 (default)");
    } else {
        ui.label(format!("Customized cells: {customized_count}"));
    }
    if report_stale {
        ui.label(shell::dim("The conflict table or schematic changed since this check. Run again to refresh."));
    }
    if read_only {
        ui.label(shell::dim("This session is read-only. You can inspect the conflict table but not edit it."));
    } else if !has_view {
        ui.label(shell::dim("Open a schematic view to edit the conflict table or run ERC."));
    }
    ui.horizontal_wrapped(|ui| {
        ui.label(shell::dim(". OK · W Warning · E Error · Accent border = customized · Click a cell to cycle ok → warning → error."));
    });

    let mut action = Action::None;
    egui::ScrollArea::both().id_salt("erc_conflict_matrix").max_height(420.0).show(ui, |ui| {
        ui.spacing_mut().item_spacing = vec2(CELL_GAP, CELL_GAP);
        // Column header row.
        ui.horizontal(|ui| {
            let (corner, _) = ui.allocate_exact_size(vec2(ROW_HEADER_WIDTH, CELL_HEIGHT), Sense::hover());
            ui.painter().text(
                corner.left_center() + vec2(t.space_4, 0.0),
                Align2::LEFT_CENTER,
                "Pin / interface",
                FontId::proportional(t.font_small),
                t.text_dim,
            );
            ui.add_space(t.space_4);
            for (col_index, col) in ConnectionKind::ALL.iter().copied().enumerate() {
                if col_index == INTERFACE_START {
                    ui.add_space(GROUP_GAP);
                }
                let (rect, response) = ui.allocate_exact_size(vec2(CELL_WIDTH, CELL_HEIGHT), Sense::hover());
                ui.painter().text(rect.center(), Align2::CENTER_CENTER, short_code(col), FontId::proportional(t.font_small), t.text_dim);
                response.on_hover_text(format!("{} ({})", col.label(), col.as_str()));
            }
        });

        // 16 data rows covering all 11 pin electrical types and 5 hierarchical interface directions.
        for (row_index, row) in ConnectionKind::ALL.iter().copied().enumerate() {
            if row_index == INTERFACE_START {
                ui.add_space(GROUP_GAP);
            }
            ui.horizontal(|ui| {
                // Row header with full readable label on the left and matching short code on the right.
                let (header_rect, header_response) = ui.allocate_exact_size(vec2(ROW_HEADER_WIDTH, CELL_HEIGHT), Sense::hover());
                let code_width = 28.0;
                let label_max_x = (header_rect.max.x - code_width - t.space_2).max(header_rect.min.x);
                let label_rect = egui::Rect::from_min_max(header_rect.min, egui::pos2(label_max_x, header_rect.max.y));
                let layout = egui::Layout::left_to_right(egui::Align::Center);
                let mut clipped = ui.new_child(egui::UiBuilder::new().max_rect(label_rect).layout(layout));
                clipped.set_clip_rect(label_rect.intersect(ui.clip_rect()));
                let text = egui::RichText::new(row.label()).size(t.font_small).color(t.text);
                clipped.add(egui::Label::new(text).truncate().show_tooltip_when_elided(false));
                ui.painter().text(
                    header_rect.right_center() - vec2(t.space_2, 0.0),
                    Align2::RIGHT_CENTER,
                    short_code(row),
                    FontId::proportional(t.font_small),
                    t.text_dim,
                );
                header_response.on_hover_text(format!("{} ({})", row.label(), row.as_str()));
                ui.add_space(t.space_4);

                for (col_index, col) in ConnectionKind::ALL.iter().copied().enumerate() {
                    if col_index == INTERFACE_START {
                        ui.add_space(GROUP_GAP);
                    }
                    if let Some((pair, next)) = matrix_cell(ui, table, row, col, can_edit, t) {
                        action = Action::SetCell(pair, next);
                    }
                }
            });
        }
    });
    action
}

/// Render one interactive cell at `(row, col)`. Returns `Some((pair, next_severity))` when clicked.
fn matrix_cell(
    ui: &mut Ui,
    table: &ConflictTable,
    row: ConnectionKind,
    col: ConnectionKind,
    can_edit: bool,
    t: Tokens,
) -> Option<(ConflictPair, ConflictSeverity)> {
    let pair = ConflictPair::new(row, col);
    let severity = table.get(row, col);
    let default = ConflictTable::default_cell(row, col);
    let customized = severity != default.severity;
    let label = cell_label(row, col, severity, customized);

    let clicked = ui
        .add_enabled_ui(can_edit, |ui| {
            let (rect, response) = ui.allocate_exact_size(vec2(CELL_WIDTH, CELL_HEIGHT), Sense::click());
            let enabled = ui.is_enabled();
            let hovered = response.hovered();
            let tint_weight = if hovered && enabled {
                0.30
            } else if enabled {
                0.18
            } else {
                0.10
            };
            let (fill, ink) = match severity {
                ConflictSeverity::Ok => {
                    (if hovered && enabled { t.hover } else { t.field }, if enabled { t.text_dim } else { blend(t.field, t.text_dim, 0.5) })
                }
                ConflictSeverity::Warning => {
                    (blend(t.field, t.schematic_highlight, tint_weight), if enabled { t.schematic_highlight } else { t.text_dim })
                }
                ConflictSeverity::Error => (blend(t.field, t.error, tint_weight), if enabled { t.error } else { t.text_dim }),
            };
            let stroke = if response.has_focus() {
                Stroke::new(2.0, t.accent)
            } else if customized {
                Stroke::new(1.5, t.accent)
            } else if row == col {
                Stroke::new(1.0, blend(t.border, t.text_dim, 0.25))
            } else {
                Stroke::new(1.0, t.border)
            };
            let painter = ui.painter();
            painter.rect(rect, CornerRadius::same(t.radius_sm), fill, stroke, StrokeKind::Inside);
            if customized {
                painter.circle_filled(rect.right_top() + vec2(-4.0, 4.0), 2.0, t.accent);
            }
            painter.text(rect.center(), Align2::CENTER_CENTER, glyph(severity), FontId::proportional(t.font_small), ink);

            response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label.clone()));
            automation::publish(ui, &response, format!("erc_conflict_table:{}:{}", row.as_str(), col.as_str()));
            let tooltip = |ui: &mut Ui| {
                ui.strong(format!("{} × {}", row.label(), col.label()));
                ui.label(shell::dim(format!("Key: {}", pair.key())));
                if customized {
                    ui.label(format!("Severity: {} (customized; default: {})", severity.as_str(), default.severity.as_str()));
                } else {
                    ui.label(format!("Severity: {} (default)", severity.as_str()));
                }
                if let Some(reason) = default.reason {
                    ui.label(reason);
                }
                if enabled {
                    ui.label(shell::dim(format!("Click to change to {}.", severity.next().as_str())));
                }
            };
            let response = response.on_hover_ui(tooltip).on_disabled_hover_ui(tooltip);
            response.clicked()
        })
        .inner;

    clicked.then(|| (pair, severity.next()))
}
