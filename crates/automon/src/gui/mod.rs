//! The "Automation Monitor" window (eframe/egui, glow renderer).

mod assets;
mod debug_tab;
mod history;
mod monitor;
mod poller;
mod settings_tab;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use automon_core::events::RunEvent;
use automon_core::{RunStatus, Settings};
use automon_win::lock::LockDir;
use eframe::egui::{self, Color32, RichText};

use crate::engine::{self, Context, System};
use crate::sys::RealSystem;

use poller::{PollConfig, PollUpdate, Poller, RunningRun};

/// Green for Completed.
pub const GREEN: Color32 = Color32::from_rgb(0x2e, 0x9e, 0x44);
/// Amber for Incomplete and warnings.
pub const AMBER: Color32 = Color32::from_rgb(0xd9, 0x8c, 0x00);
/// Red for Failed.
pub const RED: Color32 = Color32::from_rgb(0xd0, 0x30, 0x30);
/// Grey for Cancelled.
pub const GREY: Color32 = Color32::from_rgb(0x80, 0x86, 0x8b);

/// Window options: title, size, icon and the OpenGL (glow) renderer.
pub fn native_options() -> eframe::NativeOptions {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Automation Monitor")
        .with_inner_size([1180.0, 760.0])
        .with_min_inner_size([760.0, 480.0]);
    if let Some(icon) = assets::window_icon() {
        viewport = viewport.with_icon(icon);
    }
    eframe::NativeOptions { viewport, renderer: eframe::Renderer::Glow, ..Default::default() }
}

/// Open the window and block until it closes.
pub fn run(settings_path: PathBuf) -> anyhow::Result<()> {
    eframe::run_native(
        "Automation Monitor",
        native_options(),
        Box::new(move |cc| Ok(Box::new(App::new(cc, settings_path)))),
    )
    .map_err(|e| anyhow::anyhow!("Could not open the window: {e}"))
}

/// Message box for errors before or instead of the window.
pub fn show_fatal_error(text: &str) {
    let _ = rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("Automation Monitor")
        .set_description(text)
        .set_buttons(rfd::MessageButtons::Ok)
        .show();
}

/// Status with symbol and color.
pub fn status_text(status: RunStatus) -> RichText {
    match status {
        RunStatus::Completed => RichText::new("✔ Completed").color(GREEN),
        RunStatus::Incomplete => RichText::new("⚠ Incomplete").color(AMBER),
        RunStatus::Failed => RichText::new("✖ Failed").color(RED),
        RunStatus::Cancelled => RichText::new("🚫 Cancelled").color(GREY),
    }
}

