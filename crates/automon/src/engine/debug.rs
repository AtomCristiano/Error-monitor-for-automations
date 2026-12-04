//! Debug runs: development checkout + sandbox, step by step, with questions.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use automon_core::automations::{self, Automation};
use automon_core::events::{self, EventLog, RunEvent, RunningMarker};
use automon_core::mode::{self, Mode};
use automon_core::pathconfig::PathConfig;
use automon_core::relink;
use automon_core::result::{self, LocalResult, RunStatus};
use automon_core::runctl::RunFiles;
use automon_core::sandbox::{self, FileIssueKind, ResolvedPathRecord, SourcePlan, SyncReport, SyncStatus};
use automon_win::lock::{LockKind, MachineLock};
use automon_win::runner::CommandSpec;
use chrono::Local;

use super::{
    base_env, category_apps, close_category_apps, describe_app, describe_close, gate_cancelled, is_under, log_line,
    new_run_dir, run_child, undo_cancelled_run, Context, ErrorTxtWatch, MarkerGuard, Question, Reporter, RunOutcome,
    Step, StepState, CANCEL_REASON,
};

/// How far a debug flow goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DebugStage {
    /// Steps 1-3 as a preflight: findings only, nothing is closed or changed.
    Check,
    /// Steps 1, 3, 4 and 5: sandbox sync and relink (`automon sync`).
    Sync,
    /// The whole flow.
    Run,
}

/// Options of a debug flow.
#[derive(Clone, Debug)]
pub struct DebugOptions {
    /// Automation id (required for `Check` and `Run`).
    pub automation_id: Option<String>,
    /// How far to go.
    pub stage: DebugStage,
    /// Script timeout (`None` = no timeout).
    pub timeout: Option<Duration>,
    /// Delete the sync state before syncing (copy everything again).
    pub fresh_sandbox: bool,
    /// Close the category's Excel/SAP processes after the run.
    pub close_apps_after: bool,
}

impl Default for DebugOptions {
    fn default() -> Self {
        DebugOptions {
            automation_id: None,
            stage: DebugStage::Run,
            timeout: None,
            fresh_sandbox: false,
            close_apps_after: false,
        }
    }
}

/// Interval of the Excel guard.
const GUARD_INTERVAL: Duration = Duration::from_secs(2);

struct Flow<'a> {
    rep: &'a Reporter,
    opts: &'a DebugOptions,
    outcome: RunOutcome,
    t0: Instant,
    current: Option<Step>,
}

impl<'a> Flow<'a> {
    fn check_only(&self) -> bool {
        self.opts.stage == DebugStage::Check
    }

    fn begin(&mut self, step: Step) {
        self.current = Some(step);
        self.rep.step(step, StepState::Active);
    }

    fn done(&mut self, step: Step, state: StepState) {
        self.rep.step(step, state);
        self.current = None;
    }

    fn finding(&mut self, text: String) {
        self.rep.log(text.clone());
        self.outcome.findings.push(text);
    }

    /// Stop the flow: refused or cancelled before the script ran.
    fn abort(mut self, reason: String) -> RunOutcome {
        let step = self.current.unwrap_or(Step::RunningCheck);
        self.rep.step(step, StepState::Failed(reason.clone()));
        let mut skip = false;
        for s in Step::ALL {
            if skip {
                self.rep.step(s, StepState::Skipped);
            }
            skip |= s == step;
        }
        self.rep.log(reason.clone());
        self.outcome.status = RunStatus::Failed;
        self.outcome.message = reason;
        self.outcome.aborted = true;
        self.outcome.duration = self.t0.elapsed();
        self.outcome
    }

    fn cancelled(&self, cancel: &AtomicBool) -> bool {
        cancel.load(Ordering::SeqCst)
    }
}

