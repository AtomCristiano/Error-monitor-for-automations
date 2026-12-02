# automon-core: notes on the API versus SPEC.md

Additions and the choices SPEC.md left open. Names in SPEC.md are kept.

- `pathconfig`: the profile argument is `mode::Mode` (`Production` /
  `Development`). `PathConfig` has public `home` and `username` fields
  (initialized from `%USERPROFILE%` / `%USERNAME%`) so tests can redirect
  `{home}`. `PathConfig::resolve(profile, name, known) -> Result<Option<PathBuf>>`
  resolves exactly (no wildcards; `None` for JSON `null`), e.g. for
  `api_offline_fallback_root`. `to_sandbox_path_with_home(...)` and
  `from_sandbox_path(...)` (inverse, best effort) are added. A missing
  `sandbox.json` gives defaults; a missing seasons file gives no seasons (then
  `{season}` becomes a wildcard).
- `sandbox::SourcePlan` has an extra field `recent_file_limit` (from
  `sandbox.json`), because `sync` receives only the plans. `is_dir` is decided
  without touching production (an existing sandbox copy, else the Python
  `_looks_like_file` heuristic); `sync` uses the real production type.
- `sandbox::check_sources` reports `Unreachable` when a production path and its
  parent folder are both missing. `OpenInExcel` also matches Excel's shortened
  owner name (`~$` + name without its first two characters). Cloud-only files
  are never opened.
- `sandbox::sync` reports `SourceSync { name, production, sandbox, status,
  copied, errors }`. A failed copy gives `Stale(reason)` (old copy kept) or
  `Missing`. Also `reset_sync_state` ("Fresh sandbox"), `ensure_sandbox`,
  `lock_files`, `SyncState`, `read_resolved_paths` / `ResolvedPathRecord`.
  State `mtime` values are nanoseconds since the Unix epoch.
- `relink::relink_with_home(...)` takes an explicit home. The workbook's
  production path comes from the sync state (`source`), else the inverse
  mapping. Links copied by relink are recorded in the sync state.
- `events::RunEvent` uses `chrono::DateTime<Local>` for `started` / `finished`,
  `Option<PathBuf>` for paths and `Option<String>` for the summaries. Running
  markers: `EventLog::write_running(&RunningMarker)`, `remove_running(id)`,
  `running(&dyn Fn(u32) -> bool)`. The caller supplies the pid check, because
  core has no Win32 FFI.
- `result::classify` takes `local: Option<&LocalResult>`, `stderr_tail:
  &[String]`, `error_txt: Option<&str>`. A missing exit code with no result
  gives Failed "Exit code unknown...". `RunStatus::exit_code()` maps to 0/2/1.
- `api`: TLS uses `native-tls` (the Windows certificate store, which works
  behind corporate TLS inspection) and honours proxy environment variables.
  `ApiClient.retry_delay` is public (default 5 s). `start` returns the server's
  `run_id` when one is present, otherwise the generated uuid.
- `settings`: path fields are `String` templates. `ResolvedSettings` holds
  the `PathBuf`s plus `production_wait: Duration`. Defaults for
  `production_root` and `development_root` are empty, and `validate_root`
  reports them as not set.
