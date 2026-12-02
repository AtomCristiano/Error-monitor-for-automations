# automon (Rust launcher, monitor and debug runner)

Scope: `automon/` Cargo workspace. `SPEC.md` is the design contract;
`README.md` is the user guide; `crates/*/API_NOTES.md` record deviations.

- Crates: `automon-core` (no Win32 FFI), `automon-win` (Win32 only, no
  dependency on core), `automon` (CLI, engine, egui window). Keep that split.
- The Python contract (env vars, `result.json`, `resolved_paths.jsonl`,
  sandbox mapping) is shared with `automations/core/monitor_api_client.py`
  and `automations/core/sandbox.py`; change both sides together and update
  `SPEC.md`.
- Cargo is in `%USERPROFILE%\.cargo\bin`. From `automon/`:
  `cargo test --workspace`, `cargo clippy --workspace --all-targets`,
  `cargo build --release -p automon`.
- Engine side effects go through the `System` trait; tests use the fakes in
  `crates/automon/tests/common`. Tests must not start Excel/SAP/automations,
  touch J:/OneDrive/production folders, call the real API, or kill processes
  they did not spawn. Use `--settings` with a temp `automon.toml`,
  `AUTOMON_LOCK_DIR`, and an unused local API port for manual CLI checks.