/// Run a debug flow (`stage` decides how far). Questions go through `rep`;
/// `cancel` (Stop) is honoured between steps and while the script runs.
pub fn run_debug(ctx: &Context, opts: &DebugOptions, rep: &Reporter, cancel: &AtomicBool) -> RunOutcome {
    let id = opts.automation_id.clone().unwrap_or_default();
    let mut flow = Flow {
        rep,
        opts,
        outcome: RunOutcome::new(&id, Mode::Development),
        t0: Instant::now(),
        current: None,
    };
    for step in Step::ALL {
        rep.step(step, StepState::Pending);
    }
    let r = &ctx.resolved;
    let root = r.development_root.clone();
    let sandbox_root = r.sandbox_root.clone();

    // ---- 1. Running check (also validates the development root)
    flow.begin(Step::RunningCheck);
    let problems = mode::validate_root(&root, &r.development_python, Mode::Development);
    if !problems.is_empty() {
        return flow.abort(format!("Refused: {}", problems.join("; ")));
    }
    if sandbox_root.as_os_str().is_empty() {
        return flow.abort("Refused: the sandbox folder is not set".to_string());
    }
    let automation: Option<Automation> = match &opts.automation_id {
        None if opts.stage == DebugStage::Sync => None,
        None => return flow.abort("Refused: no automation selected".to_string()),
        Some(id) => match automations::find(&root, &ctx.settings, id) {
            Ok(Some(a)) => Some(a),
            Ok(None) => {
                return flow.abort(format!("Refused: automation '{id}' not found in {}", root.join("automations").display()))
            }
            Err(e) => return flow.abort(format!("Refused: {e:#}")),
        },
    };
    if let Some(a) = &automation {
        flow.outcome.automation_id = a.id.clone();
    }
    let lock_label = automation.as_ref().map(|a| a.id.clone()).unwrap_or_else(|| "sandbox sync".to_string());

    if let Some(holder) = ctx.lock_dir.holder() {
        let who = if holder.automation.is_empty() { String::new() } else { format!(" of {}", holder.automation) };
        return flow.abort(format!("Refused: a {} run{who} holds the machine lock (pid {})", holder.kind, holder.pid));
    }
    let roots: Vec<PathBuf> =
        [r.production_root.clone(), root.clone()].into_iter().filter(|p| !p.as_os_str().is_empty()).collect();
    let running = ctx.system.running_automations(&roots);
    if !running.is_empty() {
        let list: Vec<String> = running.iter().map(|p| format!("pid {}: {}", p.pid, p.command_line())).collect();
        return flow.abort(format!("Refused: an automation is running ({})", list.join("; ")));
    }
    let mut running_warning = String::new();
    if ctx.system.pad_robot_running() {
        running_warning = "Power Automate Desktop robot is running".to_string();
        if flow.check_only() {
            flow.finding(format!("Warning: {running_warning}"));
        } else {
            let q = Question {
                text: "Power Automate Desktop (PAD.Robot.exe) is running. A production run may start and \
                       will then stop this debug run.\nContinue?"
                    .to_string(),
                options: vec!["Continue".to_string(), "Cancel".to_string()],
                safe: 1,
                proceed: 0,
            };
            if rep.ask(q) != 0 {
                return flow.abort("Cancelled: Power Automate Desktop is running".to_string());
            }
        }
    }
    let lock: Option<MachineLock> = if flow.check_only() {
        None
    } else {
        match ctx.lock_dir.try_acquire(LockKind::Debug, &lock_label) {
            Ok(Some(lock)) => Some(lock),
            Ok(None) => return flow.abort("Refused: another run took the machine lock".to_string()),
            Err(e) => return flow.abort(format!("Refused: could not take the machine lock: {e}")),
        }
    };
    let state = if running_warning.is_empty() {
        StepState::Done("Nothing running".to_string())
    } else {
        StepState::Warning(running_warning)
    };
    flow.done(Step::RunningCheck, state);

    // ---- 2. Office apps of the category
    if let (Some(a), DebugStage::Check | DebugStage::Run) = (&automation, opts.stage) {
        flow.begin(Step::OfficeApps);
        let apps = category_apps(ctx, a.category);
        let (zombies, open): (Vec<_>, Vec<_>) = apps.into_iter().partition(|app| app.is_zombie());
        if flow.check_only() {
            for app in &zombies {
                flow.finding(format!("Would close: {}", describe_app(app)));
            }
            for app in &open {
                flow.finding(format!("Would ask to close: {}", describe_app(app)));
            }
        } else {
            for app in &zombies {
                let outcome = ctx.system.close_app(app.pid, Duration::from_secs(2));
                rep.log(format!("Closing {}: {}", describe_app(app), describe_close(&outcome)));
            }
            if !open.is_empty() {
                let list: Vec<String> = open.iter().map(|app| format!("  {}", describe_app(app))).collect();
                let q = Question {
                    text: format!(
                        "These programs are open and would interfere with the run:\n{}\nClose them and continue? \
                         Unsaved changes in them will be lost.",
                        list.join("\n")
                    ),
                    options: vec!["Close and continue".to_string(), "Cancel".to_string()],
                    safe: 1,
                    proceed: 0,
                };
                if rep.ask(q) != 0 {
                    drop(lock);
                    return flow.abort("Cancelled: Excel/SAP windows are open".to_string());
                }
                for app in &open {
                    let outcome = ctx.system.close_app(app.pid, Duration::from_secs(10));
                    rep.log(format!("Closing {}: {}", describe_app(app), describe_close(&outcome)));
                }
            }
        }
        let detail = format!("{} without window closed, {} open", zombies.len(), open.len());
        flow.done(Step::OfficeApps, StepState::Done(detail));
    } else {
        rep.step(Step::OfficeApps, StepState::Skipped);
    }

    // ---- 3. File checks
    flow.begin(Step::FileChecks);
    let mut cfg = match PathConfig::load(&root) {
        Ok(cfg) => cfg,
        Err(e) => {
            drop(lock);
            return flow.abort(format!("Refused: {e:#}"));
        }
    };
    cfg.sandbox.root = sandbox_root.clone();
    let plans: Vec<SourcePlan> = sandbox::plan_sources(&cfg, &sandbox_root, &root);
    let mut warnings: usize;
    loop {
        let issues = sandbox::check_sources(&plans, &sandbox_root, true);
        let stale: Vec<PathBuf> =
            issues.iter().filter(|i| i.kind == FileIssueKind::StaleLock).map(|i| i.path.clone()).collect();
        let blockers: Vec<String> = issues.iter().filter(|i| i.kind.is_blocker()).map(|i| i.to_string()).collect();
        let soft: Vec<String> = issues
            .iter()
            .filter(|i| matches!(i.kind, FileIssueKind::CloudOnly | FileIssueKind::Unreachable))
            .map(|i| i.to_string())
            .collect();
        warnings = soft.len();
        for w in &soft {
            if flow.check_only() {
                flow.finding(format!("Warning: {w}"));
            } else {
                rep.log(format!("Warning: {w}"));
            }
        }
        if flow.check_only() {
            for s in &stale {
                flow.finding(format!("Stale lock file: {}", s.display()));
            }
            for b in &blockers {
                flow.finding(format!("Blocker: {b}"));
            }
            warnings += stale.len() + blockers.len();
            break;
        }
        if !stale.is_empty() {
            let list: Vec<String> = stale.iter().map(|p| format!("  {}", p.display())).collect();
            let q = Question {
                text: format!(
                    "Lock files are left in the sandbox although nothing is running:\n{}\nRemove them?",
                    list.join("\n")
                ),
                options: vec!["Remove".to_string(), "Keep".to_string(), "Cancel".to_string()],
                safe: 2,
                proceed: 0,
            };
            match rep.ask(q) {
                0 => {
                    for path in &stale {
                        match fs::remove_file(path) {
                            Ok(()) => rep.log(format!("Removed stale lock {}", path.display())),
                            Err(e) => rep.log(format!("Could not remove {}: {e}", path.display())),
                        }
                    }
                }
                1 => warnings += stale.len(),
                _ => {
                    drop(lock);
                    return flow.abort("Cancelled: stale lock files in the sandbox".to_string());
                }
            }
        }
        if !blockers.is_empty() {
            let list: Vec<String> = blockers.iter().map(|b| format!("  {b}")).collect();
            let q = Question {
                text: format!(
                    "Production files are open or locked:\n{}\nClose them, then Retry.",
                    list.join("\n")
                ),
                options: vec!["Retry".to_string(), "Continue anyway".to_string(), "Cancel".to_string()],
                safe: 2,
                proceed: 1,
            };
            match rep.ask(q) {
                0 => continue,
                1 => warnings += blockers.len(),
                _ => {
                    drop(lock);
                    return flow.abort("Cancelled: production files are open or locked".to_string());
                }
            }
        }
        break;
    }
    let detail = format!("{} source location(s) checked", plans.len());
    let state = if warnings > 0 { StepState::Warning(format!("{detail}, {warnings} warning(s)")) } else { StepState::Done(detail) };
    flow.done(Step::FileChecks, state);

    if flow.check_only() {
        for s in [Step::Sync, Step::Relink, Step::Run, Step::Result] {
            rep.step(s, StepState::Skipped);
        }
        let blockers = flow.outcome.findings.iter().filter(|f| f.starts_with("Blocker:")).count();
        flow.outcome.status = if blockers == 0 { RunStatus::Completed } else { RunStatus::Failed };
        flow.outcome.message = if flow.outcome.findings.is_empty() {
            "Preflight OK: nothing found".to_string()
        } else {
            format!("Preflight: {} finding(s), {blockers} blocker(s)", flow.outcome.findings.len())
        };
        flow.outcome.duration = flow.t0.elapsed();
        return flow.outcome;
    }
    if flow.cancelled(cancel) {
        drop(lock);
        return flow.abort("Stopped by the user".to_string());
    }

    // ---- 4. Sync
    flow.begin(Step::Sync);
    if opts.fresh_sandbox {
        match sandbox::reset_sync_state(&sandbox_root) {
            Ok(()) => rep.log("Fresh sandbox: sync state deleted"),
            Err(e) => rep.log(format!("Could not delete the sync state: {e}")),
        }
    }
    let progress_rep = rep.clone();
    let progress = move |p: sandbox::SyncProgress| {
        if let Some(file) = &p.file {
            progress_rep.log(format!("Sync {}/{} {}: {}", p.index + 1, p.total, p.name, file.display()));
        }
    };
    let sync_report = sandbox::sync(&plans, &sandbox_root, &progress);
    flow.outcome.sync_report = sync_lines(&sync_report);
    for line in &flow.outcome.sync_report {
        rep.log(line.clone());
    }
    let stale = sync_report.sources.iter().filter(|s| matches!(s.status, SyncStatus::Stale(_) | SyncStatus::Missing)).count();
    let detail = format!("{} source(s), {} file(s) copied", sync_report.sources.len(), sync_report.copied_files());
    let state = if stale > 0 || !sync_report.errors.is_empty() {
        StepState::Warning(format!("{detail}, {stale} stale or missing"))
    } else {
        StepState::Done(detail)
    };
    flow.done(Step::Sync, state);
    if flow.cancelled(cancel) {
        drop(lock);
        return flow.abort("Stopped by the user".to_string());
    }

    // ---- 5. Relink
    flow.begin(Step::Relink);
    let relink_report = relink::relink(&sandbox_root, &root, true);
    let relink_text = relink_report.to_string();
    for line in relink_text.lines() {
        rep.log(format!("Relink: {line}"));
    }
    let detail = format!("{} link(s) rewritten", relink_report.rewritten_links());
    let state = if relink_report.errors.is_empty() {
        StepState::Done(detail)
    } else {
        StepState::Warning(format!("{detail}, {} error(s)", relink_report.errors.len()))
    };
    flow.outcome.relink_report = Some(relink_text);
    flow.done(Step::Relink, state);

    let Some(automation) = automation.filter(|_| opts.stage == DebugStage::Run) else {
        for s in [Step::Run, Step::Result] {
            rep.step(s, StepState::Skipped);
        }
        flow.outcome.status = if stale > 0 { RunStatus::Incomplete } else { RunStatus::Completed };
        flow.outcome.message = format!(
            "Sandbox synced: {} file(s) copied, {} link(s) rewritten",
            sync_report.copied_files(),
            relink_report.rewritten_links()
        );
        flow.outcome.duration = flow.t0.elapsed();
        drop(lock);
        return flow.outcome;
    };
    if flow.cancelled(cancel) {
        drop(lock);
        return flow.abort("Stopped by the user".to_string());
    }

    // ---- 6. Run
    flow.begin(Step::Run);
    let started = Local::now();
    let run_t0 = Instant::now();
    let run_dir = match new_run_dir(r, &automation.id) {
        Ok(dir) => dir,
        Err(e) => {
            drop(lock);
            return flow.abort(format!("Could not create a run folder in {}: {e}", r.runs_dir().display()));
        }
    };
    let log_path = run_dir.join("output.log");
    let result_file = run_dir.join("result.json");
    let report_file = run_dir.join("resolved_paths.jsonl");
    flow.outcome.run_dir = Some(run_dir.clone());
    flow.outcome.log_path = Some(log_path.clone());
    let event_log = EventLog::open(&r.data_dir).ok();
    let marker = MarkerGuard::write(
        event_log.as_ref(),
        RunningMarker {
            id: events::new_id(),
            automation_id: automation.id.clone(),
            api_name: automation.api_name.clone(),
            mode: Mode::Development,
            pid: std::process::id(),
            started,
            timeout_s: opts.timeout.map(|t| t.as_secs_f64()),
            log_path: Some(log_path.clone()),
            run_dir: Some(run_dir.clone()),
        },
    );
    let mut env = base_env(&run_dir, &result_file);
    env.push(("AUTOMATION_SANDBOX_ROOT".to_string(), sandbox_root.to_string_lossy().into_owned()));
    env.push(("AUTOMATION_SANDBOX_MANAGED".to_string(), "1".to_string()));
    env.push(("AUTOMATION_SANDBOX_REPORT".to_string(), report_file.to_string_lossy().into_owned()));
    let spec = CommandSpec {
        program: r.development_python.clone(),
        args: vec!["-m".to_string(), automation.module.clone()],
        cwd: root.clone(),
        env,
    };
    log_line(&log_path, &format!("debug run of {} ({}) started {}", automation.id, automation.module, started.to_rfc3339()));
    log_line(&log_path, &format!("sandbox {}", sandbox_root.display()));
    rep.log(format!("Running {} -m {} in {}", spec.program.display(), automation.module, root.display()));

    let error_watch = ErrorTxtWatch::before(automation.error_txt());
    let mut guard = ExcelGuard::new(&sandbox_root, &root);
    let mut last_guard: Option<Instant> = None;
    let strict = r.strict_excel_guard;
    let lock_ref = lock.as_ref();
    let run_files = RunFiles::in_dir(&run_dir);
    let mut poll = || -> Option<String> {
        if cancel.load(Ordering::SeqCst) {
            return Some("Stopped by the user".to_string());
        }
        if let Some(reason) = gate_cancelled(&run_files) {
            return Some(reason);
        }
        if lock_ref.is_some_and(|l| l.is_yield_requested()) {
            return Some("Stopped: a production run needs the machine".to_string());
        }
        if last_guard.is_none_or(|t| t.elapsed() >= GUARD_INTERVAL) {
            last_guard = Some(Instant::now());
            for path in guard.scan(&ctx.system.open_documents()) {
                rep.log(format!("Excel guard: {} is open outside the sandbox", path.display()));
                if strict {
                    return Some(format!("Stopped by the Excel guard: {} is open outside the sandbox", path.display()));
                }
            }
        }
        None
    };
    let run = run_child(&spec, &log_path, opts.timeout, rep, &mut poll);
    let (status, mut message, exit_code) = match run {
        Err(e) => (RunStatus::Failed, format!("Launch failed: could not start {}: {e}", spec.program.display()), None),
        Ok(child) => {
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
                        opts.timeout.unwrap_or_default(),
                        &child.stderr_tail,
                        error_txt.as_deref(),
                    )
                }
            };
            (status, message, child.exit_code)
        }
    };
    if status == RunStatus::Cancelled {
        // Debug runs never reach the API; only the sandbox files are undone.
        let undo = undo_cancelled_run(ctx, rep, automation.category, &run_dir);
        message = format!("Cancelled by the user before any database write: {}", undo.summary());
    }
    let run_state = match status {
        RunStatus::Failed => StepState::Failed(message.clone()),
        RunStatus::Cancelled => StepState::Warning(message.clone()),
        _ => StepState::Done(format!("exit code {}", exit_code.map(|c| c.to_string()).unwrap_or_else(|| "-".into()))),
    };
    flow.done(Step::Run, run_state);

    // ---- 7. Result
    flow.begin(Step::Result);
    let records = sandbox::read_resolved_paths(&report_file);
    let (inputs, inputs_summary) = inputs_report(Some(&sync_report), &records);
    let (excel, excel_summary) = guard.report();
    if opts.close_apps_after {
        close_category_apps(ctx, rep, automation.category, false);
    }
    log_line(&log_path, &format!("{status}: {message}"));
    let event = RunEvent {
        automation_id: automation.id.clone(),
        api_name: automation.api_name.clone(),
        mode: Mode::Development,
        status,
        message: message.clone(),
        exit_code,
        started,
        finished: Local::now(),
        duration_s: run_t0.elapsed().as_secs_f64(),
        log_path: Some(log_path.clone()),
        run_dir: Some(run_dir.clone()),
        api_run_id: None,
        source: events::SOURCE_AUTOMON.to_string(),
        inputs_summary: Some(inputs_summary),
        excel_summary: Some(excel_summary),
        ..RunEvent::default()
    };
    if let Some(log) = &event_log {
        if let Err(e) = log.append(&event) {
            rep.log(format!("Could not append the event: {e}"));
        }
    }
    drop(marker);
    drop(lock);
    let result_state = match status {
        RunStatus::Completed => StepState::Done(status.to_string()),
        RunStatus::Incomplete => StepState::Warning(status.to_string()),
        RunStatus::Failed => StepState::Failed(status.to_string()),
        RunStatus::Cancelled => StepState::Warning(status.to_string()),
    };
    flow.done(Step::Result, result_state);
    rep.log(format!("{status}: {message}"));
    let mut outcome = flow.outcome;
    outcome.status = status;
    outcome.message = message;
    outcome.exit_code = exit_code;
    outcome.inputs_report = inputs;
    outcome.excel_report = excel;
    outcome.event = Some(event);
    outcome.duration = flow.t0.elapsed();
    outcome
}

