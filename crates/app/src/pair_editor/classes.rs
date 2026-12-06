//! Revision-bound class dialog; it submits the same catalog transactions as MCP.

use super::{choice_label, choices, chooser};
use crate::board_drc::jobs;
use pcbcraft_chrome::{automation, catalog, controls, properties, shell};
use pcbcraft_engine::{Project, Session, net_classes, nets};
use serde_json::{Value, json};
use std::{collections::BTreeSet, sync::Arc};
use uuid::Uuid;

const MEMBERS_PER_PAGE: usize = 8;

#[derive(Debug, Default)]
pub(super) struct ClassEdit {
    id: Option<Uuid>,
    name: String,
    priority: String,
    net_class: Option<Uuid>,
    gap: String,
    width: String,
    neck_gap: String,
    neck_width: String,
    neck_length: String,
    layers: std::collections::BTreeMap<Uuid, net_classes::PairDimensions>,
    uncoupled: String,
    skew: String,
    members: BTreeSet<Uuid>,
    page: usize,
    filter: String,
    class_filter: String,
    class_entries_filter: Option<String>,
    existing_classes: Vec<choices::Entry>,
    net_classes: Vec<choices::Entry>,
    member_entries_filter: Option<String>,
    filtered_members: Vec<choices::Entry>,
    preparation: jobs::Queue<net_classes::PairClassEditJob>,
    error: Option<String>,
}

pub(super) enum Outcome {
    Stay,
    Back,
    Saved,
}

/// Display a stored dimension in whole nanometres without inventing a default.
fn dimension_text(value: Option<i64>) -> String {
    value.map_or_else(String::new, |value| value.to_string())
}

/// Filter one bounded list of `(id, name)` entries once per query change, reusing labels.
fn filter_entries(entries: impl Iterator<Item = (Uuid, String)>, query: &str) -> Vec<choices::Entry> {
    let filter = query.trim().to_lowercase();
    entries
        .filter_map(|(id, name)| {
            let label = choice_label(&name, id);
            (filter.is_empty() || label.to_lowercase().contains(&filter)).then(|| (id, Arc::from(label)))
        })
        .collect()
}

impl ClassEdit {
    /// Resolve the saved record by stable identity, independently of the draft fields.
    fn saved_class(project: &Project, id: Option<Uuid>) -> Option<&net_classes::PairClass> {
        let classes = &project.net_classes().pair_classes;
        classes.binary_search_by_key(&id?, |class| class.id).ok().and_then(|index| classes.get(index))
    }

    /// Start an empty class or reload the saved fields for the requested class.
    fn select(&mut self, project: &Project, id: Option<Uuid>) {
        *self = Self::new();
        if let Some(class) = Self::saved_class(project, id) {
            self.id = Some(class.id);
            self.name = class.name.clone();
            self.priority = class.priority.to_string();
            self.net_class = class.net_class;
            self.gap = dimension_text(class.gap_nm);
            self.width = dimension_text(class.width_nm);
            self.neck_gap = dimension_text(class.neck_gap_nm);
            self.neck_width = dimension_text(class.neck_width_nm);
            self.neck_length = dimension_text(class.neck_max_length_nm);
            self.layers = class.layers.clone();
            self.uncoupled = class.max_uncoupled_nm.map_or_else(String::new, |value| value.to_string());
            self.skew = class.max_skew_nm.map_or_else(String::new, |value| value.to_string());
            self.members = class.pairs.iter().copied().collect();
        }
    }

    /// Compare only authored fields, including invalid text and members hidden by filters.
    fn changed(&self, project: &Project) -> bool {
        let Some(class) = Self::saved_class(project, self.id) else {
            return !self.name.is_empty()
                || self.priority != "0"
                || self.net_class.is_some()
                || [&self.gap, &self.width, &self.neck_gap, &self.neck_width, &self.neck_length].iter().any(|value| !value.is_empty())
                || !self.uncoupled.is_empty()
                || !self.skew.is_empty()
                || !self.members.is_empty();
        };
        let dimension_changed = |draft: &str, saved: Option<i64>| saved.map_or_else(|| !draft.is_empty(), |value| draft != value.to_string());
        self.name != class.name
            || self.priority != class.priority.to_string()
            || self.net_class != class.net_class
            || dimension_changed(&self.gap, class.gap_nm)
            || dimension_changed(&self.width, class.width_nm)
            || dimension_changed(&self.neck_gap, class.neck_gap_nm)
            || dimension_changed(&self.neck_width, class.neck_width_nm)
            || dimension_changed(&self.neck_length, class.neck_max_length_nm)
            || dimension_changed(&self.uncoupled, class.max_uncoupled_nm)
            || dimension_changed(&self.skew, class.max_skew_nm)
            || !self.members.iter().eq(&class.pairs)
    }

