//! Monitor tab: runs in progress and recent results.

use automon_core::events::RunEvent;
use automon_core::result::format_hours;
use chrono::{DateTime, Local};
use eframe::egui::{self, RichText};

use super::{event_details, events_table, Shared, RED};
use crate::engine::format_duration;

/// State of the Monitor tab.
#[derive(Default)]
pub struct MonitorTab {
    cleared_at: Option<DateTime<Local>>,
    selected: Option<String>,
    status: Option<String>,
}

impl MonitorTab {
    /// Draw the tab.
    pub fn ui(&mut self, ui: &mut egui::Ui, shared: &Shared) {
        ui.heading("Running");
        if shared.running.is_empty() {
            ui.label(RichText::new("Nothing running").weak());
        } else {
            egui::Grid::new("running_grid").num_columns(5).spacing([16.0, 4.0]).striped(true).show(ui, |ui| {
                for m in &shared.running {
                    let elapsed = (Local::now() - m.started).to_std().unwrap_or_default();
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.strong(&m.automation_id);
                    });
                    ui.label(match m.mode {
                        automon_core::Mode::Production => "production",
                        automon_core::Mode::Development => "debug",
                    });
                    ui.label(format!("started {}", m.started.format("%H:%M:%S")));
                    let timeout = m
                        .timeout_s
                        .map(|t| format!(" / timeout {} h", format_hours(std::time::Duration::from_secs_f64(t))))
                        .unwrap_or_default();
                    ui.label(format!("elapsed {}{timeout}", format_duration(elapsed)));
                    match &m.log_path {
                        Some(log) => super::open_button(ui, "Open log", log, &mut self.status),
                        None => {
                            ui.label("");
                        }
                    }
                    ui.end_row();
                }
            });
        }
        ui.separator();

        let visible: Vec<&RunEvent> = shared
            .events
            .iter()
            .rev()
            .filter(|e| self.cleared_at.is_none_or(|c| e.finished > c))
            .collect();
        ui.horizontal(|ui| {
            ui.heading("Results");
            if ui.button("Clear").clicked() {
                self.cleared_at = Some(Local::now());
                self.selected = None;
            }
            if self.cleared_at.is_some() && ui.button("Show all").clicked() {
                self.cleared_at = None;
            }
            if let Some(status) = &self.status {
                ui.label(RichText::new(status).color(RED));
            }
        });

        let selected = self
            .selected
            .as_ref()
            .and_then(|id| visible.iter().find(|e| &e.id == id))
            .map(|e| (*e).clone());
        if let Some(event) = &selected {
            egui::TopBottomPanel::bottom("monitor_details")
                .resizable(true)
                .default_height(220.0)
                .min_height(120.0)
                .show_inside(ui, |ui| {
                    ui.add_space(4.0);
                    event_details(ui, event, &mut self.status);
                });
        }
        if visible.is_empty() {
            ui.label(RichText::new("No results").weak());
        } else {
            events_table(ui, "monitor_table", &visible, &mut self.selected);
        }
    }
}

#[cfg(test)]
impl MonitorTab {
    pub(super) fn select(&mut self, id: &str) {
        self.selected = Some(id.to_string());
    }
}
