//! CLI smoke tests on the built binary with `--settings` pointing to a temp
//! automon.toml. Office process names are set to names that never exist,
//! and the lock folder is redirected, so nothing machine-wide is touched.

mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::Mutex;

use common::Fixture;

/// Serializes the tests that start Python: a debug run refuses to start while
/// another automation process (`-m automations.`) is running.
static PYTHON: Mutex<()> = Mutex::new(());

const NO_SUCH_PROCESS: &str = "automon-test-no-such-process.exe";

fn write_settings(f: &Fixture, path: &Path) {
    let toml = format!(
        "production_root = '{}'\nproduction_python = '{}'\ndevelopment_root = '{}'\ndevelopment_python = '{}'\n\
         sandbox_root = '{}'\ndata_dir = '{}'\napi_url = 'http://127.0.0.1:9'\nproduction_wait_minutes = 0\n\
         excel_process_names = ['{NO_SUCH_PROCESS}']\nsap_process_names = ['{NO_SUCH_PROCESS}']\n\n\
         [automations.fake_ok]\napi_name = 'FAKE OK OVERRIDE'\n",
        f.prod_root.display(),
        common::python().display(),
        f.dev_root.display(),
        common::python().display(),
        f.sandbox.display(),
        f.data_dir.display(),
    );
    fs::write(path, toml).unwrap();
}

fn automon(f: &Fixture, args: &[&str], api_url: &str) -> Output {
    let settings = f.tmp.path().join("automon.toml");
    write_settings(f, &settings);
    Command::new(env!("CARGO_BIN_EXE_automon"))
        .arg("--settings")
        .arg(&settings)
        .args(args)
        .env("AUTOMON_LOCK_DIR", &f.lock_dir)
        .env("AUTOMATION_MONITOR_API_URL", api_url)
        .output()
        .expect("run automon.exe")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

#[test]
fn cli_list_dev() {
    let f = Fixture::new();
    let o = automon(&f, &["list", "--dev"], "http://127.0.0.1:9");
    let text = stdout(&o);
    assert_eq!(o.status.code(), Some(0), "{text}");
    assert!(text.contains("automations-dev"), "{text}");
    assert!(text.contains("fake_ok") && text.contains("FAKE OK OVERRIDE"), "{text}");
    assert!(text.contains("fake_raise") && text.contains("23.5 h"), "{text}");
}

#[test]
fn cli_settings_prints_path_and_values() {
    let f = Fixture::new();
    let o = automon(&f, &["settings"], "http://127.0.0.1:9");
    let text = stdout(&o);
    assert_eq!(o.status.code(), Some(0), "{text}");
    assert!(text.contains("automon.toml"), "{text}");
    assert!(text.contains(&format!("production_root      = {}", f.prod_root.display())), "{text}");
    assert!(text.contains("production: OK") && text.contains("development: OK"), "{text}");
    assert!(text.contains(&f.lock_dir.display().to_string()), "{text}");
}

#[test]
fn cli_run_with_unreachable_api_fails_cleanly() {
    let _guard = PYTHON.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new();
    let url = common::unused_port_url();
    let o = automon(&f, &["run", "fake_raise"], &url);
    let text = stdout(&o);
    assert_eq!(o.status.code(), Some(1), "{text}");
    assert!(text.contains("Result: Failed"), "{text}");
    assert!(text.contains("boom"), "{text}");
    let events = f.events();
    assert_eq!(events.len(), 1);
    assert!(events[0].message.contains("RuntimeError: boom"));
    // No API key or no API: either way the offline CSV records the run.
    let csv = fs::read_to_string(f.offline.join("automon_run_events.csv")).unwrap();
    assert!(csv.contains("FAKE RAISE,production,failed,1"), "{csv}");
}

#[test]
fn cli_run_launch_failed_exit_code() {
    let f = Fixture::new();
    let o = automon(&f, &["run", "no_such_automation"], &common::unused_port_url());
    assert_eq!(o.status.code(), Some(1), "{}", stdout(&o));
    assert!(stdout(&o).contains("Launch failed"));
}

#[test]
fn cli_debug_run_cancels_on_question_without_yes() {
    let _guard = PYTHON.lock().unwrap_or_else(|e| e.into_inner());
    let f = Fixture::new();
    let locks = f.sandbox.join("locks");
    fs::create_dir_all(&locks).unwrap();
    fs::write(locks.join("excel_automation.lock"), "old").unwrap();
    let o = automon(&f, &["run", "fake_ok", "--dev"], "http://127.0.0.1:9");
    let text = stdout(&o);
    assert_eq!(o.status.code(), Some(1), "{text}");
    assert!(text.contains("[question]") && text.contains("[answer] Cancel"), "{text}");
    let o = automon(&f, &["run", "fake_ok", "--dev", "--yes"], "http://127.0.0.1:9");
    let text = stdout(&o);
    assert_eq!(o.status.code(), Some(0), "{text}");
    assert!(text.contains("Result: Completed"), "{text}");
}

#[test]
fn cli_bad_arguments() {
    let o = Command::new(env!("CARGO_BIN_EXE_automon")).args(["run"]).output().unwrap();
    assert_eq!(o.status.code(), Some(1));
    let o = Command::new(env!("CARGO_BIN_EXE_automon")).args(["--help"]).output().unwrap();
    assert_eq!(o.status.code(), Some(0));
    assert!(stdout(&o).contains("Debug sandbox sync"));
}
