//! Run engine shared by the CLI and the window: production runs
//! ([`production::run_production`]) and debug runs ([`debug::run_debug`]).
//!
//! Progress, live output and questions travel through a [`Reporter`]
//! (an `mpsc` channel of [`EngineEvent`]s); the caller decides how to show
//! them. Everything that touches machine-wide state (office applications,
//! running automations, the PAD robot, the Running Object Table, the API and
//! its credential) goes through the [`System`] trait; the machine lock
//! directory, data folder and roots come from the [`Context`].

pub mod debug;
pub mod production;

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use automon_core::api::ApiClient;
use automon_core::events::{EventLog, RunEvent, RunningMarker};
use automon_core::runctl::{self, GateState, RunFiles, UndoReport};
use automon_core::{Category, Mode, ResolvedSettings, RunStatus, Settings};
use automon_win::lock::LockDir;
use automon_win::procs::{AppKind, AppState, CloseOutcome, OfficeApp, ProcInfo};
use automon_win::runner::{CommandSpec, OutputLine, RunningJob};

pub use debug::{run_debug, DebugOptions, DebugStage};
pub use production::{run_production, ProductionOptions};

/// Environment variable that moves the machine lock directory (tests,
/// side-by-side installs). Unset = `C:\ProgramData\automon`.
pub const LOCK_DIR_ENV: &str = "AUTOMON_LOCK_DIR";

/// Lock directory from [`LOCK_DIR_ENV`], else the machine-wide default.
pub fn default_lock_dir() -> LockDir {
    std::env::var_os(LOCK_DIR_ENV)
        .filter(|v| !v.is_empty())
        .map(LockDir::new)
        .unwrap_or_else(LockDir::default_location)
}

/// Monitor API operations used by production runs.
pub trait Api: Send {
    /// Register a run start; `Ok(None)` when the automation is not registered.
    fn start(&self, api_name: &str, machine: &str) -> anyhow::Result<Option<String>>;
    /// Report a final Failed/Incomplete status.
    fn finish(&self, run_id: &str, status: RunStatus, message: &str) -> anyhow::Result<()>;
    /// Drop a cancelled run from the monitor.
    fn cancel(&self, run_id: &str) -> anyhow::Result<()>;
}

impl Api for ApiClient {
    fn start(&self, api_name: &str, machine: &str) -> anyhow::Result<Option<String>> {
        ApiClient::start(self, api_name, machine)
    }

    fn finish(&self, run_id: &str, status: RunStatus, message: &str) -> anyhow::Result<()> {
        ApiClient::finish(self, run_id, status, message)
    }

    fn cancel(&self, run_id: &str) -> anyhow::Result<()> {
        ApiClient::cancel(self, run_id)
    }
}

/// Machine-wide side effects, replaceable in tests.
pub trait System: Send + Sync {
    /// Running Excel/SAP processes with their window state.
    fn office_apps(&self, names: &[String], kind: AppKind) -> Vec<OfficeApp>;
    /// Close a process (`WM_CLOSE`, then terminate after `graceful`).
    fn close_app(&self, pid: u32, graceful: Duration) -> CloseOutcome;
    /// Python automation processes under `roots` (or `-m automations.`).
    fn running_automations(&self, roots: &[PathBuf]) -> Vec<ProcInfo>;
    /// Whether Power Automate Desktop's robot is running.
    fn pad_robot_running(&self) -> bool;
    /// Files open in the Running Object Table (Excel workbooks and others).
    fn open_documents(&self) -> Vec<PathBuf>;
    /// API client for `url`; `Err(reason)` when no client can be made (no key).
    fn api(&self, url: &str) -> Result<Box<dyn Api>, String>;
    /// Whether a process id is alive (running markers).
    fn pid_alive(&self, pid: u32) -> bool;
}

/// Everything a run needs besides its options.
#[derive(Clone)]
pub struct Context {
    /// Raw settings (automation overrides are read from here).
    pub settings: Settings,
    /// Settings with placeholders expanded.
    pub resolved: ResolvedSettings,
    /// Machine lock directory.
    pub lock_dir: LockDir,
    /// Side effects.
    pub system: Arc<dyn System>,
    /// Machine name sent to the API.
    pub machine: String,
}

impl Context {
    /// Context for the real machine: settings resolved from the environment,
    /// lock directory from [`LOCK_DIR_ENV`] or the machine-wide default.
    pub fn new(settings: Settings, system: Arc<dyn System>) -> Context {
        Context::with_lock_dir(settings, system, default_lock_dir())
    }

