//! Settings tab: edit every `automon.toml` field, validate paths, save.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use automon_core::mode::{self, Mode};
use automon_core::settings::AutomationOverride;
use automon_core::{ResolvedSettings, Settings};
use eframe::egui::{self, RichText};

use super::{Shared, GREEN, RED};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Browse {
    Folder,
    Python,
}

/// Validation of one path field.
#[derive(Clone, Default)]
struct Check {
    problems: Vec<String>,
}

#[derive(Default)]
struct Validation {
    key: String,
    resolved: Option<ResolvedSettings>,
    checks: BTreeMap<&'static str, Check>,
}

/// State of the Settings tab.
pub struct SettingsTab {
    draft: Settings,
    excel_names: String,
    sap_names: String,
    overrides: Vec<(String, String, String)>,
    validation: Validation,
    status: Option<(bool, String)>,
}

fn names_to_text(names: &[String]) -> String {
    names.join(", ")
}

fn text_to_names(text: &str) -> Vec<String> {
    text.split([',', ';', '\n']).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect()
}

impl SettingsTab {
    /// Tab editing a copy of `settings`.
    pub fn new(settings: &Settings) -> SettingsTab {
        let mut tab = SettingsTab {
            draft: settings.clone(),
            excel_names: String::new(),
            sap_names: String::new(),
            overrides: Vec::new(),
            validation: Validation::default(),
            status: None,
        };
        tab.load(settings);
        tab
    }

    fn load(&mut self, settings: &Settings) {
        self.draft = settings.clone();
        self.excel_names = names_to_text(&settings.excel_process_names);
        self.sap_names = names_to_text(&settings.sap_process_names);
        self.overrides = settings
            .automations
            .iter()
            .map(|(id, o)| {
                (
                    id.clone(),
                    o.api_name.clone().unwrap_or_default(),
                    o.timeout_hours.map(|h| h.to_string()).unwrap_or_default(),
                )
            })
            .collect();
        self.validation = Validation::default();
    }

    /// Settings built from the form, or an error for invalid input.
    fn build(&self) -> Result<Settings, String> {
        let mut s = self.draft.clone();
        s.excel_process_names = text_to_names(&self.excel_names);
        s.sap_process_names = text_to_names(&self.sap_names);
        let mut map = BTreeMap::new();
        for (id, api, hours) in &self.overrides {
            let id = id.trim();
            if id.is_empty() {
                continue;
            }
            let timeout_hours = match hours.trim() {
                "" => None,
                h => match h.replace(',', ".").parse::<f64>() {
                    Ok(v) if v.is_finite() && v > 0.0 => Some(v),
                    _ => return Err(format!("Timeout of {id} must be a positive number of hours")),
                },
            };
            let api_name = Some(api.trim().to_string()).filter(|a| !a.is_empty());
            map.insert(id.to_string(), AutomationOverride { api_name, timeout_hours });
        }
        s.automations = map;
        Ok(s)
    }

    fn validate(&mut self) {
        let d = &self.draft;
        let key = format!(
            "{}|{}|{}|{}|{}|{}",
            d.production_root, d.production_python, d.development_root, d.development_python, d.sandbox_root, d.data_dir
        );
        if key == self.validation.key {
            return;
        }
        let r = d.resolved();
        let mut checks = BTreeMap::new();
        for (mode, root_key, python_key) in [
            (Mode::Production, "production_root", "production_python"),
            (Mode::Development, "development_root", "development_python"),
        ] {
            let problems = mode::validate_root(r.root(mode), r.python(mode), mode);
            let (python, root): (Vec<String>, Vec<String>) =
                problems.into_iter().partition(|p| p.to_lowercase().contains("python"));
            checks.insert(root_key, Check { problems: root });
            checks.insert(python_key, Check { problems: python });
        }
        for (name, path) in [("sandbox_root", &r.sandbox_root), ("data_dir", &r.data_dir)] {
            checks.insert(name, Check { problems: folder_problems(path) });
        }
        self.validation = Validation { key, resolved: Some(r), checks };
    }

