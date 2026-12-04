//! Engine tests: fake roots in temp folders, the fake Python scripts run for
//! real with the workspace venv, everything machine-wide faked.

mod common;

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use automon::engine::{
    run_debug, run_production, Context, DebugOptions, DebugStage, EngineEvent, ProductionOptions, Question, Reporter,
    RunOutcome, Step, StepState,
};
use automon_core::events::OFFLINE_CSV_HEADER;
use automon_core::runctl::{self, GateState, RunFiles};
use automon_core::{Mode, RunStatus};
use automon_win::lock::{LockDir, LockKind};
use automon_win::procs::{AppKind, AppState, ProcInfo};
use common::{FakeSystem, Fixture, StubApi};

fn production(ctx: &Context, id: &str, timeout_hours: Option<f64>) -> RunOutcome {
    let opts = ProductionOptions { automation_id: id.to_string(), timeout_hours };
    run_production(ctx, &opts, &Reporter::silent(), &AtomicBool::new(false))
}

fn debug_opts(id: &str) -> DebugOptions {
    DebugOptions {
        automation_id: Some(id.to_string()),
        stage: DebugStage::Run,
        timeout: Some(Duration::from_secs(60)),
        ..DebugOptions::default()
    }
}

struct DebugRun {
    outcome: RunOutcome,
    questions: Vec<Question>,
    steps: Vec<(Step, StepState)>,
}

/// Run a debug flow on a thread; `answer` picks question answers and
/// `on_output` sees every output line (with the cancel flag).
fn debug_with(
    ctx: &Context,
    opts: DebugOptions,
    mut answer: impl FnMut(&Question) -> usize,
    mut on_output: impl FnMut(&str, &AtomicBool),
) -> DebugRun {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let worker_cancel = Arc::clone(&cancel);
    let ctx = ctx.clone();
    let worker = thread::spawn(move || {
        let rep = Reporter::new(tx);
        run_debug(&ctx, &opts, &rep, &worker_cancel)
    });
    let mut questions = Vec::new();
    let mut steps = Vec::new();
    for event in rx {
        match event {
            EngineEvent::Question(q, reply) => {
                let a = answer(&q);
                questions.push(q);
                reply.send(a).unwrap();
            }
            EngineEvent::Step(s, st) => steps.push((s, st)),
            EngineEvent::Output(line) => on_output(&line.text, &cancel),
            _ => {}
        }
    }
    DebugRun { outcome: worker.join().unwrap(), questions, steps }
}

fn debug_simple(ctx: &Context, opts: DebugOptions) -> DebugRun {
    debug_with(ctx, opts, |q| q.safe, |_, _| {})
}

fn reached(run: &DebugRun, step: Step) -> bool {
    run.steps.iter().any(|(s, st)| *s == step && *st == StepState::Active)
}

// ---------------------------------------------------------------------------
// Production

#[test]
fn production_completed_reports_start_only_and_closes_zombies() {
    let f = Fixture::new();
    let api = StubApi::start();
    let system = FakeSystem::with_key("test-key");
    system.add_app(101, AppKind::Excel, "EXCEL.EXE", AppState::Zombie("no visible window".into()));
    system.add_app(102, AppKind::Excel, "excel.exe", AppState::Visible(vec!["Book1".into()]));
    system.add_app(103, AppKind::Sap, "saplogon.exe", AppState::Zombie("no visible window".into()));
    let mut settings = f.settings();
    settings.api_url = api.url.clone();
    let ctx = f.ctx(settings, Arc::clone(&system));

    let out = production(&ctx, "FAKE_OK", None);
    assert_eq!(out.status, RunStatus::Completed, "{}", out.message);
    assert_eq!(out.message, "all done");
    assert_eq!(out.process_exit_code(), 0);
    assert_eq!(out.exit_code, Some(0));
    assert_eq!(out.api_run_id.as_deref(), Some("stub-run-1"));
    assert_eq!(api.paths(), vec!["/api/runs/start"]);
    let start_body = &api.requests.lock().unwrap()[0].1;
    assert!(start_body.contains("FAKE OK"), "{start_body}");
    // Only the zombie Excel is closed for an `other` script; SAP untouched.
    assert_eq!(system.closed(), vec![101]);
    // The script saw the run id.
    let result = fs::read_to_string(out.run_dir.as_ref().unwrap().join("result.json")).unwrap();
    assert!(result.contains("stub-run-1"));
    let log = fs::read_to_string(out.log_path.as_ref().unwrap()).unwrap();
    assert!(log.contains("[out] hello from fake_ok"), "{log}");
    let events = f.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].status, RunStatus::Completed);
    assert_eq!(events[0].mode, Mode::Production);
    assert_eq!(events[0].automation_id, "fake_ok");
    assert!(out.offline_csv.is_none());
    assert!(!f.offline.exists());
    // Running marker removed, lock released.
    assert_eq!(fs::read_dir(f.data_dir.join("running")).map(|d| d.count()).unwrap_or(0), 0);
    assert!(LockDir::new(&f.lock_dir).holder().is_none());
}