fn sync_lines(report: &SyncReport) -> Vec<String> {
    let mut lines: Vec<String> = report
        .sources
        .iter()
        .map(|s| {
            let mut line = format!("{}: {} ({})", s.name, s.status, s.sandbox.display());
            if !s.errors.is_empty() {
                line.push_str(&format!(" errors: {}", s.errors.join("; ")));
            }
            line
        })
        .collect();
    lines.extend(report.errors.iter().map(|e| format!("Sandbox: {e}")));
    lines
}

fn is_empty_location(path: &Path) -> bool {
    match fs::metadata(path) {
        Ok(meta) if meta.is_dir() => fs::read_dir(path).map(|mut d| d.next().is_none()).unwrap_or(true),
        Ok(_) => false,
        Err(_) => true,
    }
}

/// Inputs report: sync status per source (up to date / refreshed / stale /
/// missing) and the non-source locations the script resolved that are empty.
pub fn inputs_report(sync: Option<&SyncReport>, records: &[ResolvedPathRecord]) -> (Vec<String>, String) {
    let mut lines = Vec::new();
    let (mut up, mut refreshed, mut stale, mut missing) = (0, 0, 0, 0);
    if let Some(sync) = sync {
        for s in &sync.sources {
            let label = match &s.status {
                SyncStatus::UpToDate => {
                    up += 1;
                    "Up to date".to_string()
                }
                SyncStatus::Refreshed(n) => {
                    refreshed += 1;
                    format!("Refreshed ({n} file(s))")
                }
                SyncStatus::Stale(reason) => {
                    stale += 1;
                    format!("Stale ({reason})")
                }
                SyncStatus::Missing => {
                    missing += 1;
                    "Missing".to_string()
                }
            };
            lines.push(format!("{label}: {} -> {}", s.name, s.sandbox.display()));
        }
    }
    let mut seen = BTreeSet::new();
    let mut empty = 0;
    for rec in records {
        let Some(sandbox_path) = rec.sandbox.as_deref().filter(|s| !s.is_empty()) else { continue };
        if !seen.insert((rec.name.clone(), sandbox_path.to_lowercase())) {
            continue;
        }
        let path = Path::new(sandbox_path);
        if !rec.is_source && (!rec.exists || is_empty_location(path)) {
            empty += 1;
            lines.push(format!("Empty non-source location: {} -> {sandbox_path}", rec.name));
        } else if rec.is_source && !rec.exists && !path.exists() {
            lines.push(format!("Source not in the sandbox: {} -> {sandbox_path}", rec.name));
        }
    }
    let summary = format!(
        "{up} up to date, {refreshed} refreshed, {stale} stale, {missing} missing; {empty} empty non-source location(s); {} path(s) resolved",
        seen.len()
    );
    (lines, summary)
}

