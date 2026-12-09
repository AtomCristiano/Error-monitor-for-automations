# automon: automation launcher, monitor and debug runner

`automon.exe` replaces `miscellaneous/automations/core/error_monitor.py`. One
Windows executable with two entry points:

- `automon run <ID>`: headless production launch, called by Power Automate
  instead of `python.exe`. Exit code: 0 completed, 2 incomplete, 1 failed,
  3 cancelled.
- `automon` (no arguments): the window (Monitor, Debug, History, Settings).

Production and debug runs happen on the **same PC**. Debug runs use the
development checkout and a sandbox that automon builds and refreshes itself.
Debug results never reach the API/site.

Workspace: `automon/` (Cargo workspace), crates:

| Crate | Role |
| --- | --- |
| `crates/automon-core` | Settings, mode rules, automation discovery, path templates, sandbox sync, workbook relinking, result classification, event log, CSV fallback, API client. No Win32 FFI (std Windows extensions allowed). |
| `crates/automon-win` | Win32: machine lock, process inspection/closing, Job Object runner with output capture, Running Object Table, Credential Manager. |
| `crates/automon` | Binary: CLI, run engine (production + debug flows), egui window. |

Rules for all crates: Rust 2021, stable 1.100, Windows x86_64 MSVC, static CRT
(already in `.cargo/config.toml`). Pin dependency versions with `=`-free caret
versions that existed before 2026-06 (e.g. `serde = "1"`, `ureq = "2"`,
`windows = "0.58"`, `eframe = "0.29"`, `zip = "2"`). Public items get a doc
comment. Errors: `anyhow` at the binary, `thiserror` or `anyhow` in libraries.
Unit tests must never start Excel, SAP, Python automations, or touch J:,
OneDrive or production folders; use `tempfile` directories and harmless
processes (`cmd /c ...`, `ping -n`). Never kill processes in tests except ones
the test spawned.

## Shared facts about the Python side

- Repository layout of a root (production or development checkout):
  `automations/{core,config,other,sap}`, venv usually `<root>\venv` or
  `<root>\.venv`. Scripts are run as modules from the root:
  `python -m automations.sap.E2E` (cwd = root).
- **Mode rule** (`automations/core/runtime_mode.py`): the root folder *name*
  containing `production` (case-insensitive) means production, anything else
  means development. automon must refuse a run whose root gives the wrong mode.
- Runnable automations: `automations/other/*.py` and `automations/sap/*.py`
  except `__init__.py` and files without `if __name__ == "__main__"` (e.g.
  `sap_window.py`, `sap_credentials.py`). Category = folder (`other` / `sap`).
  The API name is the `AUTOMATION_NAME = "..."` string at module level (e.g.
  `"P7 TO TEMPLATES"`, `"E2E"`); fallback the file stem. Settings may override.
- Default timeouts: `sap` 8 h, `other` 23.5 h (from the old monitor).
- Scripts write crash text to `error.txt` next to the script file.
- Config files (read from the **development** root for sandbox work, from the
  production root for production runs):
  - `automations/config/automation_paths.json`: `{ "development": {"paths": {...}}, "production": {"paths": {...}} }`.
    Templates use `{home}` (= `%USERPROFILE%`), `{username}` (= `%USERNAME%`),
    `{repo}` (= root), `{sandbox_root}` (development only), other path names
    (recursive), and runtime values (`{season}`, `{season_folder}`, `{unit}`,
    `{month}`, `{day}`, `{output_type}`, `{week_number}`, `{today_folder}`).
    Values may be `null`.
  - `automations/config/sandbox.json`: `root` (`{local_appdata}/automation_sandbox`),
    `recent_file_limit` (5), `full_copy_sources`, `refresh_on_change_sources`,
    `passthrough`, `sources` (path names to copy from production).
  - Seasons: the development profile's `automation_seasons` path
    (`{repo}/automations/config/automation_seasons.json`), an object
    `{ "HOC": "SS27", "E2E": "AW27", ... }`. Every distinct value is a season.