#[test]
fn production_incomplete_from_result_json() {
    let f = Fixture::new();
    let api = StubApi::start();
    let mut settings = f.settings();
    settings.api_url = api.url.clone();
    let ctx = f.ctx(settings, FakeSystem::with_key("k"));
    let out = production(&ctx, "fake_incomplete", None);
    assert_eq!(out.status, RunStatus::Incomplete);
    assert_eq!(out.message, "2 left");
    assert_eq!(out.process_exit_code(), 2);
    assert_eq!(api.paths(), vec!["/api/runs/start"]);
}

#[test]
fn production_raise_sends_fail() {
    let f = Fixture::new();
    let api = StubApi::start();
    let system = FakeSystem::with_key("k");
    system.add_app(201, AppKind::Excel, "excel.exe", AppState::Visible(vec!["Report.xlsx".into()]));
    let mut settings = f.settings();
    settings.api_url = api.url.clone();
    let ctx = f.ctx(settings, Arc::clone(&system));
    let out = production(&ctx, "fake_raise", None);
    assert_eq!(out.status, RunStatus::Failed);
    assert_eq!(out.process_exit_code(), 1);
    assert!(out.message.starts_with("Exit code 1"), "{}", out.message);
    assert!(out.message.contains("RuntimeError: boom"), "{}", out.message);
    assert_eq!(api.paths(), vec!["/api/runs/start", "/api/runs/fail"]);
    let fail_body = &api.requests.lock().unwrap()[1].1;
    assert!(fail_body.contains("stub-run-1") && fail_body.contains("boom"), "{fail_body}");
    // A failed run closes the category's apps, visible ones included.
    assert_eq!(system.closed(), vec![201]);
    assert_eq!(f.events()[0].status, RunStatus::Failed);
}

#[test]
fn production_error_txt_written_during_run_is_used() {
    let f = Fixture::new();
    let other = f.prod_root.join("automations").join("other");
    fs::write(other.join("error.txt"), "old crash").unwrap();
    fs::write(
        other.join("fake_errtxt.py"),
        "import sys, os\nif __name__ == \"__main__\":\n    open(os.path.join(os.path.dirname(__file__), 'error.txt'), 'w').write('fresh crash text')\n    sys.exit(3)\n",
    )
    .unwrap();
    let ctx = f.ctx(f.settings(), FakeSystem::new());
    let out = production(&ctx, "fake_errtxt", None);
    assert_eq!(out.status, RunStatus::Failed);
    assert_eq!(out.message, "Exit code 3: fresh crash text");
}

#[test]
fn production_no_result_sends_incomplete() {
    let f = Fixture::new();
    let api = StubApi::start();
    let mut settings = f.settings();
    settings.api_url = api.url.clone();
    let ctx = f.ctx(settings, FakeSystem::with_key("k"));
    let out = production(&ctx, "fake_noresult", None);
    assert_eq!(out.status, RunStatus::Incomplete);
    assert_eq!(out.message, "Script ended without reporting a result");
    assert_eq!(out.process_exit_code(), 2);
    assert_eq!(api.paths(), vec!["/api/runs/start", "/api/runs/incomplete"]);
}