/// Flags documents open outside the sandbox and the development root.
pub struct ExcelGuard {
    sandbox: PathBuf,
    root: PathBuf,
    flagged: Vec<PathBuf>,
    scans: usize,
}

impl ExcelGuard {
    /// Guard for a sandbox and development root.
    pub fn new(sandbox: &Path, root: &Path) -> ExcelGuard {
        ExcelGuard { sandbox: sandbox.to_path_buf(), root: root.to_path_buf(), flagged: Vec::new(), scans: 0 }
    }

    /// Check the open documents; returns the newly flagged ones.
    pub fn scan(&mut self, open: &[PathBuf]) -> Vec<PathBuf> {
        self.scans += 1;
        let mut new = Vec::new();
        for path in open {
            if is_under(path, &self.sandbox) || is_under(path, &self.root) {
                continue;
            }
            let key = path.to_string_lossy().to_lowercase();
            if self.flagged.iter().any(|p| p.to_string_lossy().to_lowercase() == key) {
                continue;
            }
            self.flagged.push(path.clone());
            new.push(path.clone());
        }
        new
    }

    /// Report lines and summary.
    pub fn report(&self) -> (Vec<String>, String) {
        let lines: Vec<String> = self.flagged.iter().map(|p| format!("Opened outside the sandbox: {}", p.display())).collect();
        let summary = if self.flagged.is_empty() {
            format!("No document opened outside the sandbox ({} check(s))", self.scans)
        } else {
            format!("{} document(s) opened outside the sandbox", self.flagged.len())
        };
        (lines, summary)
    }
}