    /// Draw the tab; returns the saved settings after a successful Save.
    pub fn ui(&mut self, ui: &mut egui::Ui, shared: &Shared) -> Option<Settings> {
        self.validate();
        let mut saved = None;
        ui.horizontal(|ui| {
            ui.label(format!("Settings file {}", shared.settings_path.display()));
        });
        ui.separator();
        egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
            egui::Grid::new("settings_grid").num_columns(3).spacing([10.0, 6.0]).show(ui, |ui| {
                self.path_row(ui, "Production root", "production_root", Browse::Folder);
                self.path_row(ui, "Production Python", "production_python", Browse::Python);
                self.path_row(ui, "Development root", "development_root", Browse::Folder);
                self.path_row(ui, "Development Python", "development_python", Browse::Python);
                self.path_row(ui, "Sandbox folder", "sandbox_root", Browse::Folder);
                self.path_row(ui, "Data folder", "data_dir", Browse::Folder);

                ui.label("API URL");
                ui.add(egui::TextEdit::singleline(&mut self.draft.api_url).desired_width(520.0));
                ui.label("");
                ui.end_row();

                ui.label("Lock wait (production)");
                ui.add(egui::DragValue::new(&mut self.draft.production_wait_minutes).range(0..=1440).suffix(" min"));
                ui.label("");
                ui.end_row();

                ui.label("SAP scripts");
                ui.checkbox(&mut self.draft.sap_scripts_close_excel, "Close Excel too");
                ui.label("");
                ui.end_row();

                ui.label("Excel guard");
                ui.checkbox(&mut self.draft.strict_excel_guard, "Stop a debug run that opens a file outside the sandbox");
                ui.label("");
                ui.end_row();

                ui.label("Excel process names");
                ui.add(egui::TextEdit::singleline(&mut self.excel_names).desired_width(520.0));
                ui.label("");
                ui.end_row();

                ui.label("SAP process names");
                ui.add(egui::TextEdit::multiline(&mut self.sap_names).desired_width(520.0).desired_rows(2));
                ui.label("");
                ui.end_row();
            });
            ui.add_space(8.0);
            ui.strong("Automation overrides");
            egui::Grid::new("overrides_grid").num_columns(4).spacing([10.0, 4.0]).show(ui, |ui| {
                ui.label("Automation id");
                ui.label("API name");
                ui.label("Timeout (h)");
                ui.label("");
                ui.end_row();
                let mut remove = None;
                for (i, (id, api, hours)) in self.overrides.iter_mut().enumerate() {
                    ui.add(egui::TextEdit::singleline(id).desired_width(180.0));
                    ui.add(egui::TextEdit::singleline(api).desired_width(240.0));
                    ui.add(egui::TextEdit::singleline(hours).desired_width(70.0));
                    if ui.button("Remove").clicked() {
                        remove = Some(i);
                    }
                    ui.end_row();
                }
                if let Some(i) = remove {
                    self.overrides.remove(i);
                }
            });
            if ui.button("Add override").clicked() {
                self.overrides.push(Default::default());
            }
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let blocked = shared.debug_active;
                if ui.add_enabled(!blocked, egui::Button::new(RichText::new("Save").strong())).clicked() {
                    match self.build() {
                        Ok(settings) => match settings.save(&shared.settings_path) {
                            Ok(()) => {
                                self.status = Some((true, "Saved".to_string()));
                                self.load(&settings);
                                saved = Some(settings);
                            }
                            Err(e) => self.status = Some((false, format!("{e:#}"))),
                        },
                        Err(e) => self.status = Some((false, e)),
                    }
                }
                if ui.button("Revert").clicked() {
                    self.load(&shared.settings);
                    self.status = None;
                }
                if blocked {
                    ui.label(RichText::new("A debug run is active").weak());
                }
                if let Some((ok, text)) = &self.status {
                    ui.label(RichText::new(text).color(if *ok { GREEN } else { RED }));
                }
            });
        });
        saved
    }

    fn field(&mut self, key: &str) -> &mut String {
        match key {
            "production_root" => &mut self.draft.production_root,
            "production_python" => &mut self.draft.production_python,
            "development_root" => &mut self.draft.development_root,
            "development_python" => &mut self.draft.development_python,
            "sandbox_root" => &mut self.draft.sandbox_root,
            _ => &mut self.draft.data_dir,
        }
    }

    fn resolved_path(&self, key: &str) -> Option<PathBuf> {
        let r = self.validation.resolved.as_ref()?;
        Some(match key {
            "production_root" => r.production_root.clone(),
            "production_python" => r.production_python.clone(),
            "development_root" => r.development_root.clone(),
            "development_python" => r.development_python.clone(),
            "sandbox_root" => r.sandbox_root.clone(),
            _ => r.data_dir.clone(),
        })
    }

    fn path_row(&mut self, ui: &mut egui::Ui, label: &str, key: &'static str, browse: Browse) {
        let check = self.validation.checks.get(key).cloned().unwrap_or_default();
        let resolved = self.resolved_path(key);
        ui.label(label);
        ui.vertical(|ui| {
            ui.add(egui::TextEdit::singleline(self.field(key)).desired_width(520.0));
            if let Some(path) = &resolved {
                let raw = self.field(key).clone();
                if path.to_string_lossy() != raw && !raw.is_empty() {
                    ui.label(RichText::new(path.display().to_string()).weak().small());
                }
            }
        });
        ui.horizontal(|ui| {
            if ui.button("Browse…").clicked() {
                let start = resolved.as_deref().map(dialog_start).unwrap_or_default();
                let mut dialog = rfd::FileDialog::new();
                if !start.as_os_str().is_empty() {
                    dialog = dialog.set_directory(&start);
                }
                let picked = match browse {
                    Browse::Folder => dialog.pick_folder(),
                    Browse::Python => dialog.add_filter("Python", &["exe"]).pick_file(),
                };
                if let Some(p) = picked {
                    *self.field(key) = p.display().to_string();
                }
            }
            if check.problems.is_empty() {
                ui.label(RichText::new("✔").color(GREEN));
            } else {
                ui.label(RichText::new("✖").color(RED)).on_hover_text(check.problems.join("\n"));
                ui.label(RichText::new(check.problems.join("; ")).color(RED).small());
            }
        });
        ui.end_row();
    }
}

fn dialog_start(path: &Path) -> PathBuf {
    if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent().filter(|p| p.is_dir()).map(Path::to_path_buf).unwrap_or_default()
    }
}

fn folder_problems(path: &Path) -> Vec<String> {
    if path.as_os_str().is_empty() {
        return vec!["Not set".to_string()];
    }
    if path.to_string_lossy().contains('%') {
        return vec![format!("Unknown variable in {}", path.display())];
    }
    if path.is_dir() {
        return Vec::new();
    }
    if path.exists() {
        return vec![format!("Not a folder: {}", path.display())];
    }
    // Missing folders are created on first use when a parent exists.
    match path.ancestors().skip(1).find(|p| !p.as_os_str().is_empty() && p.is_dir()) {
        Some(_) => Vec::new(),
        None => vec![format!("Cannot be created: {}", path.display())],
    }
}