/// Start a production run on a thread and wait until its script wrote
/// `progress.json`; returns the run folder and the thread.
fn start_and_wait_for_progress(
    ctx: &Context,
    f: &Fixture,
    id: &str,
) -> (std::path::PathBuf, thread::JoinHandle<RunOutcome>) {
    let run_ctx = ctx.clone();
    let opts = ProductionOptions { automation_id: id.to_string(), timeout_hours: None };
    let handle = thread::spawn(move || run_production(&run_ctx, &opts, &Reporter::silent(), &AtomicBool::new(false)));
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let found = fs::read_dir(f.data_dir.join("runs"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .find(|d| d.join("progress.json").is_file());
        if let Some(dir) = found {
            return (dir, handle);
        }
        assert!(Instant::now() < deadline, "the script never reported progress");
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn production_cancel_undoes_files_and_drops_the_run() {
    let f = Fixture::new();
    let api = StubApi::start();
    let system = FakeSystem::with_key("k");
    let mut settings = f.settings();
    settings.api_url = api.url.clone();
    let ctx = f.ctx(settings, Arc::clone(&system));

    let (run_dir, handle) = start_and_wait_for_progress(&ctx, &f, "fake_cancel");
    let files = RunFiles::in_dir(&run_dir);
    let progress = files.progress().unwrap();
    assert_eq!((progress.done, progress.total), (1, Some(3)));
    assert_eq!(progress.run_id.as_deref(), Some("stub-run-1"));
    assert!(run_dir.join("out").join("made.txt").is_file());
    assert_eq!(runctl::request_cancel(&files.gate).unwrap(), GateState::Cancelled);

    let out = handle.join().unwrap();
    assert_eq!(out.status, RunStatus::Cancelled, "{}", out.message);
    assert_eq!(out.process_exit_code(), 3);
    assert!(out.message.contains("1 file(s) deleted, 1 restored, 1 folder(s) removed"), "{}", out.message);
    assert!(!run_dir.join("out").exists());
    assert_eq!(fs::read_to_string(run_dir.join("existing.txt")).unwrap(), "old");
    assert_eq!(api.paths(), vec!["/api/runs/start", "/api/runs/cancel"]);
    assert!(api.requests.lock().unwrap()[1].1.contains("stub-run-1"));
    let events = f.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].status, RunStatus::Cancelled);
    assert!(out.offline_csv.is_none());
}

#[test]
fn production_cancel_after_commit_is_refused() {
    let f = Fixture::new();
    let api = StubApi::start();
    let system = FakeSystem::with_key("k");
    let mut settings = f.settings();
    settings.api_url = api.url.clone();
    let ctx = f.ctx(settings, Arc::clone(&system));

    let (run_dir, handle) = start_and_wait_for_progress(&ctx, &f, "fake_commit");
    let gate = RunFiles::in_dir(&run_dir).gate;
    assert_eq!(runctl::request_cancel(&gate).unwrap(), GateState::Committed("logdata write".into()));
    let out = handle.join().unwrap();
    assert_eq!(out.status, RunStatus::Completed, "{}", out.message);
    assert_eq!(api.paths(), vec!["/api/runs/start"]);
}

#[test]
fn production_timeout_kills_and_fails() {
    let f = Fixture::new();
    let api = StubApi::start();
    let system = FakeSystem::with_key("k");
    system.add_app(301, AppKind::Excel, "excel.exe", AppState::Visible(vec!["Hung.xlsx".into()]));
    let mut settings = f.settings();
    settings.api_url = api.url.clone();
    let ctx = f.ctx(settings, Arc::clone(&system));
    let t0 = Instant::now();
    let out = production(&ctx, "fake_sleep", Some(3.0 / 3600.0));
    assert!(t0.elapsed() < Duration::from_secs(40), "took {:?}", t0.elapsed());
    assert_eq!(out.status, RunStatus::Failed);
    assert!(out.message.starts_with("Timeout error after"), "{}", out.message);
    assert_eq!(out.process_exit_code(), 1);
    assert_eq!(api.paths(), vec!["/api/runs/start", "/api/runs/fail"]);
    assert_eq!(system.closed(), vec![301]);
}

#[test]
fn production_api_unreachable_writes_offline_csv() {
    let f = Fixture::new();
    let mut settings = f.settings();
    settings.api_url = common::unused_port_url();
    let ctx = f.ctx(settings, FakeSystem::with_key("k"));
    let out = production(&ctx, "fake_noresult", None);
    assert_eq!(out.status, RunStatus::Incomplete);
    assert!(!out.api_errors.is_empty());
    let csv = out.offline_csv.clone().expect("offline CSV");
    assert!(csv.starts_with(&f.offline), "{}", csv.display());
    let text = fs::read_to_string(&csv).unwrap();
    assert!(text.starts_with('\u{feff}'));
    assert!(text.contains(OFFLINE_CSV_HEADER));
    assert!(text.contains("FAKE NORESULT,production,incomplete,0,Script ended without reporting a result"), "{text}");
    assert_eq!(f.events().len(), 1);
}

#[test]
fn production_without_api_key_writes_offline_csv() {
    let f = Fixture::new();
    let ctx = f.ctx(f.settings(), FakeSystem::new());
    let out = production(&ctx, "fake_ok", None);
    assert_eq!(out.status, RunStatus::Completed);
    assert!(out.offline_csv.is_some());
}

#[test]
fn production_refuses_development_root() {
    let f = Fixture::new();
    let mut settings = f.settings();
    settings.production_root = f.dev_root.to_string_lossy().into_owned();
    let system = FakeSystem::new();
    let ctx = f.ctx(settings, Arc::clone(&system));
    let out = production(&ctx, "fake_ok", None);
    assert_eq!(out.status, RunStatus::Failed);
    assert!(out.message.starts_with("Launch failed:"), "{}", out.message);
    assert!(out.message.contains("production"), "{}", out.message);
    assert_eq!(out.process_exit_code(), 1);
    assert!(out.run_dir.is_none());
    let events = f.events();
    assert_eq!(events.len(), 1);
    assert!(events[0].message.starts_with("Launch failed"));
}

#[test]
fn production_missing_python_is_launch_failed() {
    let f = Fixture::new();
    let api = StubApi::start();
    let mut settings = f.settings();
    settings.production_python = f.tmp.path().join("nope").join("python.exe").to_string_lossy().into_owned();
    settings.api_url = api.url.clone();
    let ctx = f.ctx(settings, FakeSystem::with_key("k"));
    let out = production(&ctx, "fake_ok", None);
    assert_eq!(out.status, RunStatus::Failed);
    assert!(out.message.starts_with("Launch failed:"), "{}", out.message);
    assert!(out.message.contains("Python interpreter not found"), "{}", out.message);
    assert_eq!(out.process_exit_code(), 1);
    assert_eq!(api.paths(), vec!["/api/runs/start", "/api/runs/fail"]);
    assert_eq!(f.events().len(), 1);
}

#[test]
fn production_unknown_automation_is_launch_failed() {
    let f = Fixture::new();
    let ctx = f.ctx(f.settings(), FakeSystem::new());
    let out = production(&ctx, "does_not_exist", None);
    assert!(out.message.starts_with("Launch failed: automation 'does_not_exist' not found"), "{}", out.message);
    assert_eq!(out.process_exit_code(), 1);
}

#[test]
fn production_lock_held_is_launch_failed() {
    let f = Fixture::new();
    let dir = LockDir::new(&f.lock_dir);
    let _held = dir.try_acquire(LockKind::Production, "E2E").unwrap().unwrap();
    let ctx = f.ctx(f.settings(), FakeSystem::new());
    let out = production(&ctx, "fake_ok", None);
    assert!(out.message.contains("machine lock is held by a production run of E2E"), "{}", out.message);
    assert_eq!(out.process_exit_code(), 1);
    assert_eq!(f.events().len(), 1);
}

#[test]
fn production_asks_a_debug_holder_to_yield_and_then_runs() {
    let f = Fixture::new();
    let dir = LockDir::new(&f.lock_dir);
    let held = dir.try_acquire(LockKind::Debug, "fake_ok").unwrap().unwrap();
    // Plays the debug run: gives the lock up when asked to yield.
    let holder = thread::spawn(move || {
        let t0 = Instant::now();
        while !held.is_yield_requested() && t0.elapsed() < Duration::from_secs(30) {
            thread::sleep(Duration::from_millis(50));
        }
        let asked = held.is_yield_requested();
        drop(held);
        asked
    });
    let mut settings = f.settings();
    settings.production_wait_minutes = 1;
    let ctx = f.ctx(settings, FakeSystem::new());
    let out = production(&ctx, "fake_ok", None);
    assert!(holder.join().unwrap(), "the production run must request a yield");
    assert_eq!(out.status, RunStatus::Completed, "{}", out.message);
    assert!(!dir.yield_requested(), "acquiring clears the request");
}

// ---------------------------------------------------------------------------
// Debug

#[test]
fn debug_run_passes_sandbox_env_and_reports_inputs() {
    let f = Fixture::new();
    let system = FakeSystem::with_key("never-used");
    let ctx = f.ctx(f.settings(), Arc::clone(&system));
    let run = debug_simple(&ctx, debug_opts("fake_env"));
    let out = run.outcome;
    assert!(!out.aborted, "{}", out.message);
    assert_eq!(out.status, RunStatus::Completed, "{}", out.message);
    assert_eq!(out.message, "env dumped");
    assert!(run.questions.is_empty());

    let run_dir = out.run_dir.clone().unwrap();
    let env: serde_json::Value = serde_json::from_str(&fs::read_to_string(run_dir.join("env.json")).unwrap()).unwrap();
    assert_eq!(env["PYTHONUNBUFFERED"], "1");
    assert_eq!(env["PYTHONIOENCODING"], "utf-8");
    assert_eq!(env["AUTOMATION_SANDBOX_MANAGED"], "1");
    assert_eq!(env["AUTOMATION_SANDBOX_ROOT"], f.sandbox.to_string_lossy().as_ref());
    assert_eq!(env["AUTOMATION_SANDBOX_REPORT"], run_dir.join("resolved_paths.jsonl").to_string_lossy().as_ref());
    assert_eq!(env["AUTOMATION_LOCAL_RESULT_FILE"], run_dir.join("result.json").to_string_lossy().as_ref());
    assert!(env["AUTOMATION_MONITOR_RUN_ID"].is_null());

    // The production input folder was mirrored into the sandbox.
    let copied: Vec<_> = walk(&f.sandbox).into_iter().filter(|p| p.ends_with("input.csv")).collect();
    assert_eq!(copied.len(), 1, "{copied:?}");
    assert!(out.sync_report.iter().any(|l| l.contains("input_folder")), "{:?}", out.sync_report);
    assert!(out.inputs_report.iter().any(|l| l.starts_with("Refreshed")), "{:?}", out.inputs_report);
    assert!(out.inputs_report.iter().any(|l| l.contains("Empty non-source location: output_folder")), "{:?}", out.inputs_report);
    assert!(out.relink_report.is_some());

    // Debug never touches the API or the CSV.
    assert_eq!(system.api_calls.load(Ordering::SeqCst), 0);
    assert!(!f.offline.exists());
    let events = f.events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].mode, Mode::Development);
    assert!(events[0].inputs_summary.as_deref().unwrap().contains("1 refreshed"));
    assert!(LockDir::new(&f.lock_dir).holder().is_none());
}

