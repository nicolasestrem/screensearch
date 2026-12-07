# Changelog

All notable changes to ScreenSearch V2c are documented here.
The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

> Detailed AI build records live in `specs/08_CHANGELOG_AI.md`; this file is the
> human-facing summary.

## [Unreleased]

### Fixed

- **A development build can no longer take over "Run at startup".** Launching a debug build on a
  machine where the setting was on rewrote the Windows startup entry to `target\debug`, so the next
  logon opened a console window and a WebView stuck on "localhost refused to connect". Dev builds now
  never touch the startup entry, and at boot an installed release re-points the entry at itself, so
  a machine already in that state repairs itself on the next launch. With the setting off, launch
  now also removes a leftover startup entry that was disabled in Task Manager.

## [0.4.7] - 2026-12-07

### Fixed: capture recovers by itself

- **Capture restarts on its own when it stops working.** This covers a lost capture source, an
  internal failure, a display being attached, detached or reconfigured, and a capture that keeps
  running but delivers nothing. While it retries, the status reads "recovering (attempt n)". You
  get one notification when capture stops and one when it is back.
- **If you chose specific monitors and the set of displays changes**, capture stops and asks you
  to choose again, so it never records the wrong screen.
- **The app's own window is skipped only on the monitor it is on.** Other monitors keep being
  captured.
- **The tray Start/Stop entry follows what you asked for**, so you can stop a capture that is
  recovering.

### Added: an honest health report

- The local API's `/v1/health` now reports what capture is actually doing: whether it is running,
  when it last took a frame, why it skipped cycles, how many times it recovered, queue and
  dead-job counts, and free disk space. A short status line is written to the log every minute.

### Fixed: signing out or restarting Windows closes the app cleanly

- Signing out, restarting or shutting down Windows now runs the same clean shutdown as quitting,
  within a few seconds, so a normal sign-out no longer leaves an "ended uncleanly" note at the
  next start. If a report is being sent to
  Telegram at that moment, Windows shows that the app is finishing it.

### Fixed: memory reports

- **"Partial" now means something was actually lost**, and the note says what: frames that could
  not be summarized, the pass limit, a pass that returned no text, or evidence no longer kept.
  Sampling a busy day is no longer called partial. Every note states how many frames were sampled
  and summarized.
- **Reports finish more often.** A summary pass that returns nothing, or never starts answering,
  is tried once more. Thinking answer models no longer spend the whole reply on reasoning in
  report passes.
- **A report can no longer run for hours.** A daily or weekly report that has not finished within
  an hour (adjustable) fails with a clear message.
- **Failed scheduled reports retry automatically**, up to twice (after 15 minutes, then after 2
  hours), when the failure was in generation or saving. A scheduled week is counted as missed only
  after its retries are used up.
- Three new advanced settings in `advanced.toml`: the reply budget per report pass, how long a
  pass may wait for its first output, and the report time limit.

### Changed: background work

- **Screenshots are described in the background by default**, 200 at a time while you are away.
  Profiles that already saved the old values in `advanced.toml` keep them until you change them.
- **New text becomes searchable before any screenshot backlog is processed**, including a range
  you asked to describe.
- **The slowdown under load ignores ScreenSearch's own work.** It reacts only to other programs
  using the CPU. Memory pressure frees the models at most once per episode and then waits
  10 minutes before background description resumes.
- **Past sessions get a title and summary in the background** while the computer is idle, a few at
  a time, after screenshot descriptions are done.
- **The vision model's memory no longer grows with every screenshot.** Its prompt cache, which it
  never reused, is turned off.

### Fixed: threads and entities

- **Common terms no longer glue unrelated sessions into one thread.** An entity that appears in
  most sessions no longer starts a thread. Character sets, hash names, time zones, model names and
  program files are no longer read as tickets or project files, and terminal working folders are
  recognised.
- **Existing history is re-read once with the new rules** after the update. Threads you created or
  edited by hand are kept; a rename of an automatic thread is lost if the re-read replaces that
  thread.

### Fixed: slow text reading from apps

- An app whose accessibility text is slow to read is paused for longer each time it misbehaves,
  up to a week, and the pause is kept across restarts. Every slow read is noted in the log.

### Added: storage stays within bounds

- **Screenshots are capped at 100 GB by default.** Above the cap, the oldest screenshots are
  removed and their text is kept, as retention already does. A notification tells you when this
  happens. Set the cap with `storage.max_frames_gb` in `advanced.toml` (`0` turns it off).
- **Capture pauses when the disk is nearly full.** Below 5 GB of free space (`storage.min_free_gb`),
  ScreenSearch stops storing new screenshots, tells you once, and shows "low disk space" as the
  capture status. It also removes the oldest screenshots, keeping their text, until 1 GB more than
  that is free. Capture then resumes by itself. "Capture now" refuses with a clear message while
  paused.
- **A text recognition call that hangs no longer stalls capture.** After 15 seconds
  (`capture.ocr_timeout_ms`) the frame is dropped and the recognizer is restarted.
- **Finished background jobs are cleaned up after 7 days** (`jobs.done_retention_days`), so the
  database no longer keeps most old job records forever.