    /// Refresh the bounded class-chooser rows only when the class filter text changes.
    fn refresh_class_entries(&mut self, project: &Project) {
        if self.class_entries_filter.as_deref() == Some(self.class_filter.as_str()) {
            return;
        }
        let classes = project.net_classes();
        self.existing_classes = filter_entries(classes.pair_classes.iter().map(|class| (class.id, class.name.clone())), &self.class_filter);
        self.net_classes = filter_entries(classes.definitions.iter().map(|class| (class.id, class.name.clone())), &self.class_filter);
        self.class_entries_filter = Some(self.class_filter.clone());
    }

    /// Refresh the member-checkbox rows only when the member filter text changes.
    fn refresh_member_entries(&mut self, project: &Project) {
        if self.member_entries_filter.as_deref() == Some(self.filter.as_str()) {
            return;
        }
        self.filtered_members = filter_entries(project.differential_pairs().iter().map(|pair| (pair.id, pair.name.clone())), &self.filter);
        self.member_entries_filter = Some(self.filter.clone());
    }

    /// Whether an off-thread capacity check and candidate preparation job is still running.
    pub(super) fn busy(&self) -> bool {
        self.preparation.busy()
    }

    /// Keep unsaved fields until Save or explicit discard, and refuse to write from a stale view.
    pub(super) fn show(
        &mut self,
        ctx: &egui::Context,
        project: &Project,
        session: &mut Session,
        revision: u64,
        current: bool,
        scope: &str,
    ) -> Outcome {
        let mut select = self.id;
        let mut new = false;
        let mut remove = false;
        let mut back = false;
        let mut discard = false;
        let preparing = self.preparation.busy();
        let dirty = self.changed(project);
        let action = catalog::settings_form(
            ctx,
            crate::dialog_target!("differential_pairs"),
            "Differential pair classes",
            "Save pair class",
            current && !preparing && dirty,
            |ui| {
                if !current {
                    ui.label(shell::error("The project or view changed. Close and reopen Differential pairs."));
                }
                if let Some(error) = &self.error {
                    ui.label(shell::error(error));
                }
                if preparing && current {
                    ui.label("Checking native document capacity… Cancel to stop without losing this draft.");
                }
                egui::ScrollArea::vertical().id_salt("pair_class_form").auto_shrink([false, false]).show(ui, |ui| {
                    pcbcraft_chrome::workspace::describe_scroll_viewport(ui);
                    if dirty {
                        ui.label(if current {
                            "Save or discard your changes before leaving this draft."
                        } else {
                            "Discard your changes to leave this stale draft."
                        });
                        let discard_button = ui.add_enabled_ui(!preparing, |ui| controls::button(ui, "Discard class changes")).inner;
                        automation::publish(ui, &discard_button, format!("{scope}:discard"));
                        discard = discard_button.clicked();
                    }
                    ui.add_enabled_ui(current && !preparing, |ui| {
                        let class_filter = controls::search(
                            ui,
                            ui.scope_id().with("class_filter"),
                            &mut self.class_filter,
                            "Filter classes by name or ID",
                            "Filter classes",
                        );
                        automation::publish(ui, &class_filter, format!("{scope}:class_filter"));
                        self.refresh_class_entries(project);
                        let class_label =
                            Self::saved_class(project, self.id).map_or_else(|| "New class".into(), |class| choice_label(&class.name, class.id));
                        ui.add_enabled_ui(!dirty, |ui| {
                            chooser(
                                ui,
                                "Existing pair class",
                                &format!("{scope}:class"),
                                &class_label,
                                &self.existing_classes,
                                &mut select,
                                "Filter classes",
                            );
                        });
                        let net_label = self
                            .net_class
                            .and_then(|id| project.net_classes().get(id))
                            .map_or_else(|| "No net-class reference".into(), |class| choice_label(&class.name, class.id));
                        chooser(
                            ui,
                            "Referenced net class",
                            &format!("{scope}:net_class"),
                            &net_label,
                            &self.net_classes,
                            &mut self.net_class,
                            "Filter classes",
                        );
                        if self.net_class.is_some() {
                            let clear = controls::button(ui, "Clear net-class reference");
                            automation::publish(ui, &clear, format!("{scope}:clear_net_class"));
                            if clear.clicked() {
                                self.net_class = None;
                            }
                        }
                        ui.add_enabled_ui(!dirty, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                let new_button = controls::button(ui, "New pair class");
                                automation::publish(ui, &new_button, format!("{scope}:new"));
                                new = new_button.clicked();
                                let remove_button = ui.add_enabled_ui(self.id.is_some(), |ui| controls::button(ui, "Remove pair class")).inner;
                                automation::publish(ui, &remove_button, format!("{scope}:remove"));
                                remove = remove_button.clicked();
                            });
                        });
                        properties::named_text(ui, "Pair-class name", &mut self.name, format!("{scope}:name"));
                        properties::named_text(ui, "Priority (higher wins)", &mut self.priority, format!("{scope}:priority"));
                        properties::named_text(ui, "Minimum gap (nm)", &mut self.gap, format!("{scope}:gap"));
                        properties::named_text(ui, "Width (nm)", &mut self.width, format!("{scope}:width"));
                        properties::named_text(ui, "Neck gap (nm)", &mut self.neck_gap, format!("{scope}:neck_gap"));
                        properties::named_text(ui, "Neck width (nm)", &mut self.neck_width, format!("{scope}:neck_width"));
                        properties::named_text(ui, "Neck maximum length (nm)", &mut self.neck_length, format!("{scope}:neck_length"));
                        if !self.layers.is_empty() {
                            ui.label(format!("{} layer overrides retained; use the pair-classes command to change them.", self.layers.len()));
                        }
                        properties::named_text(ui, "Maximum uncoupled length (nm)", &mut self.uncoupled, format!("{scope}:uncoupled"));
                        properties::named_text(ui, "Maximum skew (nm)", &mut self.skew, format!("{scope}:skew"));
                        ui.label("Leave a dimension empty to give it no value. Classes do not affect routing.");
                        self.show_members(ui, project, scope);
                    });
                    let back_button = ui.add_enabled_ui(!dirty && !preparing, |ui| controls::button(ui, "Back to pairs")).inner;
                    automation::publish(ui, &back_button, format!("{scope}:back"));
                    back = back_button.clicked();
                });
            },
        );
        // Recheck after rendering: a draft field and a navigation action can be delivered
        // in the same frame, before the disabled states reflect the edit.
        let dirty = self.changed(project);
        if action.close && preparing {
            // Revoke publication before polling: a native completion may already be in the
            // channel. Drop the receiver as well so it can never publish after cancellation.
            self.preparation.cancel();
            self.preparation = Default::default();
            ctx.request_repaint();
            return if dirty { Outcome::Stay } else { Outcome::Back };
        }
        if (action.close || back) && !dirty {
            return Outcome::Back;
        }
        if preparing {
            if !current {
                self.preparation.cancel();
            }
            if let Some(done) = self.preparation.poll() {
                if current && done.source.is_current(session) {
                    let result = done.report.and_then(|prepared| {
                        let prepared = prepared.ok_or_else(|| "Pair-class preparation canceled".to_owned())?.map_err(|error| error.to_string())?;
                        session.complete_pair_class_edit(prepared, false).map_err(|error| error.to_string())
                    });
                    match result {
                        Ok(_) => return Outcome::Saved,
                        Err(error) => self.error = Some(error),
                    }
                }
                ctx.request_repaint();
            }
        } else if discard {
            self.select(project, self.id);
        } else if current && !dirty && (new || select != self.id) {
            self.select(project, if new { None } else { select });
        } else if current && ((remove && !dirty) || (action.primary && dirty)) {
            match self.prepare(session, revision, remove && !dirty) {
                Ok(job) => {
                    self.error = None;
                    self.preparation.submit(jobs::Request { id: 0, job });
                    ctx.request_repaint();
                }
                Err(error) => self.error = Some(error),
            }
        }
        Outcome::Stay
    }

    /// Filter once per query change and draw only one page; hidden memberships remain in the draft.
    fn show_members(&mut self, ui: &mut egui::Ui, project: &Project, scope: &str) {
        let member_filter =
            controls::search(ui, ui.scope_id().with("pair_class_filter"), &mut self.filter, "Filter pairs by name or ID", "Filter members");
        automation::publish(ui, &member_filter, format!("{scope}:member_filter"));
        if member_filter.changed() {
            self.page = 0;
        }
        self.refresh_member_entries(project);
        let count = self.filtered_members.len();
        ui.label(format!("Selected pairs: {}", self.members.len()));
        if count == 0 {
            ui.label("No matching pairs.");
            return;
        }
        let pages = count.div_ceil(MEMBERS_PER_PAGE);
        self.page = self.page.min(pages.saturating_sub(1));
        ui.horizontal_wrapped(|ui| {
            let prev = ui.add_enabled_ui(self.page > 0, |ui| controls::button(ui, "Previous members")).inner;
            automation::publish(ui, &prev, format!("{scope}:prev_members"));
            if prev.clicked() {
                self.page = self.page.saturating_sub(1);
            }
            ui.label(format!("Page {} of {pages}", self.page + 1));
            let next = ui.add_enabled_ui(self.page + 1 < pages, |ui| controls::button(ui, "Next members")).inner;
            automation::publish(ui, &next, format!("{scope}:next_members"));
            if next.clicked() {
                self.page += 1;
            }
        });
        let start = self.page * MEMBERS_PER_PAGE;
        let end = (start + MEMBERS_PER_PAGE).min(count);
        for (id, label) in &self.filtered_members[start..end] {
            let mut on = self.members.contains(id);
            if controls::named_checkbox(ui, &mut on, label.as_ref(), format!("{scope}:member:{id}")).on_hover_text(label.as_ref()).changed() {
                if on {
                    self.members.insert(*id);
                } else {
                    self.members.remove(id);
                }
            }
        }
    }

    /// Convert blank optional fields to omission; capture one off-thread engine preparation job.
    fn prepare(&self, session: &Session, revision: u64, remove: bool) -> Result<net_classes::PairClassEditJob, String> {
        let id = self.id.map_or_else(nets::new_pair_id, Ok).map_err(|error| error.to_string())?;
        let mut params = json!({"class":id,"expected_revision":revision});
        let command = if remove {
            net_classes::REMOVE_PAIR_CLASS
        } else {
            params["name"] = json!(self.name);
            params["priority"] = json!(self.priority.trim().parse::<u32>().map_err(|_| "Enter an unsigned integer priority.")?);
            params["pairs"] = json!(self.members);
            if let Some(reference) = self.net_class {
                params["net_class"] = json!(reference);
            }
            if !self.layers.is_empty() {
                params["layers"] = json!(self.layers);
            }
            for (field, text) in [
                ("gap_nm", &self.gap),
                ("width_nm", &self.width),
                ("neck_gap_nm", &self.neck_gap),
                ("neck_width_nm", &self.neck_width),
                ("neck_max_length_nm", &self.neck_length),
                ("max_uncoupled_nm", &self.uncoupled),
                ("max_skew_nm", &self.skew),
            ] {
                if !text.trim().is_empty() {
                    params[field] = Value::from(text.trim().parse::<i64>().map_err(|_| "Enter whole nanometres for each dimension.")?);
                }
            }
            net_classes::SET_PAIR_CLASS
        };
        session.prepare_pair_class_edit(command, &params).map_err(|error| error.to_string())
    }

    /// Use the documented initial priority when entering from the pair dialog.
    pub(super) fn new() -> Self {
        Self { priority: "0".into(), ..Self::default() }
    }
}