fn walk(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p));
            } else {
                out.push(p);
            }
        }
    }
    out
}

#[test]
fn debug_statuses_follow_the_script() {
    let f = Fixture::new();
    let ctx = f.ctx(f.settings(), FakeSystem::new());
    let out = debug_simple(&ctx, debug_opts("fake_incomplete")).outcome;
    assert_eq!((out.status, out.process_exit_code()), (RunStatus::Incomplete, 2));
    let out = debug_simple(&ctx, debug_opts("fake_raise")).outcome;
    assert_eq!((out.status, out.process_exit_code()), (RunStatus::Failed, 1));
    assert!(out.message.contains("boom"));
    let out = debug_simple(&ctx, debug_opts("fake_noresult")).outcome;
    assert_eq!(out.status, RunStatus::Incomplete);
    let mut opts = debug_opts("fake_sleep");
    opts.timeout = Some(Duration::from_secs(2));
    let out = debug_simple(&ctx, opts).outcome;
    assert_eq!(out.status, RunStatus::Failed);
    assert!(out.message.starts_with("Timeout error"), "{}", out.message);
    assert_eq!(f.events().len(), 4);
}

#[test]
fn debug_refused_when_lock_is_held() {
    let f = Fixture::new();
    let _held = LockDir::new(&f.lock_dir).try_acquire(LockKind::Production, "E2E").unwrap().unwrap();
    let ctx = f.ctx(f.settings(), FakeSystem::new());
    let run = debug_simple(&ctx, debug_opts("fake_ok"));
    assert!(run.outcome.aborted);
    assert!(run.outcome.message.contains("production run of E2E holds the machine lock"), "{}", run.outcome.message);
    assert_eq!(run.outcome.process_exit_code(), 1);
    assert!(!reached(&run, Step::OfficeApps));
    assert!(f.events().is_empty());
}

