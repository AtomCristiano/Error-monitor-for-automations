//! Headless production run (`automon run <ID>`), called by Power Automate.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use automon_core::automations::{self, Automation};
use automon_core::events::{self, EventLog, RunEvent, RunningMarker};
use automon_core::mode::{self, Mode};
use automon_core::pathconfig::PathConfig;
use automon_core::result::{self, LocalResult, RunStatus};
use automon_core::runctl::RunFiles;
use automon_win::lock::{LockInfo, LockKind};
use automon_win::runner::CommandSpec;
use chrono::{DateTime, Local};

use super::{
    base_env, close_category_apps, gate_cancelled, log_line, new_run_dir, run_child, undo_cancelled_run, Api,
    Context, ErrorTxtWatch, MarkerGuard, Reporter, RunOutcome, CANCEL_REASON,
};

/// Options of a production run.
#[derive(Clone, Debug, Default)]
pub struct ProductionOptions {
    /// Automation id (file stem, case-insensitive).
    pub automation_id: String,
    /// Timeout override in hours (`None` = settings / category default).
    pub timeout_hours: Option<f64>,
}

/// API calls of one run; failures are collected for the offline CSV.
struct ApiSession<'a> {
    ctx: &'a Context,
    rep: &'a Reporter,
    client: Option<Result<Box<dyn Api>, String>>,
    errors: Vec<String>,
}

impl<'a> ApiSession<'a> {
    fn new(ctx: &'a Context, rep: &'a Reporter) -> Self {
        ApiSession { ctx, rep, client: None, errors: Vec::new() }
    }

    fn client(&mut self) -> Result<&dyn Api, String> {
        if self.client.is_none() {
            self.client = Some(self.ctx.system.api(&self.ctx.resolved.api_url));
        }
        match self.client.as_ref().expect("set above") {
            Ok(client) => Ok(client.as_ref()),
            Err(reason) => Err(reason.clone()),
        }
    }

    fn fail(&mut self, message: String) {
        self.rep.log(format!("API: {message}"));
        if !self.errors.contains(&message) {
            self.errors.push(message);
        }
    }

    fn start(&mut self, api_name: &str) -> Option<String> {
        let machine = self.ctx.machine.clone();
        let result = match self.client() {
            Ok(client) => client.start(api_name, &machine).map_err(|e| format!("{e:#}")),
            Err(reason) => Err(reason),
        };
        match result {
            Ok(Some(run_id)) => {
                self.rep.log(format!("API run started: {run_id}"));
                Some(run_id)
            }
            Ok(None) => {
                self.rep.log(format!("API: '{api_name}' is not registered; the script starts its own run"));
                None
            }
            Err(e) => {
                self.fail(e);
                None
            }
        }
    }

    /// Drop a cancelled run; when that fails, mark it failed so the monitor
    /// never keeps showing it as Running.
    fn cancel(&mut self, run_id: &str, message: &str) {
        let result = match self.client() {
            Ok(client) => client.cancel(run_id).map_err(|e| format!("{e:#}")),
            Err(reason) => Err(reason),
        };
        match result {
            Ok(()) => self.rep.log(format!("API run {run_id} dropped")),
            Err(e) => {
                self.fail(e.clone());
                self.finish(run_id, RunStatus::Failed, &format!("{message} The run could not be removed: {e}"));
            }
        }
    }

    fn finish(&mut self, run_id: &str, status: RunStatus, message: &str) {
        let result = match self.client() {
            Ok(client) => client.finish(run_id, status, message).map_err(|e| format!("{e:#}")),
            Err(reason) => Err(reason),
        };
        match result {
            Ok(()) => self.rep.log(format!("API run {run_id} reported as {status}")),
            Err(e) => self.fail(e),
        }
    }
}

/// Folder for the offline CSV: the production profile's
/// `api_offline_fallback_root`, else `<data_dir>\offline`.
pub fn offline_dir(ctx: &Context) -> PathBuf {
    PathConfig::load(&ctx.resolved.production_root)
        .ok()
        .and_then(|cfg| cfg.resolve(Mode::Production, "api_offline_fallback_root", &HashMap::new()).ok().flatten())
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| ctx.resolved.data_dir.join("offline"))
}

fn api_name_for(ctx: &Context, id: &str, automation: Option<&Automation>) -> String {
    automation.map(|a| a.api_name.clone()).unwrap_or_else(|| {
        ctx.settings
            .automation_override(id)
            .and_then(|o| o.api_name.clone())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| id.to_string())
    })
}

fn describe_holder(holder: Option<&LockInfo>) -> String {
    match holder {
        Some(h) if !h.automation.is_empty() => format!("a {} run of {} (pid {})", h.kind, h.automation, h.pid),
        Some(h) => format!("a {} run (pid {})", h.kind, h.pid),
        None => "another run".to_string(),
    }
}

struct Finish<'a> {
    automation_id: &'a str,
    api_name: &'a str,
    status: RunStatus,
    message: String,
    exit_code: Option<i32>,
    started: DateTime<Local>,
    t0: Instant,
    run_dir: Option<PathBuf>,
    log_path: Option<PathBuf>,
    run_id: Option<String>,
}

