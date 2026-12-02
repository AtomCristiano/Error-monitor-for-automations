# automon-win API notes

Implements the "automon-win API" section of `automon/SPEC.md`. Additions and
deviations from the spec are listed here; everything else matches it.
No dependency on `automon-core`. All errors are `std::io::Error`.

## lock
- `LockKind { Production, Debug, Unknown }` (serde lowercase). `Unknown` is
  reported when the lock is held but `run.lock.json` is missing/unreadable.
- `LockInfo { kind, automation: String, pid: u32, started: Option<DateTime<Local>> }`.
- `LockDir` holds a directory and carries every operation:
  `LockDir::new(dir)`, `LockDir::default_location()`, `try_acquire`,
  `acquire_waiting`, `holder`, `request_yield`, `yield_requested`, `clear_yield`.
  `MachineLock::with_dir(dir) -> LockDir` is an alias of `LockDir::new` (tests).
- Spec functions exist as associated functions on the machine-wide default
  directory (`MachineLock::try_acquire(kind, &str)`, `MachineLock::acquire_waiting(kind, &str, Duration, FnMut(Option<&LockInfo>))`,
  `MachineLock::holder()`, `MachineLock::request_yield()`, `MachineLock::yield_requested()`,
  `MachineLock::clear_yield()`) and as free functions `lock::holder()`,
  `lock::request_yield()`, `lock::yield_requested()`, `lock::clear_yield()`.
- `acquire_waiting` polls every 1 s; `on_wait` is called before each wait with
  the current holder (call `request_yield()` there when it is a debug run).
  Returns `Ok(None)` on timeout.
- Acquiring clears any old `yield.request` (a request targets the current holder).
- Instance: `info()`, `dir() -> &LockDir`, `is_yield_requested()`. Drop removes
  `run.lock.json` while still holding the handle, then closes it.
- Default dir: `%ProgramData%\automon` if it can be created, else
  `%LOCALAPPDATA%\automon` (`lock::default_dir()`).

## procs
- `ProcInfo` has two extra fields: `cwd: Option<PathBuf>` (resolves relative
  `.py` paths) and `start_time: u64` (guards against reused parent pids);
  `cmdline: Vec<String>`, `parent: Option<u32>`, `exe: Option<PathBuf>`.
  Derives `Default`. `command_line()` joins the arguments.
- Pure matcher: `match_automations(&[ProcInfo], roots, exclude_pid)` and
  `is_automation_process(&ProcInfo, roots)`.
- Enum names: `AppKind { Excel, Sap }`, `AppState { Zombie(String), Visible(Vec<String>), Hung(Vec<String>) }`.
  A window counts as visible when `IsWindowVisible` and it has a title or a
  known class (`XLMAIN`, `SAP_FRONTEND_SESSION`, `SAP_FRONTEND`); untitled
  windows are listed as `[ClassName]`.
- `CloseOutcome { NotRunning, Closed, Terminated, Failed(String) }`. `close`
  posts `WM_CLOSE` to visible windows only; with no visible window it
  terminates at once. Refuses pid 0 and the own pid.
- Extra: `terminate(pid)`, `descendants(&[ProcInfo], root)` (pure),
  `kill_tree(root) -> usize`.

## runner
- `CommandSpec.cwd` is a `PathBuf` (empty = inherit). Derives `Default`.
- `RunningJob::spawn(&CommandSpec, &Path, Sender<OutputLine>) -> io::Result<RunningJob>`.
  The log is opened in append mode (parent folders created), so the caller
  may write a header before spawning.
- All methods take `&self` (the type is `Send + Sync`; share it via `Arc` to
  kill from another thread): `wait_timeout(Duration) -> Option<i32>`,
  `kill() -> io::Result<()>`, `pid()`, `stderr_tail() -> Vec<String>`.
  Extra: `exit_code()`, `is_running()`, `elapsed()`, `log_path()`,
  `output_finished()`, `job_assigned()`, `job_error()`.
- Race: the child is assigned to the job right after `CreateProcess`; a
  grandchild started in that microsecond window would escape the job.
- If `AssignProcessToJobObject` fails (automon in a job that forbids
  nesting), `job_assigned()` is `false` and `kill()` kills the process tree
  found through parent links instead.
- After the child exits, `wait_timeout`/`kill` wait up to 3 s for the output
  readers (grandchildren holding the pipes can delay EOF). Dropping the job
  closes it, which kills anything left in it.

## rot / credential
- `rot::open_documents() -> Vec<PathBuf>` deduplicated case-insensitively.
- `credential::read_api_key() -> Option<String>`; extra
  `read_keyring_password(service, username)`, `decode_blob(&[u8]) -> Option<String>`
  (pure; UTF-16LE vs UTF-8 chosen by fewer control characters, tie →
  UTF-16LE only when the blob has zero bytes), constants `SERVICE`, `USERNAME`.