#[test]
fn debug_refused_when_an_automation_is_running() {
    let f = Fixture::new();
    let system = FakeSystem::new();
    system.running.lock().unwrap().push(ProcInfo {
        pid: 4242,
        name: "python.exe".into(),
        cmdline: vec!["python.exe".into(), "-m".into(), "automations.sap.E2E".into()],
        ..ProcInfo::default()
    });
    let ctx = f.ctx(f.settings(), system);
    let run = debug_simple(&ctx, debug_opts("fake_ok"));
    assert!(run.outcome.aborted);
    assert!(run.outcome.message.contains("an automation is running"), "{}", run.outcome.message);
    assert!(run.outcome.message.contains("4242"));
    assert!(LockDir::new(&f.lock_dir).holder().is_none());
}

#[test]
fn debug_refuses_production_root() {
    let f = Fixture::new();
    let mut settings = f.settings();
    settings.development_root = f.prod_root.to_string_lossy().into_owned();
    let ctx = f.ctx(settings, FakeSystem::new());
    let run = debug_simple(&ctx, debug_opts("fake_ok"));
    assert!(run.outcome.aborted);
    assert!(run.outcome.message.contains("must not contain 'production'"), "{}", run.outcome.message);
}

#[test]
fn debug_closes_zombies_and_cancel_on_visible_aborts_before_sync() {
    let f = Fixture::new();
    let system = FakeSystem::new();
    system.add_app(501, AppKind::Excel, "excel.exe", AppState::Zombie("no visible window".into()));
    system.add_app(502, AppKind::Excel, "excel.exe", AppState::Visible(vec!["Budget.xlsx".into()]));
    let ctx = f.ctx(f.settings(), Arc::clone(&system));
    let run = debug_simple(&ctx, debug_opts("fake_ok"));
    assert!(run.outcome.aborted);
    assert!(run.outcome.message.starts_with("Cancelled"), "{}", run.outcome.message);
    assert_eq!(system.closed(), vec![501]);
    assert_eq!(run.questions.len(), 1);
    assert!(run.questions[0].text.contains("Budget.xlsx"));
    assert_eq!(run.questions[0].options[run.questions[0].safe], "Cancel");
    assert!(!reached(&run, Step::Sync));
    assert!(!f.sandbox.join("automon_sync_state.json").exists());
    assert!(LockDir::new(&f.lock_dir).holder().is_none());
}