    /// Context for the real machine with an explicit lock directory.
    pub fn with_lock_dir(settings: Settings, system: Arc<dyn System>, lock_dir: LockDir) -> Context {
        let resolved = settings.resolved();
        Context { settings, resolved, lock_dir, system, machine: automon_core::api::machine_name() }
    }

    /// Context with explicit pieces (tests).
    pub fn with(settings: Settings, resolved: ResolvedSettings, lock_dir: LockDir, system: Arc<dyn System>) -> Context {
        Context { settings, resolved, lock_dir, system, machine: "TEST-MACHINE".to_string() }
    }
}

/// Steps of a debug run, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Step {
    /// 1. Lock holder, running automations, PAD robot.
    RunningCheck,
    /// 2. Excel/SAP processes of the category.
    OfficeApps,
    /// 3. Production files the sync reads.
    FileChecks,
    /// 4. Sandbox sync.
    Sync,
    /// 5. Workbook relinking.
    Relink,
    /// 6. The Python script.
    Run,
    /// 7. Classification and reports.
    Result,
}

impl Step {
    /// All steps in order.
    pub const ALL: [Step; 7] =
        [Step::RunningCheck, Step::OfficeApps, Step::FileChecks, Step::Sync, Step::Relink, Step::Run, Step::Result];

    /// Label shown in the step checklist.
    pub fn label(self) -> &'static str {
        match self {
            Step::RunningCheck => "Nothing else running",
            Step::OfficeApps => "Excel / SAP processes",
            Step::FileChecks => "Production file checks",
            Step::Sync => "Sandbox sync",
            Step::Relink => "Workbook relink",
            Step::Run => "Run script",
            Step::Result => "Result",
        }
    }
}

/// State of one step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StepState {
    /// Not reached yet.
    Pending,
    /// In progress.
    Active,
    /// Finished fine (detail).
    Done(String),
    /// Finished with warnings (detail).
    Warning(String),
    /// Stopped the run (reason).
    Failed(String),
    /// Not part of this flow or not reached.
    Skipped,
}

/// A question the engine needs answered before it continues.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Question {
    /// Question text (may span lines).
    pub text: String,
    /// Button labels.
    pub options: Vec<String>,
    /// Index of the safe answer (Cancel), used when nobody can answer.
    pub safe: usize,
    /// Index of the answer that continues the run (`--yes`).
    pub proceed: usize,
}

/// Something the engine reports.
#[derive(Debug)]
pub enum EngineEvent {
    /// A step changed state.
    Step(Step, StepState),
    /// Informational line.
    Log(String),
    /// A line of script output.
    Output(OutputLine),
    /// A question; send the chosen option index back.
    Question(Question, Sender<usize>),
    /// The run ended (sent by the caller that ran the engine on a thread).
    Finished(Box<RunOutcome>),
}

/// Sends [`EngineEvent`]s. A reporter without a channel discards events and
/// answers every question with its safe option.
#[derive(Clone, Debug, Default)]
pub struct Reporter {
    tx: Option<Sender<EngineEvent>>,
}

impl Reporter {
    /// Reporter that sends to `tx`.
    pub fn new(tx: Sender<EngineEvent>) -> Reporter {
        Reporter { tx: Some(tx) }
    }

    /// Reporter that discards everything.
    pub fn silent() -> Reporter {
        Reporter { tx: None }
    }

    fn send(&self, event: EngineEvent) -> bool {
        self.tx.as_ref().is_some_and(|tx| tx.send(event).is_ok())
    }

    /// Informational line.
    pub fn log(&self, message: impl Into<String>) {
        self.send(EngineEvent::Log(message.into()));
    }

    /// Step state change.
    pub fn step(&self, step: Step, state: StepState) {
        self.send(EngineEvent::Step(step, state));
    }

    /// Script output line.
    pub fn output(&self, line: OutputLine) {
        self.send(EngineEvent::Output(line));
    }

    /// Final outcome.
    pub fn finished(&self, outcome: RunOutcome) {
        self.send(EngineEvent::Finished(Box::new(outcome)));
    }

    /// Ask a question and wait for the answer (the safe option when nobody
    /// listens or the answer is out of range).
    pub fn ask(&self, question: Question) -> usize {
        let safe = question.safe;
        let count = question.options.len();
        let (atx, arx) = mpsc::channel();
        if !self.send(EngineEvent::Question(question, atx)) {
            return safe;
        }
        match arx.recv() {
            Ok(answer) if answer < count => answer,
            _ => safe,
        }
    }
}

