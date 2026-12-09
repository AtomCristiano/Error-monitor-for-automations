# automon

`automon.exe` launches the Python automations for Power Automate, monitors
them, and runs debug copies against a sandbox. It replaces
`miscellaneous/automations/core/error_monitor.py`. The contract is in
[SPEC.md](SPEC.md).

## Build

```powershell
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
cd automon
cargo build --release -p automon      # target\release\automon.exe
cargo test --workspace                # uses ..\venv\Scripts\python.exe for the fake scripts
```

The exe has the C runtime built in; copy `automon.exe` alone to the robot PC.
The window uses OpenGL (glow) and needs a working OpenGL 2 driver.

## Settings: `automon.toml`

`automon.toml` next to `automon.exe` (or `--settings <path>` on any command;
missing file = defaults). Edit it in the Settings tab or by hand:

```toml
production_root  = 'C:\Automations-PRODUCTION'    # the folder name must contain "production"
development_root = 'C:\Users\me\code'             # the folder name must not contain "production"
# production_python = '{production}\.venv\Scripts\python.exe'   (default)
# development_python = '{development}\venv\Scripts\python.exe'  (default)
# sandbox_root = '%LOCALAPPDATA%\automon\sandbox'  data_dir = '%LOCALAPPDATA%\automon'

[automations.E2E]
timeout_hours = 6            # optional per-automation override (also api_name)
```

`automon settings` prints the file path, resolved values and root problems.
`AUTOMATION_MONITOR_API_URL` overrides `api_url`.

## Power Automate (production)

Replace the `python.exe -m automations.sap.E2E` step with:

```
automon.exe run E2E
```

Set the action to wait for the application to finish, then read its exit
code. automon validates the production root, then takes the machine lock. If
a debug run holds the lock, automon asks it to stop and waits up to
`production_wait_minutes`. It then closes Excel/SAP processes that have no
window and registers the run with the monitor API. Next it runs the script
under a Job Object with the timeout (`sap` 8 h, `other` 23.5 h, or the
override). If the script itself reported nothing, automon sends fail or
incomplete. A production run never asks questions.

| Exit code | Meaning |
| --- | --- |
| 0 | Completed |
| 2 | Incomplete (also when the script ended without reporting a result) |
| 1 | Failed, timeout, or "Launch failed: ..." (bad root/python, unknown ID, lock not obtained) |
| 3 | Cancelled with the Cancel button: files removed, run dropped from the monitor site |

`automon.exe` is a window program: from `cmd` use `start /wait automon.exe run E2E`,
from PowerShell `Start-Process automon.exe -ArgumentList 'run','E2E' -Wait -PassThru`.

## Debug runs

In the window, open **Debug runs**, choose an automation, and press **Run**.
From the command line:

```
automon.exe run E2E --dev [--yes] [--fresh] [--close-apps] [--timeout-hours N]
automon.exe check E2E      # preflight only: lists findings and changes nothing
automon.exe sync [--yes]   # refresh the sandbox and relink workbooks only
automon.exe list [--dev]   # runnable automations
```

A debug run works through these steps, and stops at the first one that blocks it:

1. Checks that nothing else is running: no lock holder and no Python automation. If the PAD robot is running, automon asks first.
2. Closes Excel/SAP processes without a window. If Excel/SAP windows are open, it asks before closing them.
3. Checks the production files. A file open in Excel or locked asks you to Retry or Continue anyway; old sandbox locks can be removed.
4. Syncs the sandbox and relinks workbooks to it.
5. Runs the script from the development checkout with `AUTOMATION_SANDBOX_*` set.

While the script runs, the Excel guard checks every 2 s for documents open
outside the sandbox. With `strict_excel_guard`, it stops the run when it finds one.
**Stop**, the timeout, and a production run's yield request also stop the
run. Debug results never go to the API or the CSV fallback.

On the command line questions are answered **Cancel** unless `--yes` is given.

## The window

- **Monitor**: runs in progress, with elapsed time and timeout, and the latest
  results (✔ Completed, ⚠ Incomplete, ✖ Failed, 🚫 Cancelled). Every running
  row has a progress bar with what the automation counts: articles (HOC/P7 TO
  TEMPLATES, SIGNED DOCS), SAP exports, transactions, BOMs, materials,
  workbooks or PDFs, as `done / total (pct%)`; hover it for the current item.
  HOC TO TEMPLATES and P7 TO TEMPLATES also have a **Cancel** button. Click a row to see the
  details and **Open log**. **Clear** hides the rows already shown, without
  deleting anything. Every 3 s automon also checks `automations\other\error.txt`
  and `automations\sap\error.txt` in the production root, and adds a Failed
  row when they get new content.
- **Debug runs**: the automation, timeout, Fresh sandbox (copy everything
  again), and Close Excel/SAP after the run. Also the Run/Stop buttons, the
  step checklist, questions, live output (the last 5000 lines), and the
  result with its inputs, relink and Excel guard reports.
- **History**: every event from both modes, with filters for mode, status
  and text.
- **Settings**: all fields, with Browse buttons and a ✔/✖ check for each path. **Save** writes `automon.toml`.

## Cancel a run

**Cancel** works only until the automation writes to the database (HOC: its
first `HOC_logdata` row or KPI Appendix update, right after the first
workbook; P7: the KPI and `SAP_logdata` writes at the end). After that the
button is disabled. Cancel:

1. stops the script and closes the category's Excel,
2. deletes every file and folder the run generated or copied, and puts back
   files it overwrote (folders that also hold other files are kept),
3. releases the HOC/P7 Excel lock if the run held it,
4. asks the monitor API to drop the run, so the site shows the automation's
   previous status instead of Running.

From a terminal: `automon.exe cancel HOC_TO_TEMPLATES`. Power Automate sees
exit code 3. The start-up refresh of the costing database runs before cancel
becomes available, so it is never interrupted.

## Files written

| File | Purpose |
| --- | --- |
| `<data_dir>\events.jsonl` | One JSON line per run or `error.txt` detection (the window reads it). |
| `<data_dir>\runs\<time>_<ID>_<id>\` | `output.log` (`[out]`/`[err]` lines), `result.json` from the script, `resolved_paths.jsonl` (debug), `progress.json`, `commit.gate`, `artifacts.jsonl` and `backup\` (cancel support). |
| `<data_dir>\running\<id>.json` | Marker for a run in progress. Removed when the run ends. |
| `<api_offline_fallback_root>\automon_run_events.csv` | Written when an API call fails or no API key exists. Falls back to `<data_dir>\offline`. |
| `C:\ProgramData\automon\run.lock`, `run.lock.json`, `yield.request` | Machine lock shared by production and debug runs (`AUTOMON_LOCK_DIR` moves it). |
| `<sandbox>\automon_sync_state.json`, `automon_relink_state.json`, `sandbox_manifest.json` | Sandbox bookkeeping. **Fresh sandbox** deletes the sync state. |

automon only reads from production. It writes only the files listed above.

## Roll back to the old monitor

1. In the Power Automate flows, change `automon.exe run <ID>` back to the
   previous `python.exe -m automations.<category>.<ID>` step.
2. Close the automon window and start `error_monitor.py` again (or its
   PyInstaller exe).
3. Optionally delete `automon.exe`, `automon.toml`, `%LOCALAPPDATA%\automon` and
   `C:\ProgramData\automon`; the Python repository does not depend on them.
