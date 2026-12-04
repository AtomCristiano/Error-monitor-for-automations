//! Command line: `run`, `cancel`, `list`, `check`, `sync`, `settings`.

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{Context as _, Result};
use automon_core::automations;
use automon_core::events::EventLog;
use automon_core::mode::{self, Mode};
use automon_core::runctl::{self, GateState, RunFiles};
use automon_core::result::format_hours;
use automon_core::Settings;
use clap::{Parser, Subcommand};

use crate::engine::{
    self, Context, DebugOptions, DebugStage, EngineEvent, ProductionOptions, Reporter, RunOutcome, StepState,
};
use crate::sys::RealSystem;

/// automon: automation launcher, monitor and debug runner.
#[derive(Debug, Parser)]
#[command(name = "automon", version, about)]
pub struct Cli {
    /// Use this settings file instead of automon.toml next to the exe.
    #[arg(long, global = true, value_name = "PATH")]
    pub settings: Option<PathBuf>,
    /// Command (none = open the window).
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// CLI commands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run an automation (production; with --dev a debug run in the sandbox).
    Run {
        /// Automation id (file stem, e.g. E2E).
        id: String,
        /// Debug run from the development checkout in the sandbox.
        #[arg(long)]
        dev: bool,
        /// Timeout in hours (0 = none for debug runs).
        #[arg(long, value_name = "N")]
        timeout_hours: Option<f64>,
        /// Debug: answer questions with the option that continues (default: Cancel).
        #[arg(long)]
        yes: bool,
        /// Debug: delete the sync state first (copy everything again).
        #[arg(long)]
        fresh: bool,
        /// Debug: close the category's Excel/SAP processes after the run.
        #[arg(long)]
        close_apps: bool,
    },
    /// Cancel a running automation before it writes to the database: the
    /// run is stopped, its files are removed and it is dropped from the
    /// monitor. Exit code 0 when cancelled, 1 when not running or too late.
    Cancel {
        /// Automation id (file stem, e.g. HOC_TO_TEMPLATES).
        id: String,
    },
    /// List the runnable automations (production root; --dev: development).
    List {
        /// List the development checkout.
        #[arg(long)]
        dev: bool,
    },
    /// Debug preflight only (running check, Excel/SAP, file checks).
    Check {
        /// Automation id.
        id: String,
    },
    /// Debug sandbox sync and workbook relink.
    Sync {
        /// Answer questions with the option that continues (default: Cancel).
        #[arg(long)]
        yes: bool,
        /// Delete the sync state first (copy everything again).
        #[arg(long)]
        fresh: bool,
    },
    /// Show the settings file path and the resolved values.
    Settings,
}

fn out(text: impl AsRef<str>) {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{}", text.as_ref());
    let _ = stdout.flush();
}

/// Settings file in use: `--settings` or `automon.toml` next to the exe.
pub fn settings_path(arg: Option<&PathBuf>) -> PathBuf {
    arg.cloned().unwrap_or_else(Settings::default_path)
}

/// Parse arguments and run; returns the process exit code.
pub fn main() -> i32 {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 1 } else { 0 };
        }
    };
    match execute(cli) {
        Ok(code) => code,
        Err(e) => {
            out(format!("Error: {e:#}"));
            1
        }
    }
}