#[test]
fn debug_close_and_continue_closes_visible_apps() {
    let f = Fixture::new();
    let system = FakeSystem::new();
    system.add_app(601, AppKind::Excel, "excel.exe", AppState::Hung(vec!["Stuck.xlsx".into()]));
    let ctx = f.ctx(f.settings(), Arc::clone(&system));
    let run = debug_with(&ctx, debug_opts("fake_ok"), |q| q.proceed, |_, _| {});
    assert_eq!(run.outcome.status, RunStatus::Completed, "{}", run.outcome.message);
    assert_eq!(system.closed(), vec![601]);
}

#[test]
fn debug_stale_lock_question_and_removal() {
    let f = Fixture::new();
    let locks = f.sandbox.join("locks");
    fs::create_dir_all(&locks).unwrap();
    fs::write(locks.join("excel_automation.lock"), "old").unwrap();
    let ctx = f.ctx(f.settings(), FakeSystem::new());
    let run = debug_simple(&ctx, debug_opts("fake_ok"));
    assert!(run.outcome.aborted, "Cancel is the safe answer");
    assert!(locks.join("excel_automation.lock").exists());
    let run = debug_with(&ctx, debug_opts("fake_ok"), |q| q.proceed, |_, _| {});
    assert_eq!(run.outcome.status, RunStatus::Completed);
    assert!(!locks.join("excel_automation.lock").exists());
}

