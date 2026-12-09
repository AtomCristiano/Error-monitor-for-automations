//! Monitor tab: runs in progress and recent results.

use std::path::PathBuf;

use automon_core::events::RunEvent;
use automon_core::result::format_hours;
use automon_core::runctl::{self, GateState, Progress};
use chrono::{DateTime, Local};
use eframe::egui::{self, RichText};

use super::poller::RunningRun;
use super::{event_details, events_table, Shared, RED};
use crate::engine::format_duration;

/// A Cancel click waiting for confirmation.
struct PendingCancel {
    automation_id: String,
    gate: PathBuf,
}

/// State of the Monitor tab.
#[derive(Default)]
pub struct MonitorTab {
    cleared_at: Option<DateTime<Local>>,
    selected: Option<String>,
    status: Option<String>,
    confirm: Option<PendingCancel>,
}

/// Width of the progress bar in a running row.
const PROGRESS_WIDTH: f32 = 280.0;

/// Text of the progress bar: `done / total unit (pct%)`, or what the script
/// is doing while it still counts its items.
fn progress_text(progress: Option<&Progress>) -> String {
    let Some(p) = progress else { return "starting…".to_string() };
    let unit = if p.unit.is_empty() { "items" } else { p.unit.as_str() };
    match p.total {
        Some(total) => {
            let pct = (p.fraction().unwrap_or(1.0) * 100.0).round();
            format!("{} / {total} {unit} ({pct}%)", p.done.min(total))
        }
        None if !p.label.is_empty() => p.label.clone(),
        None => format!("counting {unit}…"),
    }
}

/// Progress bar in the row of every running run: the script's counter, or
/// an animated bar until it reports its total.
fn progress_cell(ui: &mut egui::Ui, run: &RunningRun) {
    let progress = run.progress.as_ref();
    let text = progress_text(progress);
    let bar = match progress.and_then(Progress::fraction) {
        Some(fraction) => egui::ProgressBar::new(fraction),
        None => egui::ProgressBar::new(0.0).animate(true),
    };
    let response = ui.add(bar.desired_width(PROGRESS_WIDTH).text(text));
    match progress {
        Some(p) if p.total.is_some() && !p.label.is_empty() => {
            response.on_hover_text(&p.label);
        }
        None => {
            response.on_hover_text("Waiting for the script to report what it will process");
        }
        _ => {}
    }
}

impl MonitorTab {
    /// Cancel button: only while the script has not written to the database.
    fn cancel_cell(&mut self, ui: &mut egui::Ui, run: &RunningRun) {
        let gate = run.gate_path().filter(|_| run.progress.as_ref().is_some_and(|p| p.cancellable));
        match (&run.gate, gate) {
            (GateState::Cancelled, _) => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Cancelling…");
                });
            }
            (GateState::Committed(reason), Some(_)) => {
                let why = if reason.is_empty() { String::new() } else { format!(" ({reason})") };
                ui.add_enabled(false, egui::Button::new("Cancel")).on_disabled_hover_text(format!(
                    "The automation already started writing to the database{why}; it can no longer be cancelled."
                ));
            }
            (GateState::Open, Some(gate)) => {
                if ui
                    .button("Cancel")
                    .on_hover_text("Stop the run, delete the files it generated or copied and remove it from the monitor")
                    .clicked()
                {
                    self.confirm = Some(PendingCancel { automation_id: run.marker.automation_id.clone(), gate });
                }
            }
            _ => {
                ui.label("");
            }
        }
    }

    /// Confirmation window; on Yes the commit gate decides.
    fn confirm_window(&mut self, ctx: &egui::Context) {
        let Some(pending) = &self.confirm else { return };
        let mut close = false;
        egui::Window::new("Cancel run")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.label(format!(
                    "Cancel {}?

The script is stopped, every file it generated or copied is deleted                      (overwritten files are put back) and the run is removed from the monitor site.",
                    pending.automation_id
                ));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button(RichText::new("Cancel run").color(RED)).clicked() {
                        self.status = Some(match runctl::request_cancel(&pending.gate) {
                            Ok(GateState::Cancelled) => format!("Cancelling {}…", pending.automation_id),
                            Ok(_) => format!(
                                "Too late: {} already started writing to the database and keeps running",
                                pending.automation_id
                            ),
                            Err(e) => format!("Could not cancel {}: {e}", pending.automation_id),
                        });
                        close = true;
                    }
                    if ui.button("Keep running").clicked() {
                        close = true;
                    }
                });
            });
        if close {
            self.confirm = None;
        }
    }

    /// Draw the tab.
    pub fn ui(&mut self, ui: &mut egui::Ui, shared: &Shared) {
        self.confirm_window(ui.ctx());
        ui.heading("Running");
        if shared.running.is_empty() {
            ui.label(RichText::new("Nothing running").weak());
        } else {
            egui::Grid::new("running_grid").num_columns(7).spacing([16.0, 4.0]).striped(true).show(ui, |ui| {
                for run in &shared.running {
                    let m = &run.marker;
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
                    progress_cell(ui, run);
                    match &m.log_path {
                        Some(log) => super::open_button(ui, "Open log", log, &mut self.status),
                        None => {
                            ui.label("");
                        }
                    }
                    self.cancel_cell(ui, run);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_text_counts_or_describes() {
        assert_eq!(progress_text(None), "starting…");
        let counting = Progress { unit: "exports".into(), ..Progress::default() };
        assert_eq!(progress_text(Some(&counting)), "counting exports…");
        let planned = Progress { label: "12 article(s) to run".into(), ..counting.clone() };
        assert_eq!(progress_text(Some(&planned)), "12 article(s) to run");
        let running = Progress { total: Some(8), done: 2, unit: "articles".into(), ..Progress::default() };
        assert_eq!(progress_text(Some(&running)), "2 / 8 articles (25%)");
        let empty = Progress { total: Some(0), ..Progress::default() };
        assert_eq!(progress_text(Some(&empty)), "0 / 0 items (100%)");
    }
}