/// Run a parsed command line; returns the exit code.
pub fn execute(cli: Cli) -> Result<i32> {
    let path = settings_path(cli.settings.as_ref());
    let Some(command) = cli.command else {
        crate::gui::run(path)?;
        return Ok(0);
    };
    let settings = match Settings::load_or_default(&path) {
        Ok(s) => s,
        Err(e) if matches!(command, Command::Run { dev: false, .. }) => {
            // A production run must still end with an event and exit code.
            out(format!("Error: {e:#}"));
            Settings::default()
        }
        Err(e) => return Err(e),
    };
    let ctx = Context::new(settings, Arc::new(RealSystem));
    match command {
        Command::Run { id, dev: false, timeout_hours, .. } => {
            let opts = ProductionOptions { automation_id: id, timeout_hours };
            let outcome = drive(&ctx, false, move |ctx, rep, cancel| engine::run_production(ctx, &opts, rep, cancel));
            Ok(outcome.process_exit_code())
        }
        Command::Run { id, dev: true, timeout_hours, yes, fresh, close_apps } => {
            let timeout = match timeout_hours {
                Some(h) if h.is_finite() && h > 0.0 => Some(Duration::from_secs_f64(h * 3600.0)),
                Some(_) => None,
                None => automations::find(&ctx.resolved.development_root, &ctx.settings, &id)
                    .ok()
                    .flatten()
                    .map(|a| a.timeout),
            };
            let opts = DebugOptions {
                automation_id: Some(id),
                stage: DebugStage::Run,
                timeout,
                fresh_sandbox: fresh,
                close_apps_after: close_apps,
            };
            let outcome = drive(&ctx, yes, move |ctx, rep, cancel| engine::run_debug(ctx, &opts, rep, cancel));
            print_debug_reports(&outcome);
            Ok(outcome.process_exit_code())
        }
        Command::Check { id } => {
            let opts = DebugOptions { automation_id: Some(id), stage: DebugStage::Check, ..DebugOptions::default() };
            let outcome = drive(&ctx, false, move |ctx, rep, cancel| engine::run_debug(ctx, &opts, rep, cancel));
            Ok(outcome.process_exit_code())
        }
        Command::Sync { yes, fresh } => {
            let opts = DebugOptions { stage: DebugStage::Sync, fresh_sandbox: fresh, ..DebugOptions::default() };
            let outcome = drive(&ctx, yes, move |ctx, rep, cancel| engine::run_debug(ctx, &opts, rep, cancel));
            if let Some(text) = &outcome.relink_report {
                out(text);
            }
            Ok(outcome.process_exit_code())
        }
        Command::List { dev } => {
            let mode = if dev { Mode::Development } else { Mode::Production };
            let root = ctx.resolved.root(mode).to_path_buf();
            if root.as_os_str().is_empty() {
                anyhow::bail!("The {mode} root folder is not set in {}", path.display());
            }
            let list = automations::discover(&root, &ctx.settings)
                .with_context(|| format!("Could not list automations in {}", root.display()))?;
            out(format!("{} automations in {} ({mode})", list.len(), root.display()));
            out(format!("{:<6} {:<32} {:<36} {:>9}", "Cat.", "ID", "API name", "Timeout"));
            for a in list {
                out(format!(
                    "{:<6} {:<32} {:<36} {:>7} h",
                    a.category.folder(),
                    a.id,
                    a.api_name,
                    format_hours(a.timeout)
                ));
            }
            Ok(0)
        }
        Command::Settings => {
            print_settings(&path, &ctx);
            Ok(0)
        }
        Command::Cancel { id } => cancel_running(&ctx, &id),
    }
}

/// Win the commit gate of every running run of `id` that supports cancel.
fn cancel_running(ctx: &Context, id: &str) -> Result<i32> {
    let log = EventLog::open(&ctx.resolved.data_dir)?;
    let system = Arc::clone(&ctx.system);
    let runs: Vec<_> = log
        .running(&|pid| system.pid_alive(pid))
        .into_iter()
        .filter(|m| m.automation_id.eq_ignore_ascii_case(id))
        .collect();
    if runs.is_empty() {
        out(format!("{id} is not running"));
        return Ok(1);
    }
    let mut code = 0;
    for marker in runs {
        let Some(files) = marker.run_dir.as_deref().map(RunFiles::in_dir) else {
            out(format!("{} ({} run, pid {}) cannot be cancelled", marker.automation_id, marker.mode, marker.pid));
            code = 1;
            continue;
        };
        if files.progress().is_none() {
            out(format!("{} does not support cancel (it reports no progress)", marker.automation_id));
            code = 1;
            continue;
        }
        match runctl::request_cancel(&files.gate)? {
            GateState::Cancelled => out(format!(
                "Cancelling {}: the run stops, its files are removed and it is dropped from the monitor",
                marker.automation_id
            )),
            _ => {
                out(format!(
                    "Too late: {} already started writing to the database and keeps running",
                    marker.automation_id
                ));
                code = 1;
            }
        }
    }
    Ok(code)
}