- **Search, history and the health report stay responsive while background work writes**, and
  capture waits for background writes for only a short, bounded time.

### Added: crash reports can be read after the fact

- Each crash record and the startup log now identify the exact build, and each release publishes
  its debug symbols, so a crash report from an installed app can be turned into readable function
  names. The installer does not grow.

### Added: crash tracing

- A panic is logged at ERROR with its location and a backtrace, and also written straight to
  `logs/panic.log`, so it survives a crash that ends the app before the log is flushed.
- At startup the app reports whether the previous run ended without a clean exit, and whether the
  system restarted since (Windows shut down while the app was running) or not (crash or forced
  kill).
- Logs keep the newest 14 daily files.
- The inference sidecar's log from the previous start is kept as `llama-server.prev.log`, and every
  sidecar exit the app observes is logged with its exit code.

### Fixed: background failures are visible in the log

- A failed memory report now logs the underlying error at WARN (cancellation at INFO, blank model
  output as its own WARN) instead of only the `GENERATION_FAILED` code. Error codes and messages
  returned to callers are unchanged.
- A job retry logs at WARN and a dead-lettered job at ERROR, with kind, attempt and error.
- The insight and session-embed schedulers log a one-line pass summary at INFO.
- The cluster job's per-pass line is renamed `graph cluster pass complete` and is INFO only when
  the counts changed. `graph backfill complete` remains the evidence driver's line.
- A throttle level change logs the pressure sample that caused it.
- The insight scheduler enqueues one pass per idle episode instead of one every tick while idle.

### Fixed: quitting during a memory report no longer fails it

- **A report that is still generating when the app quits is put back in the queue** and runs again
  at the next start, as the spec requires. It used to be saved as FAILED with skipped note and
  Telegram receipts, and a scheduled weekly report was then listed as a missed week.
- **The memory pipeline now explains itself in the log:** why a note or digest was skipped, the
  error behind a failed run, when the report worker starts and stops, and when its periodic pass
  starts or stops failing. No report text is logged.

## [0.4.6] - 2026-11-10

> Prepared but never tagged or published; these changes first shipped in 0.4.7.

### Fixed: updater startup race

- Register updater state before creating any webview, preventing the 0.4.5 launch panic when the
  mounted UI reads update status before the setup hook finishes. No retry loop was added.

### Fixed: reset markers read the app's own defaults

- **A settings row's "changed" marker and its reset now use the defaults the app itself reports.**
  The interface compared against its own copy of the defaults, which could silently drift from the
  app. It now reads the app's defaults over the local bridge and keeps the old copy only as a
  placeholder while that answer is in flight. A build-time test compares the app's answer against
  every row's declared default, so a changed default can no longer pass unnoticed.

### Fixed: the throttle readout catches up when a setting is saved

- **Turning the enrichment throttle on or off updates its readout immediately.** Saving any setting
  refreshed the settings, hotkey and API status but not the throttle status, so Settings > Advanced
  could keep showing the pre-save throttle state until the next pressure sample. A save now refreshes
  the throttle status too, and the readout takes its on/off line from the saved switch, so turning it
  off shows the off line at once and turning it on keeps the honest "waiting for the first pressure
  sample" state until a measurement exists.

### Changed: the enrichment throttle can see memory, and level 2 now releases the vision model

**Baseline, measured on the installed 0.4.5 build before any change**, on the maintainer's box
(RTX 5060 Ti 16 GB, 32 GB RAM, screenpipe capturing alongside): while the vision sidecar was
loaded it held ~5.8 GB of available physical RAM, ~8.4 GB of commit charge and ~6.8 GB of VRAM, and
the in-process embedding model held 1233 MiB of private bytes while completely idle. Neither was
reachable by the shipped throttle, because back-to-back `vision_tag` batches pin CPU at 100 % and
would have throttled the app during its own work. These are baseline numbers, not a measurement of
this branch's build.

- **The throttle now watches host memory, not just CPU/GPU.** A third arm reads whole-machine
  physical usage and system commit charge every sample (two Windows calls, and both must succeed —
  the commit total and the limit it is compared against come from one `GetPerformanceInfo`
  snapshot) and feeds both into the same hysteresis machine. This is the case the CPU/GPU arms
  cannot see: a machine that is out of RAM while ScreenSearch is idle — a large editor, another
  recorder, a wall of browser tabs — where `vision_tag` claims are simply not happening and
  nothing throttles.
  Commit charge catches the other half: a process that has committed far more memory than it is
  actively using, before physical RAM actually runs out. Either reading at its enter threshold
  raises the level; both must cool below their exit thresholds before a level can drop. Defaults are
  90 %/80 % for both. On this box that sits above the app's own measured vision peak (77 % physical,
  67 % commit), so with these defaults it does not throttle itself during its own vision batches
  here — but the arm is not promised to stay quiet on a host whose own workload crosses 90 %, which
  is exactly why the thresholds are settings rather than fixed behaviour.