/// What a run produced.
#[derive(Clone, Debug)]
pub struct RunOutcome {
    /// Automation id (empty for `sync`).
    pub automation_id: String,
    /// Production or development.
    pub mode: Mode,
    /// Final status.
    pub status: RunStatus,
    /// Message.
    pub message: String,
    /// Python exit code, if it exited.
    pub exit_code: Option<i32>,
    /// The flow stopped before the script ran (refused or cancelled); no event.
    pub aborted: bool,
    /// Wall time of the whole flow.
    pub duration: Duration,
    /// Output log.
    pub log_path: Option<PathBuf>,
    /// Run folder.
    pub run_dir: Option<PathBuf>,
    /// API run id (production).
    pub api_run_id: Option<String>,
    /// API problems (production).
    pub api_errors: Vec<String>,
    /// Offline CSV written (production).
    pub offline_csv: Option<PathBuf>,
    /// The event appended to `events.jsonl`.
    pub event: Option<RunEvent>,
    /// Findings of the preflight checks (debug).
    pub findings: Vec<String>,
    /// Sync report lines (debug).
    pub sync_report: Vec<String>,
    /// Relink report (debug).
    pub relink_report: Option<String>,
    /// Inputs report lines (debug).
    pub inputs_report: Vec<String>,
    /// Excel guard report lines (debug).
    pub excel_report: Vec<String>,
}

impl RunOutcome {
    /// Empty Failed outcome.
    pub fn new(automation_id: &str, mode: Mode) -> RunOutcome {
        RunOutcome {
            automation_id: automation_id.to_string(),
            mode,
            status: RunStatus::Failed,
            message: String::new(),
            exit_code: None,
            aborted: false,
            duration: Duration::ZERO,
            log_path: None,
            run_dir: None,
            api_run_id: None,
            api_errors: Vec::new(),
            offline_csv: None,
            event: None,
            findings: Vec::new(),
            sync_report: Vec::new(),
            relink_report: None,
            inputs_report: Vec::new(),
            excel_report: Vec::new(),
        }
    }