/// Open a file with its default program; errors go to `status`.
pub fn open_button(ui: &mut egui::Ui, label: &str, path: &Path, status: &mut Option<String>) {
    if ui.add_enabled(path.exists(), egui::Button::new(label)).clicked() {
        if let Err(e) = crate::sys::open_path(path) {
            *status = Some(e);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Monitor,
    Debug,
    History,
    Settings,
}

/// Data shared by the tabs.
pub struct Shared {
    /// Settings file in use.
    pub settings_path: PathBuf,
    /// Loaded settings.
    pub settings: Settings,
    /// Problem loading the settings file.
    pub settings_error: Option<String>,
    /// Engine context for debug runs.
    pub ctx: Context,
    /// All events, oldest first.
    pub events: Vec<RunEvent>,
    /// Runs in progress.
    pub running: Vec<RunningRun>,
    /// A debug run is active (settings must not change underneath it).
    pub debug_active: bool,
}

impl Shared {
    fn poll_config(&self) -> PollConfig {
        PollConfig {
            data_dir: self.ctx.resolved.data_dir.clone(),
            production_root: self.ctx.resolved.production_root.clone(),
        }
    }

    /// Replace the settings after a save.
    pub fn apply_settings(&mut self, settings: Settings) {
        self.ctx = Context::with_lock_dir(settings.clone(), Arc::clone(&self.ctx.system), self.ctx.lock_dir.clone());
        self.settings = settings;
        self.settings_error = None;
    }
}

struct App {
    shared: Shared,
    tab: Tab,
    poller: Poller,
    logo: Option<egui::TextureHandle>,
    monitor: monitor::MonitorTab,
    debug: debug_tab::DebugTab,
    history: history::HistoryTab,
    settings_tab: settings_tab::SettingsTab,
    last_config: PollConfig,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>, settings_path: PathBuf) -> App {
        App::build(&cc.egui_ctx, settings_path, Arc::new(RealSystem), engine::default_lock_dir())
    }

    fn build(egui_ctx: &egui::Context, settings_path: PathBuf, system: Arc<dyn System>, lock_dir: LockDir) -> App {
        let (settings, settings_error) = match Settings::load_or_default(&settings_path) {
            Ok(s) => (s, None),
            Err(e) => (Settings::default(), Some(format!("{e:#}"))),
        };
        let ctx = engine::Context::with_lock_dir(settings.clone(), Arc::clone(&system), lock_dir);
        let shared = Shared {
            settings_path,
            settings: settings.clone(),
            settings_error,
            ctx,
            events: Vec::new(),
            running: Vec::new(),
            debug_active: false,
        };
        let config = shared.poll_config();
        let poller = Poller::start(config.clone(), system, egui_ctx.clone());
        App {
            tab: Tab::Monitor,
            poller,
            logo: assets::logo(egui_ctx),
            monitor: monitor::MonitorTab::default(),
            debug: debug_tab::DebugTab::new(&shared),
            history: history::HistoryTab::default(),
            settings_tab: settings_tab::SettingsTab::new(&settings),
            shared,
            last_config: config,
        }
    }

    fn apply_poll_updates(&mut self) {
        for update in self.poller.drain() {
            match update {
                PollUpdate::Events { events, reset } => {
                    if reset {
                        self.shared.events.clear();
                    }
                    self.shared.events.extend(events);
                }
                PollUpdate::Running(markers) => self.shared.running = markers,
            }
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.draw(ctx);
    }
}

impl App {
    fn draw(&mut self, ctx: &egui::Context) {
        self.apply_poll_updates();
        let config = self.shared.poll_config();
        if config != self.last_config {
            self.poller.set_config(config.clone());
            self.last_config = config;
        }
        self.debug.pump(ctx, &mut self.shared);

        egui::TopBottomPanel::top("tabs").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if let Some(logo) = &self.logo {
                    let size = logo.size_vec2();
                    let scale = 22.0 / size.y.max(1.0);
                    ui.add(egui::Image::new(egui::load::SizedTexture::new(logo.id(), size * scale)));
                    ui.add_space(6.0);
                }
                ui.selectable_value(&mut self.tab, Tab::Monitor, "Monitor");
                ui.selectable_value(&mut self.tab, Tab::Debug, "Debug runs");
                ui.selectable_value(&mut self.tab, Tab::History, "History");
                ui.selectable_value(&mut self.tab, Tab::Settings, "Settings");
                if let Some(err) = &self.shared.settings_error {
                    ui.add_space(12.0);
                    ui.label(RichText::new(format!("✖ {err}")).color(RED));
                }
            });
            ui.add_space(2.0);
        });

        egui::CentralPanel::default().show(ctx, |ui| match self.tab {
            Tab::Monitor => self.monitor.ui(ui, &self.shared),
            Tab::Debug => self.debug.ui(ui, &mut self.shared),
            Tab::History => self.history.ui(ui, &self.shared),
            Tab::Settings => {
                if let Some(saved) = self.settings_tab.ui(ui, &self.shared) {
                    self.shared.apply_settings(saved);
                    self.debug.settings_changed(&self.shared);
                }
            }
        });

        if !self.shared.running.is_empty() || self.shared.debug_active {
            ctx.request_repaint_after(std::time::Duration::from_millis(if self.shared.debug_active { 100 } else { 1000 }));
        }
    }
}

/// Events table shared by Monitor and History. `events` newest first.
pub fn events_table(ui: &mut egui::Ui, id: &str, events: &[&RunEvent], selected: &mut Option<String>) {
    use egui_extras::{Column, TableBuilder};
    ui.push_id(id, |ui| {
        let height = ui.available_height();
        TableBuilder::new(ui)
            .striped(true)
            .resizable(true)
            .sense(egui::Sense::click())
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::initial(140.0).at_least(110.0))
            .column(Column::initial(170.0).at_least(80.0))
            .column(Column::initial(95.0).at_least(60.0))
            .column(Column::initial(110.0).at_least(90.0))
            .column(Column::remainder().at_least(120.0))
            .min_scrolled_height(0.0)
            .max_scroll_height(height)
            .header(22.0, |mut header| {
                for title in ["Time", "Automation", "Mode", "Status", "Message"] {
                    header.col(|ui| {
                        ui.strong(title);
                    });
                }
            })
            .body(|body| {
                body.rows(22.0, events.len(), |mut row| {
                    let event = events[row.index()];
                    row.set_selected(selected.as_deref() == Some(event.id.as_str()));
                    row.col(|ui| {
                        ui.label(event.finished.format("%Y-%m-%d %H:%M:%S").to_string());
                    });
                    row.col(|ui| {
                        ui.add(egui::Label::new(&event.automation_id).truncate());
                    });
                    row.col(|ui| {
                        ui.label(match event.mode {
                            automon_core::Mode::Production => "production",
                            automon_core::Mode::Development => "debug",
                        });
                    });
                    row.col(|ui| {
                        ui.label(status_text(event.status));
                    });
                    row.col(|ui| {
                        let first = event.message.lines().next().unwrap_or("");
                        ui.add(egui::Label::new(first).truncate());
                    });
                    if row.response().clicked() {
                        *selected = if selected.as_deref() == Some(event.id.as_str()) { None } else { Some(event.id.clone()) };
                    }
                });
            });
    });
}