- **Sandbox mapping** (must match `automations/core/sandbox.py::to_sandbox_path`
  exactly, because Python maps paths while automon copies files):
  normalize the path; paths inside the repo root or already inside the sandbox
  root are not mirrored; a path under `%USERPROFILE%` becomes
  `<sandbox>\home\<relative>`; otherwise drive `J:` becomes
  `<sandbox>\drives\J\<rest>`; a UNC share `\\server\share\rest` becomes
  `<sandbox>\network\server_share\rest` (drive string stripped of slashes,
  slashes replaced by `_`). Comparisons are case-insensitive on Windows.
- Environment variables automon sets for the Python child:
  - always: `PYTHONUNBUFFERED=1`, `PYTHONIOENCODING=utf-8`,
    `AUTOMATION_LOCAL_RESULT_FILE=<run dir>\result.json`
  - production: `AUTOMATION_MONITOR_RUN_ID=<run_id>` when automon started the API run
  - debug: `AUTOMATION_SANDBOX_ROOT=<sandbox>`, `AUTOMATION_SANDBOX_MANAGED=1`
    (Python maps paths but never copies), `AUTOMATION_SANDBOX_REPORT=<run dir>\resolved_paths.jsonl`
  - always (run control, `automations/core/run_control.py`, inert until the
    script calls `run_control.activate()` (progress and cancel: HOC and P7 TO
    TEMPLATES) or `run_control.track_progress()` (progress only: every other
    automation)):
    `AUTOMATION_PROGRESS_FILE=<run dir>\progress.json`,
    `AUTOMATION_COMMIT_GATE=<run dir>\commit.gate`,
    `AUTOMATION_ARTIFACTS_FILE=<run dir>\artifacts.jsonl`.
