//! Debug runs tab: the engine runs on a worker thread; this tab shows its
//! steps, questions, live output and result.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use automon_core::automations::{self, Automation};
use eframe::egui::{self, Color32, RichText};

use super::{open_button, status_text, Shared, AMBER, GREEN, RED};
use crate::engine::{self, DebugOptions, DebugStage, EngineEvent, Question, Reporter, RunOutcome, Step, StepState};

/// Lines kept in the live output view.
pub const MAX_OUTPUT_LINES: usize = 5000;
/// Events handled per frame, so a chatty script cannot freeze the UI.
const MAX_EVENTS_PER_FRAME: usize = 5000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum LineKind {
    Out,
    Err,
    Info,
}

struct Worker {
    rx: Receiver<EngineEvent>,
    cancel: Arc<AtomicBool>,
}

/// State of the Debug runs tab.
pub struct DebugTab {
    automations: Vec<Automation>,
    list_error: Option<String>,
    selected: Option<String>,
    timeout_on: bool,
    timeout_hours: f64,
    fresh: bool,
    close_after: bool,
    worker: Option<Worker>,
    steps: Vec<(Step, StepState)>,
    output: VecDeque<(LineKind, String)>,
    question: Option<(Question, Sender<usize>)>,
    outcome: Option<RunOutcome>,
    message: Option<String>,
}

impl DebugTab {
    /// New tab; lists the development root's automations.
    pub fn new(shared: &Shared) -> DebugTab {
        let mut tab = DebugTab {
            automations: Vec::new(),
            list_error: None,
            selected: None,
            timeout_on: true,
            timeout_hours: 8.0,
            fresh: false,
            close_after: false,
            worker: None,
            steps: Step::ALL.iter().map(|s| (*s, StepState::Pending)).collect(),
            output: VecDeque::new(),
            question: None,
            outcome: None,
            message: None,
        };
        tab.reload(shared);
        tab
    }

    /// Settings were saved: reload the automation list.
    pub fn settings_changed(&mut self, shared: &Shared) {
        self.reload(shared);
    }

    fn reload(&mut self, shared: &Shared) {
        let root = &shared.ctx.resolved.development_root;
        self.list_error = None;
        self.automations = if root.as_os_str().is_empty() {
            self.list_error = Some("The development root is not set (Settings)".to_string());
            Vec::new()
        } else {
            match automations::discover(root, &shared.settings) {
                Ok(list) => list,
                Err(e) => {
                    self.list_error = Some(format!("{e:#}"));
                    Vec::new()
                }
            }
        };
        if self.selected.as_ref().is_none_or(|s| !self.automations.iter().any(|a| &a.id == s)) {
            self.selected = self.automations.first().map(|a| a.id.clone());
            self.timeout_hours = self.default_timeout_hours();
        }
    }

    fn default_timeout_hours(&self) -> f64 {
        self.current().map(|a| a.timeout.as_secs_f64() / 3600.0).unwrap_or(8.0)
    }

    fn current(&self) -> Option<&Automation> {
        self.selected.as_ref().and_then(|id| self.automations.iter().find(|a| &a.id == id))
    }

    fn push_line(&mut self, kind: LineKind, text: String) {
        if self.output.len() >= MAX_OUTPUT_LINES {
            self.output.pop_front();
        }
        self.output.push_back((kind, text));
    }

    fn start(&mut self, shared: &mut Shared) {
        let Some(automation) = self.current().cloned() else { return };
        let opts = DebugOptions {
            automation_id: Some(automation.id.clone()),
            stage: DebugStage::Run,
            timeout: (self.timeout_on && self.timeout_hours > 0.0)
                .then(|| Duration::from_secs_f64(self.timeout_hours * 3600.0)),
            fresh_sandbox: self.fresh,
            close_apps_after: self.close_after,
        };
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let ctx = shared.ctx.clone();
        let spawned = thread::Builder::new().name("automon-debug-run".into()).spawn(move || {
            let rep = Reporter::new(tx);
            let outcome = engine::run_debug(&ctx, &opts, &rep, &worker_cancel);
            rep.finished(outcome);
        });
        match spawned {
            Ok(_) => {
                self.steps = Step::ALL.iter().map(|s| (*s, StepState::Pending)).collect();
                self.output.clear();
                self.outcome = None;
                self.message = None;
                self.worker = Some(Worker { rx, cancel });
                shared.debug_active = true;
            }
            Err(e) => self.message = Some(format!("Could not start the run: {e}")),
        }
    }