- **Level 2 releases the vision model.** Pausing `vision_tag` frees no memory — the sidecar holds it.
  On the transition into Sustained the governor now asks the supervisor to unload the resident
  `llama-server` through the same gate-then-kill path as the manual Unload control, so a starved
  machine is meant to get its VRAM and commitment back instead of only its workers paused. Relief
  outranks the idle backfill's keep-warm (a drain exists to avoid cold starts, not to hold memory a
  machine needs), never an explicit user preload: a pinned model stays and the skip is logged per
  rule A. It is edge-triggered on entering the level, so a long starvation window cannot become a
  kill/reload loop. The Settings copy says the app tries to free the AI model's memory unless the user
  explicitly kept it loaded — a try can be skipped (kept loaded) or refused (nothing resident), so it
  does not claim a release happened.
- **The embedding model unloads after 15 idle minutes.** fastembed now lives behind a lazy holder that
  loads on first embed (or eagerly at startup, so a first search is not cold), reports its dimension
  and model name without loading, single-flights concurrent loads, and drops the ONNX session once
  `enrich.embed_idle_ttl_secs` (default 900, `0` = never) has passed with no embed. A session an embed
  still holds is never dropped mid-flight: the sweep and the manual unload return `false` and leave it
  resident, and the load gate spans teardown so a reload cannot overlap it. That gate belongs to the
  load, not to the search waiting for it: a load that is still running finishes and keeps its result
  even when the search that started it was abandoned, so the next search reuses that model instead of
  starting a second copy beside the first. The baseline above was 1352 MiB private with the embedder
  resident and 119 MiB with embeddings disabled; the 119 MiB came from a different configuration. An
  isolated harness with the real cached model verified the lifecycle narrowly: 7 MiB before load →
  1228 MiB loaded → 26 MiB after the idle sweep (TTL 2 s) → 1234 MiB after reload, with an identical
  768-dim query vector (max diff 0). That is the holder, not the whole app: it does not establish the
  app's idle footprint, and the reload latency is still untimed.
- **Settings · Advanced and the StatusRail show memory truthfully.** The throttle readout in
  Settings · Advanced gains `RAM 71% (8.3 GiB available)` and a Commit percentage from the same
  sample as the usage number, reports available memory rather than calling it "free", says "not
  monitored" rather than printing 0 % when a reading is unavailable, and its level-2 line says the app
  tries to free the AI model's memory unless the user explicitly kept it loaded. The rail tooltip
  adds the RAM and commit percentages to its CPU/GPU line. All five new keys (four memory thresholds,
  one idle TTL) are `file-only` in `advanced.toml`, so the closed 26-key UI ceiling is untouched.

Status: implementation on `feat/memory-pressure-throttle`. The final ordered gate ran every build and
test stage green — `ui_ci/lint/build`, the staged MCP sidecar, `cargo fmt`, clippy with `-D warnings`,
`cargo build` and `cargo test` all exited 0, with the full workspace reporting 86 suites / 1650 passed
/ 0 failed / 17 ignored and the four regenerated bindings unchanged across the test run. The app
itself was not run for memory: the harness above covers only the embedder lifecycle, so no
changed-build footprint, reload latency or native acceptance is claimed. At gate3 time the binding
guard exited non-zero only because nothing was committed; the user has since authorized the commit on
the new branch `feat/system-memory-relief`, with the generated bindings staged and
`git diff --exit-code -- ui/src/bindings` now exiting 0 with no output, so the guard is satisfied by
the staged tree — nothing is committed yet.

### Fixed: a settings save stops warning about hotkeys, Ask shows its answers as Markdown, Settings rows line up

- **Saving any setting no longer re-registers an unchanged global hotkey, and no longer shows a
  spurious warning.** Every save in the shipped 0.4.5 build produced a second toast, `Could not
  register mark hotkey: HotKey already registered: HotKey { mods: Modifiers(ALT | CONTROL), ... }`,
  because the registration path treated a chord this process already held as a conflict, cleared
  the stored chord, and then retried the same doomed registration on every later save. Registration
  is now idempotent and ownership aware: a chord the app already holds is never registered twice,
  chords are compared canonically instead of as raw strings, and a failed registration can no longer
  discard a chord that is still active. Both the mark hotkey (Ctrl+Alt+M) and the Flow overlay
  hotkey (Ctrl+Alt+Z) go through the same path, and no Rust `Debug` output can reach a toast: a
  genuine conflict now reads as plain language, for example "another app is already using that
  shortcut".
- **Ask v2 renders its answers as Markdown.** `/ask` printed the model's Markdown literally, with
  visible `**bold**` and `- ` list markers, while the Recall Ask tab rendered it correctly. Both
  surfaces now render through one shared component (react-markdown with GFM and the `prose-deck`
  typography), so they look identical; the citations row is unchanged, and react-markdown still
  loads with the route chunk instead of the initial bundle.
- **Settings controls sit in one fixed column.** In Settings > General the `Launch at startup`
  toggle sat further left than the `Close to tray` toggle, because the shared row let the control
  slot size itself to the hint text. The control column is now fixed in the shared row, so every
  control in a category starts at the same position.

## Older versions

Releases 0.4.5 and earlier are archived in [CHANGELOG-ARCHIVE.md](./CHANGELOG-ARCHIVE.md).