/// Write the event and the offline CSV (when an API call failed) and build
/// the outcome.
fn complete(ctx: &Context, rep: &Reporter, api: ApiSession<'_>, f: Finish<'_>) -> RunOutcome {
    let finished = Local::now();
    let event = RunEvent {
        automation_id: f.automation_id.to_string(),
        api_name: f.api_name.to_string(),
        mode: Mode::Production,
        status: f.status,
        message: f.message.clone(),
        exit_code: f.exit_code,
        started: f.started,
        finished,
        duration_s: f.t0.elapsed().as_secs_f64(),
        log_path: f.log_path.clone(),
        run_dir: f.run_dir.clone(),
        api_run_id: f.run_id.clone(),
        source: events::SOURCE_AUTOMON.to_string(),
        ..RunEvent::default()
    };
    let mut outcome = RunOutcome::new(f.automation_id, Mode::Production);
    if !api.errors.is_empty() {
        let dir = offline_dir(ctx);
        match events::append_offline_csv(&dir, &event) {
            Ok(path) => {
                rep.log(format!("Offline CSV written: {}", path.display()));
                outcome.offline_csv = Some(path);
            }
            Err(e) => rep.log(format!("Could not write the offline CSV in {}: {e}", dir.display())),
        }
    }
    match EventLog::open(&ctx.resolved.data_dir).and_then(|log| log.append(&event)) {
        Ok(()) => {}
        Err(e) => rep.log(format!("Could not append the event in {}: {e}", ctx.resolved.data_dir.display())),
    }
    if let Some(log) = &f.log_path {
        log_line(log, &format!("{}: {}", f.status, f.message));
    }
    rep.log(format!("{}: {}", f.status, f.message));
    outcome.status = f.status;
    outcome.message = f.message;
    outcome.exit_code = f.exit_code;
    outcome.duration = f.t0.elapsed();
    outcome.log_path = f.log_path;
    outcome.run_dir = f.run_dir;
    outcome.api_run_id = f.run_id;
    outcome.api_errors = api.errors;
    outcome.event = Some(event);
    outcome
}

/// "Launch failed": event, API start + fail when possible, CSV on API failure.
fn launch_failed(
    ctx: &Context,
    rep: &Reporter,
    id: &str,
    api_name: &str,
    reason: &str,
    started: DateTime<Local>,
    t0: Instant,
) -> RunOutcome {
    let message = format!("Launch failed: {reason}");
    rep.log(message.clone());
    let mut api = ApiSession::new(ctx, rep);
    let run_id = api.start(api_name);
    if let Some(run_id) = &run_id {
        api.finish(run_id, RunStatus::Failed, &message);
    }
    let f = Finish {
        automation_id: id,
        api_name,
        status: RunStatus::Failed,
        message,
        exit_code: None,
        started,
        t0,
        run_dir: None,
        log_path: None,
        run_id,
    };
    complete(ctx, rep, api, f)
}