    /// Handle engine events (called every frame, before drawing).
    pub fn pump(&mut self, ctx: &egui::Context, shared: &mut Shared) {
        let mut finished = false;
        for _ in 0..MAX_EVENTS_PER_FRAME {
            let Some(worker) = &self.worker else { break };
            match worker.rx.try_recv() {
                Ok(EngineEvent::Step(step, state)) => {
                    if let Some(entry) = self.steps.iter_mut().find(|(s, _)| *s == step) {
                        entry.1 = state;
                    }
                }
                Ok(EngineEvent::Log(text)) => self.push_line(LineKind::Info, text),
                Ok(EngineEvent::Output(line)) => {
                    self.push_line(if line.stderr { LineKind::Err } else { LineKind::Out }, line.text)
                }
                Ok(EngineEvent::Question(q, answer)) => self.question = Some((q, answer)),
                Ok(EngineEvent::Finished(outcome)) => {
                    self.outcome = Some(*outcome);
                    finished = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    finished = true;
                    break;
                }
            }
        }
        if finished {
            self.worker = None;
            self.question = None;
            shared.debug_active = false;
            ctx.request_repaint();
        }
    }

    /// Draw the tab.
    pub fn ui(&mut self, ui: &mut egui::Ui, shared: &mut Shared) {
        let running = self.worker.is_some();
        self.question_window(ui.ctx());
        egui::SidePanel::left("debug_controls").resizable(true).default_width(330.0).show_inside(ui, |ui| {
            ui.add_enabled_ui(!running && self.question.is_none(), |ui| self.controls(ui, shared));
            ui.horizontal(|ui| {
                let can_run = !running && self.current().is_some();
                if ui.add_enabled(can_run, egui::Button::new(RichText::new("▶ Run").strong())).clicked() {
                    self.start(shared);
                }
                let stopping = self.worker.as_ref().is_some_and(|w| w.cancel.load(Ordering::SeqCst));
                if ui.add_enabled(running && !stopping, egui::Button::new("■ Stop")).clicked() {
                    if let Some(w) = &self.worker {
                        w.cancel.store(true, Ordering::SeqCst);
                    }
                }
                if running {
                    ui.spinner();
                }
            });
            if let Some(m) = &self.message {
                ui.label(RichText::new(m).color(RED));
            }
            ui.separator();
            self.checklist(ui);
        });
        if let Some(outcome) = self.outcome.clone() {
            egui::TopBottomPanel::bottom("debug_result")
                .resizable(true)
                .default_height(260.0)
                .min_height(120.0)
                .show_inside(ui, |ui| self.result_panel(ui, &outcome));
        }
        self.output_view(ui);
    }

    fn controls(&mut self, ui: &mut egui::Ui, shared: &Shared) {
        ui.horizontal(|ui| {
            ui.label("Automation");
            let before = self.selected.clone();
            egui::ComboBox::from_id_salt("debug_automation")
                .width(200.0)
                .selected_text(self.selected.clone().unwrap_or_else(|| "-".into()))
                .show_ui(ui, |ui| {
                    for a in &self.automations {
                        ui.selectable_value(&mut self.selected, Some(a.id.clone()), format!("{} ({})", a.id, a.category));
                    }
                });
            if self.selected != before {
                self.timeout_hours = self.default_timeout_hours();
            }
            if ui.button("⟳").on_hover_text("Reload the list").clicked() {
                self.reload(shared);
            }
        });
        if let Some(err) = &self.list_error {
            ui.label(RichText::new(err).color(RED));
        }
        if let Some(a) = self.current() {
            ui.label(RichText::new(format!("{}  |  API name {}", a.module, a.api_name)).weak());
        }
        ui.horizontal(|ui| {
            ui.checkbox(&mut self.timeout_on, "Timeout");
            ui.add_enabled(
                self.timeout_on,
                egui::DragValue::new(&mut self.timeout_hours).range(0.01..=48.0).speed(0.1).suffix(" h"),
            );
        });
        ui.checkbox(&mut self.fresh, "Fresh sandbox");
        ui.checkbox(&mut self.close_after, "Close Excel/SAP after the run");
        ui.label(RichText::new(format!("Sandbox {}", shared.ctx.resolved.sandbox_root.display())).weak());
    }

    fn checklist(&self, ui: &mut egui::Ui) {
        for (i, (step, state)) in self.steps.iter().enumerate() {
            ui.horizontal_wrapped(|ui| {
                let (icon, color) = match state {
                    StepState::Pending => ("○", Color32::GRAY),
                    StepState::Active => ("◐", ui.visuals().strong_text_color()),
                    StepState::Done(_) => ("✔", GREEN),
                    StepState::Warning(_) => ("⚠", AMBER),
                    StepState::Failed(_) => ("✖", RED),
                    StepState::Skipped => ("–", Color32::GRAY),
                };
                ui.label(RichText::new(icon).color(color));
                ui.label(format!("{}. {}", i + 1, step.label()));
                if matches!(state, StepState::Active) {
                    ui.spinner();
                }
            });
            let detail = match state {
                StepState::Done(d) | StepState::Warning(d) | StepState::Failed(d) => d.as_str(),
                _ => "",
            };
            if !detail.is_empty() {
                ui.indent(("step_detail", i), |ui| {
                    ui.label(RichText::new(detail).weak().small());
                });
            }
        }
    }