    /// Exit code of the `automon` process: 0 completed, 2 incomplete,
    /// 1 failed or refused (also a debug flow stopped before the script ran),
    /// 3 cancelled with the Cancel button (files removed, run dropped).
    pub fn process_exit_code(&self) -> i32 {
        if self.aborted {
            1
        } else {
            self.status.exit_code()
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers shared by both flows

/// Office application families closed for a category: Excel for `other`;
/// SAP and, when `sap_scripts_close_excel`, Excel for `sap`.
pub fn app_targets(resolved: &ResolvedSettings, category: Category) -> Vec<(AppKind, Vec<String>)> {
    match category {
        Category::Other => vec![(AppKind::Excel, resolved.excel_process_names.clone())],
        Category::Sap => {
            let mut out = vec![(AppKind::Sap, resolved.sap_process_names.clone())];
            if resolved.sap_scripts_close_excel {
                out.push((AppKind::Excel, resolved.excel_process_names.clone()));
            }
            out
        }
    }
}

/// Every running Excel/SAP process of the category.
pub(crate) fn category_apps(ctx: &Context, category: Category) -> Vec<OfficeApp> {
    app_targets(&ctx.resolved, category)
        .into_iter()
        .flat_map(|(kind, names)| ctx.system.office_apps(&names, kind))
        .collect()
}

pub(crate) fn describe_app(app: &OfficeApp) -> String {
    let kind = match app.kind {
        AppKind::Excel => "Excel",
        AppKind::Sap => "SAP",
    };
    let state = match &app.state {
        AppState::Zombie(reason) => format!("no window: {reason}"),
        AppState::Visible(titles) => format!("open: {}", titles.join(" | ")),
        AppState::Hung(titles) => format!("not responding: {}", titles.join(" | ")),
    };
    format!("{kind} {} (pid {}) {state}", app.name, app.pid)
}

pub(crate) fn describe_close(outcome: &CloseOutcome) -> String {
    match outcome {
        CloseOutcome::NotRunning => "already gone".to_string(),
        CloseOutcome::Closed => "closed".to_string(),
        CloseOutcome::Terminated => "terminated".to_string(),
        CloseOutcome::Failed(e) => format!("could not close: {e}"),
    }
}

/// Close every running Excel/SAP process of the category (zombies only
/// when `zombies_only`). Returns how many were found.
pub(crate) fn close_category_apps(ctx: &Context, rep: &Reporter, category: Category, zombies_only: bool) -> usize {
    let apps = category_apps(ctx, category);
    for app in &apps {
        if zombies_only && !app.is_zombie() {
            rep.log(format!("Left open: {}", describe_app(app)));
            continue;
        }
        let graceful = if app.is_zombie() { Duration::from_secs(2) } else { Duration::from_secs(10) };
        let outcome = ctx.system.close_app(app.pid, graceful);
        rep.log(format!("Closing {}: {}", describe_app(app), describe_close(&outcome)));
    }
    apps.len()
}

/// New run folder `<data_dir>\runs\<time>_<id>_<short>`.
pub(crate) fn new_run_dir(resolved: &ResolvedSettings, automation_id: &str) -> io::Result<PathBuf> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let short: String = automon_core::events::new_id().chars().take(6).collect();
    let safe_id: String =
        automation_id.chars().map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect();
    let dir = resolved.runs_dir().join(format!("{stamp}_{safe_id}_{short}"));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Running marker that removes itself when dropped.
pub(crate) struct MarkerGuard {
    log: Option<EventLog>,
    id: String,
}

impl MarkerGuard {
    pub(crate) fn write(log: Option<&EventLog>, marker: RunningMarker) -> MarkerGuard {
        let id = marker.id.clone();
        let log = log.cloned();
        if let Some(log) = &log {
            let _ = log.write_running(&marker);
        }
        MarkerGuard { log, id }
    }
}

impl Drop for MarkerGuard {
    fn drop(&mut self) {
        if let Some(log) = &self.log {
            let _ = log.remove_running(&self.id);
        }
    }
}

/// Snapshot of a script's `error.txt` before the run, to pick up only
/// content written after the start.
pub(crate) struct ErrorTxtWatch {
    path: PathBuf,
    before: Option<(Option<SystemTime>, Vec<u8>)>,
}

impl ErrorTxtWatch {
    pub(crate) fn before(path: PathBuf) -> ErrorTxtWatch {
        let before = fs::read(&path).ok().map(|bytes| (fs::metadata(&path).and_then(|m| m.modified()).ok(), bytes));
        ErrorTxtWatch { path, before }
    }

    /// Content written after [`ErrorTxtWatch::before`], if any.
    pub(crate) fn after(&self) -> Option<String> {
        let bytes = fs::read(&self.path).ok()?;
        let modified = fs::metadata(&self.path).and_then(|m| m.modified()).ok();
        let changed = match &self.before {
            None => true,
            Some((old_time, old_bytes)) => *old_bytes != bytes || *old_time != modified,
        };
        let text = String::from_utf8_lossy(&bytes).trim().to_string();
        (changed && !text.is_empty()).then_some(text)
    }
}

/// What happened to the child process.
pub(crate) struct ChildRun {
    pub(crate) exit_code: Option<i32>,
    pub(crate) timed_out: bool,
    pub(crate) stopped: Option<String>,
    pub(crate) stderr_tail: Vec<String>,
}

/// Spawn `spec` (output to `log` and the reporter), wait until it exits, the
/// timeout passes or `poll` returns a stop reason (checked about every
/// 250 ms). The whole job is killed on timeout or stop.
pub(crate) fn run_child(
    spec: &CommandSpec,
    log: &Path,
    timeout: Option<Duration>,
    rep: &Reporter,
    poll: &mut dyn FnMut() -> Option<String>,
) -> io::Result<ChildRun> {
    let (otx, orx) = mpsc::channel::<OutputLine>();
    let job = RunningJob::spawn(spec, log, otx)?;
    rep.log(format!("Started pid {}", job.pid()));
    let forward_rep = rep.clone();
    let forwarder = thread::spawn(move || {
        for line in orx {
            forward_rep.output(line);
        }
    });
    let started = Instant::now();
    let mut run = ChildRun { exit_code: None, timed_out: false, stopped: None, stderr_tail: Vec::new() };
    loop {
        if let Some(code) = job.wait_timeout(Duration::from_millis(250)) {
            run.exit_code = Some(code);
            break;
        }
        if timeout.is_some_and(|t| started.elapsed() >= t) {
            run.timed_out = true;
        } else if let Some(reason) = poll() {
            run.stopped = Some(reason);
        }
        if run.timed_out || run.stopped.is_some() {
            if let Err(e) = job.kill() {
                rep.log(format!("Could not kill the script: {e}"));
            }
            run.exit_code = job.wait_timeout(Duration::from_secs(10));
            break;
        }
    }
    run.stderr_tail = job.stderr_tail();
    drop(job);
    // Give the forwarder a moment to pass on the last lines; never block on
    // pipes a grandchild might still hold.
    let deadline = Instant::now() + Duration::from_secs(2);
    while !forwarder.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    Ok(run)
}

/// Append a line to the run log (best effort).
pub(crate) fn log_line(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "[automon] {text}");
    }
}

/// Environment for every Python child: output settings, the result file
/// and the run-control files of the run folder (see [`runctl`]).
pub(crate) fn base_env(run_dir: &Path, result_file: &Path) -> Vec<(String, String)> {
    let mut env = vec![
        ("PYTHONUNBUFFERED".to_string(), "1".to_string()),
        ("PYTHONIOENCODING".to_string(), "utf-8".to_string()),
        ("AUTOMATION_LOCAL_RESULT_FILE".to_string(), result_file.to_string_lossy().into_owned()),
    ];
    env.extend(RunFiles::in_dir(run_dir).env());
    env
}

/// Stop reason [`run_child`] reports when the Cancel button won the commit gate.
pub(crate) const CANCEL_REASON: &str = "Cancelled by the user";

/// `Some(CANCEL_REASON)` once the commit gate of the run says cancel.
pub(crate) fn gate_cancelled(files: &RunFiles) -> Option<String> {
    (files.gate() == GateState::Cancelled).then(|| CANCEL_REASON.to_string())
}

/// After a cancel: close the category's Excel/SAP (they may hold the files
/// open), then undo what the script recorded in `artifacts.jsonl`.
pub(crate) fn undo_cancelled_run(ctx: &Context, rep: &Reporter, category: Category, run_dir: &Path) -> UndoReport {
    close_category_apps(ctx, rep, category, false);
    let files = RunFiles::in_dir(run_dir);
    let artifacts = runctl::read_artifacts(&files.artifacts);
    let report = runctl::undo(&artifacts, UNDO_ATTEMPTS, UNDO_RETRY_DELAY);
    rep.log(format!("Cancel cleanup: {}", report.summary()));
    for dir in &report.dirs_kept {
        rep.log(format!("Cancel cleanup: kept {} (it holds files the run did not create)", dir.display()));
    }
    for error in &report.errors {
        rep.log(format!("Cancel cleanup: {error}"));
    }
    report
}

/// Attempts and delay for files still locked right after the kill.
const UNDO_ATTEMPTS: u32 = 5;
const UNDO_RETRY_DELAY: Duration = Duration::from_secs(1);

/// Case-insensitive "is `path` inside `base`" on normalized strings.
pub(crate) fn is_under(path: &Path, base: &Path) -> bool {
    if base.as_os_str().is_empty() {
        return false;
    }
    let norm = |p: &Path| {
        let s = p.to_string_lossy().replace('/', "\\");
        let s = s.strip_prefix(r"\\?\").unwrap_or(&s).trim_end_matches('\\').to_lowercase();
        s
    };
    let (p, b) = (norm(path), norm(base));
    p == b || p.starts_with(&format!("{b}\\"))
}

/// Duration as `1 h 02 min`, `3 min 05 s` or `12 s`.
pub fn format_duration(d: Duration) -> String {
    let secs = d.as_secs();
    if secs >= 3600 {
        format!("{} h {:02} min", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{} min {:02} s", secs / 60, secs % 60)
    } else {
        format!("{:.1} s", d.as_secs_f64())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_under_is_case_insensitive() {
        assert!(is_under(Path::new(r"C:\Sandbox\home\a.xlsx"), Path::new(r"c:\sandbox")));
        assert!(is_under(Path::new(r"C:\Sandbox"), Path::new(r"c:\sandbox\")));
        assert!(!is_under(Path::new(r"C:\Sandbox2\a.xlsx"), Path::new(r"c:\sandbox")));
        assert!(!is_under(Path::new(r"C:\x"), Path::new("")));
    }

    #[test]
    fn reporter_without_listener_answers_safe() {
        let q = Question { text: "?".into(), options: vec!["Go".into(), "Cancel".into()], safe: 1, proceed: 0 };
        assert_eq!(Reporter::silent().ask(q.clone()), 1);
        let (tx, rx) = mpsc::channel();
        let rep = Reporter::new(tx);
        let t = thread::spawn(move || {
            if let Ok(EngineEvent::Question(_, answer)) = rx.recv() {
                answer.send(0).unwrap();
            }
        });
        assert_eq!(rep.ask(q), 0);
        t.join().unwrap();
    }

    #[test]
    fn durations_format() {
        assert_eq!(format_duration(Duration::from_secs(3725)), "1 h 02 min");
        assert_eq!(format_duration(Duration::from_secs(185)), "3 min 05 s");
        assert_eq!(format_duration(Duration::from_millis(1500)), "1.5 s");
    }
}