fn print_settings(path: &std::path::Path, ctx: &Context) {
    let r = &ctx.resolved;
    let exists = if path.is_file() { "" } else { " (not found, defaults)" };
    out(format!("Settings file: {}{exists}", path.display()));
    out(format!("production_root      = {}", r.production_root.display()));
    out(format!("production_python    = {}", r.production_python.display()));
    out(format!("development_root     = {}", r.development_root.display()));
    out(format!("development_python   = {}", r.development_python.display()));
    out(format!("sandbox_root         = {}", r.sandbox_root.display()));
    out(format!("data_dir             = {}", r.data_dir.display()));
    out(format!("api_url              = {}", r.api_url));
    out(format!("sap_scripts_close_excel = {}", r.sap_scripts_close_excel));
    out(format!("strict_excel_guard   = {}", r.strict_excel_guard));
    out(format!("production_wait      = {} min", r.production_wait.as_secs() / 60));
    out(format!("excel_process_names  = {}", r.excel_process_names.join(", ")));
    out(format!("sap_process_names    = {}", r.sap_process_names.join(", ")));
    out(format!("lock directory       = {}", ctx.lock_dir.path().display()));
    for (id, o) in &r.automations {
        out(format!(
            "automation {id}: api_name = {}, timeout_hours = {}",
            o.api_name.as_deref().unwrap_or("-"),
            o.timeout_hours.map(|h| h.to_string()).unwrap_or_else(|| "-".into())
        ));
    }
    for (mode, root, python) in [
        (Mode::Production, &r.production_root, &r.production_python),
        (Mode::Development, &r.development_root, &r.development_python),
    ] {
        let problems = mode::validate_root(root, python, mode);
        if problems.is_empty() {
            out(format!("{mode}: OK"));
        } else {
            for p in problems {
                out(format!("{mode}: {p}"));
            }
        }
    }
}

fn print_debug_reports(outcome: &RunOutcome) {
    if outcome.aborted {
        return;
    }
    if !outcome.inputs_report.is_empty() {
        out("Inputs:");
        for line in &outcome.inputs_report {
            out(format!("  {line}"));
        }
    }
    if !outcome.excel_report.is_empty() {
        out("Excel guard:");
        for line in &outcome.excel_report {
            out(format!("  {line}"));
        }
    }
    if let Some(log) = &outcome.log_path {
        out(format!("Log: {}", log.display()));
    }
}

/// Run `f` on a worker thread and print its events; questions are answered
/// with the safe option, or the proceeding one when `yes`.
fn drive<F>(ctx: &Context, yes: bool, f: F) -> RunOutcome
where
    F: FnOnce(&Context, &Reporter, &AtomicBool) -> RunOutcome + Send + 'static,
{
    let (tx, rx) = mpsc::channel();
    let rep = Reporter::new(tx);
    let worker_ctx = ctx.clone();
    let worker = thread::spawn(move || {
        let cancel = AtomicBool::new(false);
        let outcome = f(&worker_ctx, &rep, &cancel);
        drop(rep);
        outcome
    });
    for event in rx {
        match event {
            EngineEvent::Log(text) => out(format!("[automon] {text}")),
            EngineEvent::Output(line) => out(&line.text),
            EngineEvent::Step(step, state) => match state {
                StepState::Pending | StepState::Skipped => {}
                StepState::Active => out(format!("[step] {} ...", step.label())),
                StepState::Done(d) => out(format!("[step] {}: OK {d}", step.label())),
                StepState::Warning(d) => out(format!("[step] {}: WARNING {d}", step.label())),
                StepState::Failed(d) => out(format!("[step] {}: FAILED {d}", step.label())),
            },
            EngineEvent::Question(q, answer) => {
                out(format!("[question] {}", q.text));
                let choice = if yes { q.proceed } else { q.safe };
                out(format!(
                    "[answer] {} ({})",
                    q.options.get(choice).map(String::as_str).unwrap_or("?"),
                    if yes { "--yes" } else { "default; pass --yes to continue" }
                ));
                let _ = answer.send(choice);
            }
            EngineEvent::Finished(_) => {}
        }
    }
    match worker.join() {
        Ok(outcome) => {
            out(format!(
                "Result: {} - {} (exit code {})",
                outcome.status,
                outcome.message,
                outcome.process_exit_code()
            ));
            outcome
        }
        Err(_) => {
            out("Result: Failed - internal error (the run thread panicked)");
            let mut outcome = RunOutcome::new("", Mode::Production);
            outcome.message = "internal error".into();
            outcome.aborted = true;
            outcome
        }
    }
}