/// Run one automation from the production root. Never asks questions.
/// `cancel` stops the script (failed) like a timeout would.
pub fn run_production(ctx: &Context, opts: &ProductionOptions, rep: &Reporter, cancel: &AtomicBool) -> RunOutcome {
    let started = Local::now();
    let t0 = Instant::now();
    let id = opts.automation_id.trim().to_string();
    let r = &ctx.resolved;
    let root = r.production_root.clone();

    let mut problems = mode::validate_root(&root, &r.production_python, Mode::Production);
    let mut automation = None;
    if problems.is_empty() {
        match automations::find(&root, &ctx.settings, &id) {
            Ok(Some(a)) => automation = Some(a),
            Ok(None) => problems.push(format!(
                "automation '{id}' not found in {}",
                root.join("automations").display()
            )),
            Err(e) => problems.push(format!("{e:#}")),
        }
    }
    let api_name = api_name_for(ctx, &id, automation.as_ref());
    let automation = match automation {
        Some(a) if problems.is_empty() => a,
        _ => return launch_failed(ctx, rep, &id, &api_name, &problems.join("; "), started, t0),
    };
    let id = automation.id.clone();
    let timeout = opts
        .timeout_hours
        .filter(|h| h.is_finite() && *h > 0.0)
        .map(|h| Duration::from_secs_f64(h * 3600.0))
        .unwrap_or(automation.timeout);

    // Machine lock: wait for it; ask a debug run holding it to yield.
    rep.log(format!("Taking the machine lock ({})", ctx.lock_dir.path().display()));
    let mut last_holder = None;
    let lock = ctx.lock_dir.acquire_waiting(LockKind::Production, &id, r.production_wait, |holder| {
        if last_holder.as_ref() != holder {
            rep.log(format!("Waiting for {}", describe_holder(holder)));
            last_holder = holder.cloned();
        }
        if holder.is_some_and(|h| h.kind == LockKind::Debug) {
            let _ = ctx.lock_dir.request_yield();
        }
    });
    let _lock = match lock {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            let reason = format!(
                "the machine lock is held by {} (waited {} min)",
                describe_holder(ctx.lock_dir.holder().as_ref()),
                r.production_wait.as_secs() / 60
            );
            return launch_failed(ctx, rep, &id, &api_name, &reason, started, t0);
        }
        Err(e) => {
            let reason = format!("could not take the machine lock: {e}");
            return launch_failed(ctx, rep, &id, &api_name, &reason, started, t0);
        }
    };

    let run_dir = match new_run_dir(r, &id) {
        Ok(dir) => dir,
        Err(e) => {
            let reason = format!("could not create a run folder in {}: {e}", r.runs_dir().display());
            return launch_failed(ctx, rep, &id, &api_name, &reason, started, t0);
        }
    };
    let log_path = run_dir.join("output.log");
    let result_file = run_dir.join("result.json");
    let event_log = EventLog::open(&r.data_dir).ok();
    let run_key = events::new_id();
    let _marker = MarkerGuard::write(
        event_log.as_ref(),
        RunningMarker {
            id: run_key,
            automation_id: id.clone(),
            api_name: api_name.clone(),
            mode: Mode::Production,
            pid: std::process::id(),
            started,
            timeout_s: Some(timeout.as_secs_f64()),
            log_path: Some(log_path.clone()),
            run_dir: Some(run_dir.clone()),
        },
    );

    // Zombie Excel/SAP of the category are closed, visible ones only logged.
    close_category_apps(ctx, rep, automation.category, true);

    let mut api = ApiSession::new(ctx, rep);
    let run_id = api.start(&api_name);

    let error_watch = ErrorTxtWatch::before(automation.error_txt());
    let mut env = base_env(&run_dir, &result_file);
    if let Some(run_id) = &run_id {
        env.push(("AUTOMATION_MONITOR_RUN_ID".to_string(), run_id.clone()));
    }
    let spec = CommandSpec {
        program: r.production_python.clone(),
        args: vec!["-m".to_string(), automation.module.clone()],
        cwd: root.clone(),
        env,
    };
    log_line(&log_path, &format!("production run of {} ({}) started {}", id, automation.module, started.to_rfc3339()));
    log_line(&log_path, &format!("{} -m {} (cwd {})", spec.program.display(), automation.module, root.display()));
    rep.log(format!("Running {} -m {} (timeout {} h)", spec.program.display(), automation.module, result::format_hours(timeout)));

    let run_files = RunFiles::in_dir(&run_dir);
    let mut poll = || {
        if cancel.load(Ordering::SeqCst) {
            return Some("Stopped by the user".to_string());
        }
        gate_cancelled(&run_files)
    };
    let mut closed_apps = false;
    let (status, mut message, exit_code) = match run_child(&spec, &log_path, Some(timeout), rep, &mut poll) {
        Err(e) => (RunStatus::Failed, format!("Launch failed: could not start {}: {e}", spec.program.display()), None),
        Ok(child) => {
            if child.timed_out {
                rep.log("Timeout: the script was killed");
                close_category_apps(ctx, rep, automation.category, false);
                closed_apps = true;
            }
            let (status, message) = match &child.stopped {
                Some(reason) if reason == CANCEL_REASON => (RunStatus::Cancelled, reason.clone()),
                Some(reason) => (RunStatus::Failed, reason.clone()),
                None => {
                    let local = LocalResult::read(&result_file);
                    let error_txt = error_watch.after();
                    result::classify(
                        local.as_ref(),
                        child.exit_code,
                        child.timed_out,
                        timeout,
                        &child.stderr_tail,
                        error_txt.as_deref(),
                    )
                }
            };
            (status, message, child.exit_code)
        }
    };

    // Cancelled before any database write: undo the files and drop the run
    // (the script may have started its own run when automon could not).
    let mut run_id = run_id;
    if status == RunStatus::Cancelled {
        let undo = undo_cancelled_run(ctx, rep, automation.category, &run_dir);
        closed_apps = true;
        message = format!("Cancelled by the user before any database write: {}", undo.summary());
        if !undo.errors.is_empty() {
            message.push_str(&format!(" (see {})", log_path.display()));
            for error in &undo.errors {
                log_line(&log_path, &format!("cancel cleanup: {error}"));
            }
        }
        run_id = run_id
            .or_else(|| run_files.progress().and_then(|p| p.run_id))
            .or_else(|| LocalResult::read(&result_file).and_then(|l| l.run_id))
            .filter(|id| !id.trim().is_empty() && id != "local-run");
        match &run_id {
            Some(id) => api.cancel(id, &message),
            None => rep.log("No API run to drop"),
        }
    }

    // The script reports to the API itself when it wrote result.json.
    let script_reported = LocalResult::read(&result_file).is_some();
    if let Some(run_id) = &run_id {
        if !script_reported && status != RunStatus::Completed && status != RunStatus::Cancelled {
            api.finish(run_id, status, &message);
        }
    }
    if status == RunStatus::Failed && !closed_apps {
        close_category_apps(ctx, rep, automation.category, false);
    }
    let f = Finish {
        automation_id: &id,
        api_name: &api_name,
        status,
        message,
        exit_code,
        started,
        t0,
        run_dir: Some(run_dir),
        log_path: Some(log_path),
        run_id,
    };
    complete(ctx, rep, api, f)
}
