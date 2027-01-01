//! Live placement length-limit guide drawn over the PCB canvas.
//!
//! Reads the feasible region and pass/fail evaluation directly from
//! [`BoardView::placement_length_guide`] for the footprint being moved (or the sole selected
//! footprint when idle), without mutating project state.

use crate::{board_canvas::Draft, canvas_camera::Camera, editor_view::BoardState};
use egui::{Painter, Pos2, Rect, vec2};
use pcbcraft_chrome::units;
use pcbcraft_engine::board::{
    length_guide::{GuideStatus, Pose},
    view::BoardView,
};

/// Paint the placement length-limit region and pass/fail badge when enabled in this view and the
/// active target footprint has at least one authored maximum length limit.
pub(super) fn paint(p: &Painter, rect: Rect, camera: &Camera, view: BoardView<'_>, state: &BoardState, unit: units::Unit, draft: Option<&Draft>) {
    if !state.length_guide_visible() {
        return;
    }
    let (target, pose) = match draft {
        Some(draft) => (draft.footprint.as_str(), Some(Pose::from_placement(draft.position, draft.rotation, draft.bottom))),
        None if state.selection.len() == 1 => {
            let Some(footprint) = state.selection.iter().next() else {
                return;
            };
            (footprint.as_str(), None)
        }
        None => return,
    };
    let Ok(report) = view.placement_length_guide(target, state.length_guide_metric(), pose) else {
        return;
    };
    let region: Vec<Pos2> = report.region.as_deref().unwrap_or(&[]).iter().map(|&point| camera.screen(point, rect)).collect();
    let origin_screen = camera.screen(report.pose.at, rect);
    let indicator_at = origin_screen + vec2(0., -24.);
    let label = match report.status {
        GuideStatus::Pass => {
            let margin = report.min_margin_nm.unwrap_or(0).max(0);
            format!("Length OK (+{})", units::label(margin, unit))
        }
        GuideStatus::Fail => {
            let over = (-report.min_margin_nm.unwrap_or(0)).max(0);
            format!("Length FAIL (-{})", units::label(over, unit))
        }
        GuideStatus::Unreachable => "Length FAIL (unreachable)".to_owned(),
        GuideStatus::TooManyLimits => "Length unavailable (too many limits)".to_owned(),
        GuideStatus::Unavailable => {
            if report.reason.as_deref().is_some_and(|reason| reason.contains("pending")) {
                "Length unavailable (board update pending)".to_owned()
            } else {
                "Length unavailable (unresolved net)".to_owned()
            }
        }
        GuideStatus::NoLimits => return,
    };
    pcbcraft_chrome::board::placement_length_guide(p, &region, indicator_at, &label, report.pass);
}