    fn question_window(&mut self, ctx: &egui::Context) {
        let Some((question, _)) = &self.question else { return };
        let mut answer = None;
        egui::Window::new("Question")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_max_width(560.0);
                ui.label(&question.text);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    for (i, option) in question.options.iter().enumerate() {
                        if ui.button(option).clicked() {
                            answer = Some(i);
                        }
                    }
                });
            });
        if let Some(i) = answer {
            if let Some((_, tx)) = self.question.take() {
                let _ = tx.send(i);
            }
        }
    }

    fn output_view(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.strong("Output");
            ui.label(RichText::new(format!("{} line(s)", self.output.len())).weak());
            if ui.button("Clear").clicked() {
                self.output.clear();
            }
        });
        let row_height = ui.text_style_height(&egui::TextStyle::Monospace);
        let info = ui.visuals().weak_text_color();
        egui::ScrollArea::both().stick_to_bottom(true).auto_shrink([false, false]).show_rows(
            ui,
            row_height,
            self.output.len(),
            |ui, range| {
                for (kind, text) in self.output.range(range) {
                    let rich = RichText::new(text).monospace();
                    let rich = match kind {
                        LineKind::Out => rich,
                        LineKind::Err => rich.color(RED),
                        LineKind::Info => rich.color(info),
                    };
                    ui.add(egui::Label::new(rich).extend());
                }
            },
        );
    }

    fn result_panel(&mut self, ui: &mut egui::Ui, outcome: &RunOutcome) {
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            ui.horizontal(|ui| {
                if outcome.aborted {
                    ui.label(RichText::new("✖ Not run").color(RED).strong());
                } else {
                    ui.label(status_text(outcome.status).strong());
                }
                ui.label(format!(
                    "exit code {} | {}",
                    outcome.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "-".into()),
                    engine::format_duration(outcome.duration)
                ));
            });
            ui.label(&outcome.message);
            if let Some(log) = &outcome.log_path {
                ui.horizontal(|ui| {
                    ui.label(format!("Log {}", log.display()));
                    open_button(ui, "Open log", log, &mut self.message);
                    if let Some(dir) = &outcome.run_dir {
                        open_button(ui, "Open folder", dir, &mut self.message);
                    }
                });
            }
            report(ui, "Inputs report", &outcome.inputs_report, outcome.event.as_ref().and_then(|e| e.inputs_summary.clone()));
            report(ui, "Sync report", &outcome.sync_report, None);
            let relink: Vec<String> =
                outcome.relink_report.as_deref().map(|t| t.lines().map(str::to_string).collect()).unwrap_or_default();
            report(ui, "Relink report", &relink, None);
            report(ui, "Excel guard report", &outcome.excel_report, outcome.event.as_ref().and_then(|e| e.excel_summary.clone()));
        });
    }
}

fn report(ui: &mut egui::Ui, title: &str, lines: &[String], summary: Option<String>) {
    let header = match &summary {
        Some(s) => format!("{title}: {s}"),
        None => format!("{title} ({} line(s))", lines.len()),
    };
    egui::CollapsingHeader::new(header).id_salt(title).default_open(false).show(ui, |ui| {
        if lines.is_empty() {
            ui.label(RichText::new("Nothing to report").weak());
        }
        for line in lines {
            ui.label(RichText::new(line).monospace());
        }
    });
}

#[cfg(test)]
impl DebugTab {
    /// Fill every panel (steps, output beyond the limit, result, question).
    pub(super) fn fill_for_test(&mut self) {
        use automon_core::{Mode, RunStatus};
        self.steps[0].1 = StepState::Done("Nothing running".into());
        self.steps[1].1 = StepState::Warning("1 open".into());
        self.steps[2].1 = StepState::Failed("Cancelled".into());
        self.steps[3].1 = StepState::Active;
        for i in 0..(MAX_OUTPUT_LINES + 10) {
            let kind = [LineKind::Out, LineKind::Err, LineKind::Info][i % 3];
            self.push_line(kind, format!("line {i}"));
        }
        let mut outcome = RunOutcome::new("fake_ok", Mode::Development);
        outcome.status = RunStatus::Incomplete;
        outcome.message = "2 left".into();
        outcome.inputs_report = vec!["Refreshed (1 file(s)): input_folder -> C:\\sb".into()];
        outcome.relink_report = Some("0 workbooks".into());
        outcome.excel_report = vec!["Opened outside the sandbox: C:\\x.xlsx".into()];
        outcome.log_path = Some(std::path::PathBuf::from(r"C:\automon-test-missing\output.log"));
        self.outcome = Some(outcome);
        let (tx, _rx) = mpsc::channel();
        let q = Question { text: "Close?".into(), options: vec!["Close and continue".into(), "Cancel".into()], safe: 1, proceed: 0 };
        self.question = Some((q, tx));
    }

    pub(super) fn output_len(&self) -> usize {
        self.output.len()
    }
}