/// Details of one event (message, paths, "Open log").
pub fn event_details(ui: &mut egui::Ui, event: &RunEvent, status: &mut Option<String>) {
    ui.horizontal(|ui| {
        ui.label(status_text(event.status).strong());
        ui.label(RichText::new(&event.automation_id).strong());
        if event.api_name != event.automation_id && !event.api_name.is_empty() {
            ui.label(format!("({})", event.api_name));
        }
        ui.label(format!(
            "{} | started {} | {} | exit code {}",
            event.mode,
            event.started.format("%Y-%m-%d %H:%M:%S"),
            engine::format_duration(std::time::Duration::from_secs_f64(event.duration_s.max(0.0))),
            event.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "-".into())
        ));
    });
    egui::Grid::new("event_details_grid").num_columns(2).spacing([8.0, 4.0]).show(ui, |ui| {
        if let Some(log) = &event.log_path {
            ui.label("Log");
            ui.horizontal(|ui| {
                ui.label(log.display().to_string());
                open_button(ui, "Open log", log, status);
            });
            ui.end_row();
        }
        if let Some(dir) = &event.run_dir {
            ui.label("Run folder");
            ui.horizontal(|ui| {
                ui.label(dir.display().to_string());
                open_button(ui, "Open folder", dir, status);
            });
            ui.end_row();
        }
        if let Some(id) = &event.api_run_id {
            ui.label("API run id");
            ui.label(id);
            ui.end_row();
        }
        if event.source != automon_core::events::SOURCE_AUTOMON {
            ui.label("Source");
            ui.label(&event.source);
            ui.end_row();
        }
        if let Some(s) = &event.inputs_summary {
            ui.label("Inputs");
            ui.label(s);
            ui.end_row();
        }
        if let Some(s) = &event.excel_summary {
            ui.label("Excel guard");
            ui.label(s);
            ui.end_row();
        }
    });
    ui.separator();
    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        let mut text = event.message.as_str();
        ui.add(egui::TextEdit::multiline(&mut text).desired_width(f32::INFINITY).font(egui::TextStyle::Monospace));
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_uses_glow_and_title() {
        let options = native_options();
        assert_eq!(options.renderer, eframe::Renderer::Glow);
        assert_eq!(options.viewport.title.as_deref(), Some("Automation Monitor"));
        // The ECCO icon is embedded when the checkout has it.
        assert!(options.viewport.icon.is_some(), "assets/automon.ico is always embedded");
    }

    #[test]
    fn every_tab_draws_headless() {
        use automon_core::events::{EventLog, RunEvent};
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let path = dir.path().join("automon.toml");
        let settings = Settings {
            data_dir: data.to_string_lossy().into_owned(),
            development_root: dir.path().join("missing-dev").to_string_lossy().into_owned(),
            sandbox_root: dir.path().join("sandbox").to_string_lossy().into_owned(),
            ..Settings::default()
        };
        settings.save(&path).unwrap();
        let log = EventLog::open(&data).unwrap();
        let event = RunEvent {
            id: "evt1".into(),
            automation_id: "E2E".into(),
            message: "first line\nsecond line".into(),
            log_path: Some(dir.path().join("output.log")),
            ..RunEvent::default()
        };
        log.append(&event).unwrap();
        let ctx = egui::Context::default();
        let mut app = App::build(&ctx, path, Arc::new(RealSystem), LockDir::new(dir.path().join("lock")));
        let frame = |app: &mut App| {
            let _ = ctx.run(egui::RawInput::default(), |ctx| app.draw(ctx));
        };
        let t0 = std::time::Instant::now();
        while app.shared.events.is_empty() && t0.elapsed() < std::time::Duration::from_secs(10) {
            frame(&mut app);
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert_eq!(app.shared.events.len(), 1, "the poller delivers events.jsonl");
        app.monitor.select("evt1");
        app.history.select("evt1");
        app.debug.fill_for_test();
        assert_eq!(app.debug.output_len(), debug_tab::MAX_OUTPUT_LINES);
        for tab in [Tab::Monitor, Tab::Debug, Tab::History, Tab::Settings] {
            app.tab = tab;
            for _ in 0..3 {
                frame(&mut app);
            }
        }
    }

    #[test]
    fn status_symbols() {
        assert!(status_text(RunStatus::Completed).text().starts_with('✔'));
        assert!(status_text(RunStatus::Incomplete).text().starts_with('⚠'));
        assert!(status_text(RunStatus::Failed).text().starts_with('✖'));
    }
}
