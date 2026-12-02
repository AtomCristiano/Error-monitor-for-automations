//! History tab: every event of both modes with filters.

use automon_core::events::RunEvent;
use automon_core::{Mode, RunStatus};
use eframe::egui::{self, RichText};

use super::{event_details, events_table, Shared, RED};

/// State of the History tab.
#[derive(Default)]
pub struct HistoryTab {
    mode: Option<Mode>,
    status: Option<RunStatus>,
    text: String,
    selected: Option<String>,
    message: Option<String>,
}

fn matches(e: &RunEvent, mode: Option<Mode>, status: Option<RunStatus>, needle: &str) -> bool {
    if mode.is_some_and(|m| m != e.mode) || status.is_some_and(|s| s != e.status) {
        return false;
    }
    needle.is_empty()
        || [e.automation_id.as_str(), e.api_name.as_str(), e.message.as_str()]
            .iter()
            .any(|f| f.to_lowercase().contains(needle))
}

impl HistoryTab {
    /// Draw the tab.
    pub fn ui(&mut self, ui: &mut egui::Ui, shared: &Shared) {
        ui.horizontal(|ui| {
            ui.label("Mode");
            egui::ComboBox::from_id_salt("history_mode")
                .selected_text(match self.mode {
                    None => "All",
                    Some(Mode::Production) => "Production",
                    Some(Mode::Development) => "Debug",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.mode, None, "All");
                    ui.selectable_value(&mut self.mode, Some(Mode::Production), "Production");
                    ui.selectable_value(&mut self.mode, Some(Mode::Development), "Debug");
                });
            ui.label("Status");
            egui::ComboBox::from_id_salt("history_status")
                .selected_text(self.status.map(|s| s.to_string()).unwrap_or_else(|| "All".into()))
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.status, None, "All");
                    for s in [RunStatus::Completed, RunStatus::Incomplete, RunStatus::Failed] {
                        ui.selectable_value(&mut self.status, Some(s), s.to_string());
                    }
                });
            ui.label("Text");
            ui.add(egui::TextEdit::singleline(&mut self.text).desired_width(260.0).hint_text("automation or message"));
            if ui.button("Reset").clicked() {
                *self = HistoryTab::default();
            }
        });
        let needle = self.text.trim().to_lowercase();
        let rows: Vec<&RunEvent> =
            shared.events.iter().rev().filter(|e| matches(e, self.mode, self.status, &needle)).collect();
        ui.horizontal(|ui| {
            ui.label(format!("{} of {} events", rows.len(), shared.events.len()));
            if let Some(m) = &self.message {
                ui.label(RichText::new(m).color(RED));
            }
        });
        ui.separator();
        let selected = self.selected.as_ref().and_then(|id| rows.iter().find(|e| &e.id == id)).map(|e| (*e).clone());
        if let Some(event) = &selected {
            egui::TopBottomPanel::bottom("history_details")
                .resizable(true)
                .default_height(220.0)
                .min_height(120.0)
                .show_inside(ui, |ui| {
                    ui.add_space(4.0);
                    event_details(ui, event, &mut self.message);
                });
        }
        events_table(ui, "history_table", &rows, &mut self.selected);
    }
}

#[cfg(test)]
impl HistoryTab {
    pub(super) fn select(&mut self, id: &str) {
        self.selected = Some(id.to_string());
    }
}