- Run control (`runctl` module):
  - `progress.json` `{"total": n|null, "done", "unit", "label", "run_id",
    "cancellable", "time"}`, rewritten atomically; `run_id` is the API run the
    script uses; `cancellable` is false after `track_progress()` (no commit
    gate or artifact log; a missing value means true). Units per script:
    articles (HOC/P7 TO TEMPLATES, SIGNED_DOCS), exports (E2E, ZMMPO3, SALES
    REPORT, MATERIAL CONSUMPTIONS, SAP EXTRACTION, stock revaluation),
    transactions (RawMaterials; the total grows as ZMMPPL and ongoing runs are
    found), BOMs, materials (Raw_materials_cost), steps (2ND QUALITY: extracts
    and uploads), workbooks (HOC DATABASE), PDFs (approval prices).
  - `commit.gate`: created exclusively (`create_new` / Python `open(.., "x")`);
    the first writer wins. Python writes `commit\n<reason>` in
    `run_control.commit_point()` right before its first database or KPI write
    (HOC: `HOC_logdata`, KPI Appendix, KPI dates; P7: `SAP_logdata`, KPI
    P7DATA); automon writes `cancel`. Anything but `cancel` counts as
    committed. A script that loses to `cancel` blocks (then raises
    `RunCancelled`, a `BaseException`) and never writes.
  - `artifacts.jsonl`, written by Python *before* each change:
    `{"op":"file","path","backup"}` (backup = copy of an overwritten file in
    `<run dir>\backup\`, null for a new file), `{"op":"dir","path"}` (folders
    that did not exist), `{"op":"lock","path","owner"}` (lock file owned while
    it starts with `<owner> - `). Each path is recorded once per run.
  - Cancel: the Monitor tab's Cancel button (or `automon cancel <ID>`) wins
    the gate; the run's `automon` process sees it within 250 ms, kills the
    job, closes the category's Excel/SAP, undoes `artifacts.jsonl` in reverse
    (delete new files, restore backups, remove created folders only when
    empty, release owned locks; 5 attempts 1 s apart), then (production) calls
    `POST /api/runs/cancel` for the marker's or `progress.json`'s run id; when
    that fails it sends `fail` so the site never keeps the run as Running.
    Status `Cancelled`, exit code 3, event appended; debug runs undo the
    sandbox files only.
- `result.json` written by Python whenever the script calls
  complete/incomplete/fail: `{"status": "completed"|"incomplete"|"failed",
  "message": "...", "time": "<iso>", "run_id": "..."|null}`. Last write wins.
- `resolved_paths.jsonl` lines: `{"name", "production", "sandbox", "exists",
  "is_source", "time"}`.
- HOC/P7 development Excel lock: `<sandbox>\locks\excel_automation.lock`.
  Production lock: `C:\TEMP\excel_automation.lock`.

## API (production only)

Base URL default `https://api-automation-dshta5hpembgckhq.westeurope-01.azurewebsites.net`
(env `AUTOMATION_MONITOR_API_URL` overrides, then settings). Headers:
`x-api-key`, `X-Automation-Environment: production`, `Content-Type: application/json`.
Key: Windows Credential Manager, written by Python `keyring` with service
`ECCO_AUTOMATION_MONITOR`, username `INGEST_API_KEY`. Generic credential target
is `ECCO_AUTOMATION_MONITOR` (check `UserName == INGEST_API_KEY`) or
`INGEST_API_KEY@ECCO_AUTOMATION_MONITOR`; the blob is UTF-16LE (fallback UTF-8).

- `POST /api/runs/start` `{automation_name, machine_name, message, run_id (uuid v4), event_time_lisbon}` → `{run_id}`. 404 = not registered: continue without a run id (the script registers and starts its own run).
- `POST /api/runs/fail` `{run_id, error_message (≤4000 chars), event_time_lisbon}`
- `POST /api/runs/incomplete` `{run_id, message (≤4000), event_time_lisbon}`
- `POST /api/runs/cancel` `{run_id, event_time_lisbon}`: deletes the run, its
  `AutomationRunLogs` and any `SAP_logdata`/`HOC_logdata`/`SIGNEDPRICES_logdata`
  rows with its `RunID`, subtracts a final status it reported from the stats,
  points `AutomationStats.LatestRunId` at the previous run and notifies the
  site (`run_cancelled`). 404 (unknown run) counts as done.
- `event_time_lisbon`: ISO-8601 with offset in `Europe/Lisbon`.
- Retries: 3 attempts, 5 s apart, on connect errors/timeouts/408/429/5xx; 15 s timeout.
  On final failure the caller writes the CSV fallback.

## automon-core API

```rust
pub mod settings;   // Settings, load/save TOML, expand placeholders
pub mod mode;       // Mode {Production, Development}, mode_of_root(&Path), validate_root(...)
pub mod automations;// Automation, Category, discover(root, &Settings)
pub mod pathconfig; // PathConfig::load(root), template expansion, to_sandbox_path
pub mod sandbox;    // source planning, file checks, sync, stale lock check
pub mod relink;     // workbook external-link rewriting + reports
pub mod result;     // LocalResult, RunStatus, classify
pub mod events;     // RunEvent, EventLog (JSONL), offline CSV
pub mod api;        // ApiClient
```

### settings
`Settings` (serde, TOML, file `automon.toml` next to the exe; `Settings::default_path()`):
`production_root`, `production_python` (default `{production}\.venv\Scripts\python.exe`),
`development_root`, `development_python` (default `{development}\venv\Scripts\python.exe`),
`sandbox_root` (default `%LOCALAPPDATA%\automon\sandbox`), `api_url`,
`sap_scripts_close_excel: bool` (true), `strict_excel_guard: bool` (false),
`production_wait_minutes: u64` (30), `excel_process_names` (["excel.exe"]),
`sap_process_names` (saplogon.exe, sapgui.exe, sapguiserver.exe, sapguicontrolplugin.exe,
saplgpad.exe, sapnativemessaginghost.exe, sapshcut.exe, nwbc.exe, sapbusinessclient.exe),
`automations: BTreeMap<String, AutomationOverride { api_name: Option<String>, timeout_hours: Option<f64> }>`,
`data_dir` (default `%LOCALAPPDATA%\automon`: events, run folders).
`Settings::resolved(&self) -> ResolvedSettings` expands `{production}`, `{development}`
and `%VAR%` into absolute `PathBuf`s. `Settings::load_or_default(path)`, `save(path)`.

### mode
`mode_of_root(root) -> Mode`; `validate_root(root, python, expected: Mode) -> Vec<String>`
(problems: missing folder, missing `automations\config\automation_paths.json`,
missing python, wrong mode by folder name).

### automations
`Automation { id: String /* file stem, e.g. "E2E" */, module: String /* automations.sap.E2E */,
script: PathBuf, category: Category, api_name: String, timeout: Duration }`;
`discover(root, &Settings) -> Result<Vec<Automation>>` sorted by category then id;
`find(root, settings, id)` case-insensitive.

### pathconfig
`PathConfig::load(root) -> Result<PathConfig>` (both profiles, sandbox.json, seasons).
`expand(&self, profile, name, known: &HashMap<String,String>) -> Result<Vec<PathBuf>>`:
resolve the template; each placeholder that is still unknown after named-path and
known-value substitution becomes a wildcard for its path segment (a segment
`Planning Cycle Tasks - {x}.xlsx` becomes the pattern `Planning Cycle Tasks - *.xlsx`);
expand wildcards by listing directories (case-insensitive glob, max 200 results,
missing parents give no results). `{season}` expands to every distinct season value
(one path per value). `to_sandbox_path(path, sandbox_root, repo) -> Option<PathBuf>`.

### sandbox
- `plan_sources(cfg, sandbox_root, repo) -> Vec<SourcePlan { name, production: PathBuf,
  sandbox: PathBuf, is_dir: bool, full_copy: bool }>` for every name in `sources`
  (production profile templates), after expansion.
- `check_sources(plans, sandbox_root, nothing_running: bool) -> Vec<FileIssue { path, kind }>`,
  `kind`: `OpenInExcel { owner_file }` (a `~$<name>` file exists next to it),
  `Locked` (cannot be opened for reading), `CloudOnly` (attributes
  `RECALL_ON_DATA_ACCESS 0x400000`, `RECALL_ON_OPEN 0x40000` or `OFFLINE 0x1000`),
  `Unreachable` (source root/drive missing), `StaleLock` (`<sandbox>\locks\*.lock`
  exists while `nothing_running`). For folders check the files that would be copied.
- `sync(plans, sandbox_root, progress: &dyn Fn(SyncProgress)) -> SyncReport`.
  File: copy when the production file's (size, mtime) differs from what the
  state file recorded for that sandbox path, or the sandbox file is missing.
  Folder: the newest `recent_file_limit` files (recursive, skip `~$*`), or all
  files when `full_copy`. Copy to `<dest>.copying` then rename; set the copy's
  mtime to the source mtime. State file `<sandbox>\automon_sync_state.json`
  maps sandbox path → {source, size, mtime}. Create `<sandbox>\sandbox_manifest.json`
  (`{"created": iso, "copies": []}`) if missing so `python -m automations.core.sandbox reset` works.
  Production is only ever read. A source that is unreachable keeps the old copy
  (status `Stale`). Report per source: `UpToDate`, `Refreshed(n files)`,
  `Stale(reason)`, `Missing` (no source and no copy).

### relink
`relink(sandbox_root, repo, copy_missing: bool) -> RelinkReport`. For each
`.xlsx/.xlsm/.xltx/.xltm` in the sandbox whose (size, mtime) changed since the
last relink (state `<sandbox>\automon_relink_state.json`):
read `xl/externalLinks/_rels/*.rels` relationships with `TargetMode="External"`;
decode the target (`file:///`, percent-encoding, relative to the workbook's
*production* folder); if it maps into the sandbox, copy the linked production
file there (when `copy_missing` and changed), follow its links too (depth ≤ 3),
and rewrite the target to the absolute sandbox path (`file:///C:/...` form,
percent-encode spaces). Rewrite the zip into a temp file then replace; keep all
other entries byte-identical. Record but do not change: `xl/connections.xml`
paths, Power Query (`customXml/*` containing `DataMashup`), VBA (`xl/vbaProject.bin`).
Report per workbook: links rewritten, links left (with reason), notes.

### result
`LocalResult::read(path) -> Option<LocalResult>`;
`RunStatus { Completed, Incomplete, Failed, Cancelled }` (+ `Display`, colors
decided in GUI; `Cancelled` only comes from the Cancel flow, never from `classify`);
`classify(local, exit_code: Option<i32>, timed_out, timeout, stderr_tail, error_txt)
-> (RunStatus, String)`: timeout → Failed "Timeout error after X h"; local result →
its status/message; no result + non-zero exit → Failed "Exit code N: <error.txt
or last 40 stderr lines>"; no result + exit 0 → Incomplete "Script ended without
reporting a result".

### events
`RunEvent { id, automation_id, api_name, mode, status, message, exit_code,
started, finished, duration_s, log_path, run_dir, api_run_id, source /* "automon" |
"error.txt" */, inputs_summary, excel_summary }` (serde). `EventLog::open(data_dir)`
appends JSON lines to `<data_dir>\events.jsonl` (append + flush, tolerant of
concurrent writers by opening per write), `read_all()`, `read_since(offset) ->
(Vec<RunEvent>, new_offset)` for tailing. A "running" marker:
`<data_dir>\running\<id>.json` written at start, removed at end, so the window
shows runs in progress (ignore markers whose pid is gone; pid stored inside).
`append_offline_csv(dir, &RunEvent)`: `<dir>\automon_run_events.csv`, header
`time,automation,mode,status,exit_code,message,api_run_id,log`, RFC-4180 quoting,
UTF-8 with BOM on creation (Excel-friendly).

### api
`ApiClient::new(url, key)`, `start(api_name, machine) -> Result<Option<String>>`,
`finish(run_id, RunStatus, message) -> Result<()>` (Completed is never sent by
automon; Failed → `/fail`, Incomplete → `/incomplete`). Use `ureq` 2 + `chrono-tz`.

## automon-win API

```rust
pub mod lock;       // MachineLock
pub mod procs;      // process listing, office app state, closing
pub mod runner;     // Job Object child with captured output
pub mod rot;        // open documents from the Running Object Table
pub mod credential; // read_api_key
```

- `lock`: lock file `C:\ProgramData\automon\run.lock` (fallback `%LOCALAPPDATA%\automon\run.lock`)
  opened with share mode 0 and held for the run; holder info JSON in
  `run.lock.json` (`{kind: "production"|"debug", automation, pid, started}`).
  `MachineLock::try_acquire(kind, automation) -> io::Result<Option<MachineLock>>`,
  `acquire_waiting(kind, automation, timeout, on_wait)`, `holder() -> Option<LockInfo>`
  (only when the lock is actually held), release on drop.
  Yield request: `request_yield()` creates `yield.request`; `yield_requested()`;
  `clear_yield()`. Production calls `request_yield()` when a debug run holds the
  lock; the debug run stops itself when it sees the request.
- `procs`: `list() -> Vec<ProcInfo { pid, parent, name, exe, cmdline }>` (sysinfo);
  `running_automations(roots: &[PathBuf]) -> Vec<ProcInfo>` (python*.exe whose
  command line has `-m automations.` or a `.py` under a root; exclude own pid);
  `pad_robot_running() -> bool` (`PAD.Robot.exe`);
  `office_apps(names: &[String], kind) -> Vec<OfficeApp { pid, name, kind: Excel|Sap,
  state: Zombie(String) | Visible(Vec<String> /*window titles*/) | Hung(Vec<String>) }>`
  using `EnumWindows` (visible top-level windows owned by the pid,
  `IsHungAppWindow`); no visible window = Zombie("no visible window").
  `close(pid, graceful: Duration) -> CloseOutcome` posts `WM_CLOSE` to its
  windows, waits, then `TerminateProcess`.
- `runner`: `CommandSpec { program, args, cwd, env: Vec<(String,String)> }`;
  `RunningJob::spawn(spec, log_path, tx: Sender<OutputLine { stderr: bool, text }>)`:
  Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, `CREATE_NO_WINDOW`, piped
  stdout/stderr read on threads (lossy UTF-8), every line appended to the log file
  with `[out]`/`[err]` prefix and sent to `tx`; keeps the last 200 stderr lines.
  `wait_timeout(Duration) -> Option<i32>`, `kill()` (terminates the whole job),
  `pid()`, `stderr_tail()`.
- `rot`: `open_documents() -> Vec<PathBuf>` via `GetRunningObjectTable`,
  `EnumRunning`, `GetDisplayName` (file monikers only; COM initialized per call).
- `credential`: `read_api_key() -> Option<String>` (rules above).

## automon binary

- `main.rs`: `#![windows_subsystem = "windows"]`; with arguments, attach to the
  parent console (`AttachConsole(ATTACH_PARENT_PROCESS)`) and run the CLI;
  without arguments open the window.
- CLI (`clap`): `run <ID> [--dev]`, `cancel <ID>` (win the commit gate of
  every running run of the automation that reports progress; exit 0 when
  cancelled, 1 when not running, unsupported or already committed),
  `list [--dev]`, `check <ID>` (debug preflight only, prints findings), `sync`
  (debug sandbox sync + relink), `settings` (print path of automon.toml and
  the resolved values).
- Running markers also carry `run_dir`, so the window and `cancel` find
  `progress.json` and `commit.gate`.
- `engine.rs`: shared by CLI and GUI, reports progress through a channel.
  - **Production run**: validate settings/root/python (any problem → Failed
    "Launch failed: ...", event + API start/fail when possible, exit 1) →
    acquire lock (`acquire_waiting` up to `production_wait_minutes`, calling
    `request_yield()` if a debug run holds it) → close zombie apps for the
    category (Excel for `other`; SAP and, if `sap_scripts_close_excel`, Excel
    for `sap`); visible ones are logged, not closed → API start → spawn
    `python -m <module>` → wait with timeout → on timeout kill job, close
    category apps → classify (include `error.txt` content written after start) →
    if the script did not write `result.json` and a run id exists, send
    fail/incomplete; on API failure write the offline CSV to the production
    profile's `api_offline_fallback_root` (fallback `<data_dir>\offline`) → if
    the run failed, close category apps → event → release lock → exit code.
  - **Debug run** (steps, each reported to the UI; stop at the first blocker):
    1. Running check: lock holder, `running_automations`, PAD robot (warning,
       user may continue). Anything running → refuse.
    2. Office apps for the category: zombies closed automatically; visible or
       hung apps are returned as a question (Close and continue / Cancel).
    3. File checks (`check_sources`); `StaleLock` offers removal;
       `OpenInExcel`/`Locked` are blockers with "Retry" / "Continue anyway";
       `CloudOnly`/`Unreachable` are warnings.
    4. Sync sandbox, 5. Relink.
    6. Spawn in the development root with the debug env vars, live output.
       Excel guard every 2 s: `rot::open_documents()` entries outside the
       sandbox and outside the development root are flagged; with
       `strict_excel_guard` the run is stopped. Stop also on `yield_requested()`.
    7. Result: classify + inputs report (from `resolved_paths.jsonl` and the
       sync report: up to date / refreshed / stale / empty non-source
       locations) + Excel guard report. Close category apps only if the user
       ticked "Close Excel/SAP after the run". Event with mode `development`;
       never the API, never the CSV fallback.
- `gui/`: eframe/egui window "Automation Monitor".
  - **Monitor**: runs in progress (running markers) with elapsed/timeout, a
    progress bar in every running row: `done / total <unit> (pct%)` (hover:
    label), animated with the label (or `counting <unit>…`) until the total
    is known and `starting…` before `progress.json` exists; and Cancel, only
    for `cancellable` progress: enabled while the gate is open, disabled
    (with the reason) once committed, "Cancelling…" after a cancel; a
    confirmation window precedes `request_cancel`. Results table Time /
    Automation / Mode / Status (✔ green Completed, ⚠ amber Incomplete, ✖ red
    Failed, 🚫 grey Cancelled) / Message, newest first; Clear hides rows from
    the view only; clicking a row shows details (full message, log path with
    an "Open log" button). Also polls `error.txt` in the production root's
    `automations\other` and `automations\sap` every 3 s and adds a Failed row
    (`source = "error.txt"`) for new content, without killing anything.
  - **Debug runs**: automation combo (from the development root), timeout
    (off / hours), "Fresh sandbox" (delete sync state before sync),
    "Close Excel/SAP after the run", Run / Stop, step checklist, modal
    questions from the engine, live output (auto-scroll, last 5000 lines),
    result panel with status, message, exit code, duration, log path, inputs
    report, relink report, Excel guard report.
  - **History**: all events (both modes), filter by mode/status/text.
  - **Settings**: edit every Settings field with Browse buttons (`rfd`), live
    validation using `validate_root` (✔/✖ per path), Save.
  - Icon: `crates/automon/assets/automon.ico` (a monitor with the ECCO logo),
    the window icon and, through a `.res` file `build.rs` writes and passes to
    the MSVC linker, the exe icon. `ecco.png` from
    `miscellaneous/automations/core/assets` is embedded with `include_bytes!`
    if present.