#[test]
fn debug_excel_guard_flags_documents_outside_the_sandbox() {
    let f = Fixture::new();
    let system = FakeSystem::new();
    let outside = std::path::PathBuf::from(r"C:\Elsewhere\Budget.xlsx");
    *system.docs.lock().unwrap() = vec![outside.clone(), f.sandbox.join("home").join("Inside.xlsx"), f.dev_root.join("x.xlsx")];
    let ctx = f.ctx(f.settings(), Arc::clone(&system));
    let out = debug_simple(&ctx, debug_opts("fake_guard")).outcome;
    assert_eq!(out.status, RunStatus::Completed);
    assert_eq!(out.excel_report.len(), 1, "{:?}", out.excel_report);
    assert!(out.excel_report[0].contains(r"C:\Elsewhere\Budget.xlsx"));
    assert!(out.event.unwrap().excel_summary.unwrap().contains("1 document"));

    let mut settings = f.settings();
    settings.strict_excel_guard = true;
    let ctx = f.ctx(settings, system);
    let out = debug_simple(&ctx, debug_opts("fake_guard")).outcome;
    assert_eq!(out.status, RunStatus::Failed);
    assert!(out.message.starts_with("Stopped by the Excel guard"), "{}", out.message);
}

#[test]
fn debug_stop_and_yield_stop_the_script() {
    let f = Fixture::new();
    let ctx = f.ctx(f.settings(), FakeSystem::new());
    let t0 = Instant::now();
    let run = debug_with(&ctx, debug_opts("fake_sleep"), |q| q.safe, |line, cancel| {
        if line.contains("sleeping") {
            cancel.store(true, Ordering::SeqCst);
        }
    });
    assert_eq!(run.outcome.status, RunStatus::Failed);
    assert_eq!(run.outcome.message, "Stopped by the user");
    assert!(t0.elapsed() < Duration::from_secs(30));

    let lock_dir = LockDir::new(&f.lock_dir);
    let run = debug_with(&ctx, debug_opts("fake_sleep"), |q| q.safe, |line, _| {
        if line.contains("sleeping") {
            lock_dir.request_yield().unwrap();
        }
    });
    assert_eq!(run.outcome.message, "Stopped: a production run needs the machine");
    assert_eq!(f.events().len(), 2);
}

#[test]
fn debug_pad_robot_question() {
    let f = Fixture::new();
    let system = FakeSystem::new();
    system.pad.store(true, Ordering::SeqCst);
    let ctx = f.ctx(f.settings(), system);
    let run = debug_simple(&ctx, debug_opts("fake_ok"));
    assert!(run.outcome.aborted);
    assert!(run.questions[0].text.contains("PAD.Robot.exe"));
}

#[test]
fn check_and_sync_stages() {
    let f = Fixture::new();
    let system = FakeSystem::new();
    system.add_app(701, AppKind::Excel, "excel.exe", AppState::Zombie("no visible window".into()));
    let ctx = f.ctx(f.settings(), Arc::clone(&system));
    let opts = DebugOptions { automation_id: Some("fake_ok".into()), stage: DebugStage::Check, ..DebugOptions::default() };
    let run = debug_simple(&ctx, opts);
    assert!(!run.outcome.aborted);
    assert_eq!(run.outcome.status, RunStatus::Completed);
    assert!(run.outcome.findings.iter().any(|l| l.starts_with("Would close: Excel")), "{:?}", run.outcome.findings);
    assert!(system.closed().is_empty(), "check never closes anything");
    assert!(!f.sandbox.join("automon_sync_state.json").exists());

    let opts = DebugOptions { stage: DebugStage::Sync, ..DebugOptions::default() };
    let run = debug_simple(&ctx, opts);
    assert_eq!(run.outcome.status, RunStatus::Completed, "{}", run.outcome.message);
    assert!(f.sandbox.join("automon_sync_state.json").exists());
    assert!(f.events().is_empty());
}
