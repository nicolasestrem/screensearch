# 07 — Known Gaps

Archived on the v0.4.7 release sweep (2026-12-07). v0.4.7 ships the 0.4.6 stabilisation run (never tagged on its own), the memory-pressure relief (#175), the dev-only `evalfixture` work (#179, #180) and the 2026-12 reliability arc (U0 #184, U1 #185, U2 #187, part 2 PR #189). Text below is moved verbatim from the live log.

## Current arc at release (moved verbatim)

### 2026-11-09 — Off-arc: four gaps in the throttle and the sidecar lifecycle (in flight)

Branch `feat/memory-pressure-throttle`, built from a measurement pass against the installed 0.4.5
build (32 GiB RAM, RTX 5060 Ti, screenpipe capturing alongside). It is deliberately **not** an arc and
adds no phase: the four gaps were found by that measurement and each one is a small, self-contained
change inside existing seams.

1. **Memory arm for the enrichment throttle** (`03 §5/§8`): physical usage (`GlobalMemoryStatusEx`)
   and system commit charge (`GetPerformanceInfo`, `CommitTotal`/`CommitLimit` × `PageSize`), same
   hysteresis and dwell model as CPU/GPU, four new `file-only` keys, so another application can
   throttle enrichment while ScreenSearch itself is idle.
2. **Level-2 relief** (`03 §5/§6`): entering Sustained now asks the supervisor to release the resident
   `llama-server` through a `PressureRelief` hook, outranking the backfill's keep-warm and never an
   explicit pin (a pinned model is left resident and the skip is logged).
3. **Embedder idle-unload** (`03 §8`): the in-process fastembed model is dropped after
   `enrich.embed_idle_ttl_secs` (default 900 s, `0` = never) with no embed and no embed in flight —
   eviction is refused while a session is in use — and reloaded on demand; the fifth new `file-only`
   key, behind a lazy holder that loads on first use.
4. **`06` #23 GPU blindness**: re-measured and recorded with three fix options; no implementation.

Recorded here because the measurement itself is the finding: CPU/GPU arms cannot see a machine that is
out of RAM while this app is idle, and the shipped throttle's level 2 only paused lanes — it freed no
memory at all, because the 6–8 GiB is held by the sidecar rather than by the workers. Status at the
time of writing: the code is on the branch, and an isolated harness with the real cached model has
verified the embedder's load → idle-unload → reload lifecycle (`05`); **no whole-app run has been
measured for memory** — the installed-0.4.5 numbers in `05` are baseline, not the changed build's
footprint — and the first ordered gate passed its build stages but failed its full test on the new
Windows `idle_ttl_bounds_eviction` test. After the forward-only clock and completion-handle fixes,
gate2's targeted and workspace suites passed (embeddings unit 8/2 ignored, both ignored real-model
tests 2/0 on the final code; `inference` 125; `no_orphan` 1; `reap` 3; kernel 228 incl. throttle 3 and
settings 32) but the full gate stopped at `rebuild::settings::spec_table_parses_to_the_committed_sets`
(49 against an incidental hardcoded 44, now corrected in the test). The narrow rebuild test then
passed 6/0, and gate3 (`artifact://327`/`331`) recorded EXIT=0 on every build and test step with the
full workspace aggregate `{"suites":86,"passed":1650,"failed":0,"ignored":17}` and
`BINDINGS_REGEN_CHANGED=[]`; its `bindings_git_diff` EXIT=1 was the pre-commit caveat (nothing
committed, no commit authorized). Since then the user authorized committing on the new branch
`feat/system-memory-relief`; all 31 feature paths are staged with the generated bindings, and
`git diff --exit-code -- ui/src/bindings` now exits 0 with no output (the staged diff check excluding
generated TypeScript also exits 0), so the guard is satisfied by the staged tree. Nothing is committed
yet. No whole-app runtime footprint, reload latency, real level-2 relief or changed-build native
acceptance is claimed. Left open by this change: `06` #23 (GPU arm), `06` #150
(the 0.4.5 launch panic, unrelated and untouched), the whole-app idle-footprint and timed-reload
measurement, one real level-2 relief on a starved machine, and the pinned rule in Maintainer
decisions below, decided but reversible.

## Open, carried forward: items closed in this release

### Engineering hardening and known defects

- **#91 Monitor hot-unplug mid-session stalls capture silently.** Owner: agent. Status: still open and
  out of scope for 0.4.5 by maintainer decision; no display-topology handling exists (no
  `WM_DISPLAYCHANGE` handling in `crates/capture`); sessions make the stall visible but silent data
  loss remains possible (`UI_REFERENCE.md:234`).
  - **2026-11-10 (0.4.6 stabilisation run, item 8): blocked on spec silence, no code change.** The
    0.4.6 queue asked for this row to be reproduced in a test seam and closed. Reading the row, the
    `03` capture sections and the cited `UI_REFERENCE.md:234` line shows the specs prescribe no
    behaviour for a topology change: `03` has no sentence on hot-plug, unplug, re-enumeration, capture
    restart or a monitor-level capture state. Its nearest sentences are the `CaptureSource` shape
    (`:64-71`), "one frame per monitor" for `capture_now` (`:787-791`), `capture.monitors`
    (`:1791`), the corrupt-frame skip (`:2462`) and the multi-monitor v1.0 DoD line (`:2468`).
    `UI_REFERENCE.md:234` requires only "an unplugged monitor degrades honestly" and states in the
    same cell that `#91` stays out of scope. Implementing a trigger, recovery policy or status flip
    here would invent a product decision, so the item stops and asks.
  - **#91 question (blocks implementation).** Which behaviour is required when the display topology
    changes mid-session? Each of the following is currently unspecified and must be decided before
    code:
    1. **Trigger.** Is a change detected by `WM_DISPLAYCHANGE`/`WM_DEVICECHANGE` on a message-only
       window in `crates/capture`, by the WGC `GraphicsCaptureItem.Closed` event per monitor, or by
       both? (A frame-timeout watchdog is not admissible: `03 §7f.2` says absent frames cannot prove
       inactivity, and limits interruption records to observed start/stop and worker errors.)
    2. **Capture action.** On a change, must the worker re-enumerate and recreate sessions for the
       surviving monitors, stop the loop and let the kernel restart it, or only report and leave
       recovery to the user's manual STOP/START (today's two-click path)?
    3. **Status.** Which `ComponentStatus` must `readiness.capture` hold while the topology is
       unresolved (`error`, or `unavailable` as for "no capturable monitor"), and must `/v1/health`
       stop reporting `capturing:true` (it currently reflects handle presence only,
       `crates/kernel/src/lib.rs:958-961`)?
    4. **UI state.** `UI_REFERENCE.md:234` requires only "degrades honestly": is that a StatusRail
       chip plus tray error glyph plus a toast naming the missing display, or something else, and does
       the Settings · Capture "Paused" line (`ui/src/routes/settings/Capture.tsx:243`) participate?
    5. **Re-indexing.** `monitor_index` is OS enumeration order (`crates/capture/src/monitors.rs:69`)
       and is persisted in `frames.monitor_index`; `capture.monitors` stores indices. After
       re-enumeration, does a saved index follow the physical display, or stay positional (today's
       behaviour, which can silently capture a different display)?
    6. **Replug.** Does capture resume automatically when the display returns, or does recovery stay a
       user action?
    The answer belongs in `03` as the normative sentence this row lacks; then `#91` can be un-deferred.
  - **Reproduction seam (identified, not committed).** A `FakeCapture` whose `next_frame()` never
    yields reproduces the *user-visible* stall through the existing kernel factory seam
    (`crates/kernel/src/lib.rs:661-664`, tests at `crates/kernel/tests/pipeline.rs:28-58`): readiness
    stays `Ready` and `is_capturing()` stays true while nothing is stored. It cannot verify a fix, and
    a committed test asserting the stall would encode the very behaviour no spec authorises, so this
    run left it as the reproduction recipe. The capture-crate cause has no seam at all:
    `monitors::enumerate()` is called directly from `crates/capture/src/wgc.rs:108`, and
    `MonitorState::new` needs a real `HMONITOR` (`:155`).
  - **2026-12-07: answered by `03 §7k` (A159, approved 2026-12-06); implemented in PR #189 (`06`
    #159).** A supervisor rebuilds the capture source on positive evidence: loop `SourceShutdown`, a
    loop-task panic, a display-topology change (`WM_DISPLAYCHANGE` on a hidden top-level window,
    debounced 2 s, or `GraphicsCaptureItem.Closed`) and, by the 2026-12-07 ruling, a stall confirmed
    by a frame-pool liveness probe (`capture.stall_rebuild_secs`). Backoff runs from 2 s doubling to
    300 s; readiness shows `recovering (attempt n)`; there is one error toast and one recovery toast
    per episode; a stop cancels. An explicit monitor selection plus a changed display set halts with
    an error until the user re-selects (Q5/Q6: positional indices stay; replug recovery is the
    user's re-selection). The own-window skip is per monitor. `§7f.2` bars reporting inferred
    inactivity, not recovery: a rebuild records an observed `worker_error`, closed by the next
    start. Not yet verified on real hardware (`05`).
- **#72 60-frame host-RAM retest on a current bundled build** (`06` #15, #169). Owner: agent.
  Status: **retest done 2026-12-07 on build 12629 only** (the installed build; `05` U7). The vision
  sidecar grew 180.9 MB per request with default flags; the growth is llama-server's host-RAM prompt
  cache (`--cache-ram`, default 8192 MiB), not an unbounded leak, and `--cache-ram 0` flattens it
  (1.0 MB per request over 120 requests, same speed). The vision lane now launches with `--cache-ram
  0` when the binary lists the flag (`06` #15, `03 §6`). The newest release, the fallback `b11739`
  and the CUDA build were not measured (new entry below). The recycle valve stays active.

## 2026-11-20 — Off-arc: synthetic-dataset scale in the dev-only `evalfixture`

**Question (spec silent).** Neither `02` nor `03` defines a synthetic-dataset tool beyond the
committed P4/P5/P6 fixture, and the repository has no approved arc past 0.4.5. The maintainer asked
for a tool that builds **large** synthetic datasets for testing, and in this session chose: extend
`crates/evalfixture` (not a new generic generator or a DSH tool), generate ScreenSearch history, and
go past the then-current caps (52 weeks, 10,000 frames/week, fixed 2026-09-07 start).

**Resolution (owner: maintainer; requested 2026-11-20).** `ssv2c-evalfixture gen` keeps the
production-Store-writer path and a byte-identical default fixture, and gains
`--start <Monday on or after 1970-01-05>`, `--weeks` 1-1040, `--frames-per-week` 2-50,000, guarded
by a 2,000,000-frame ceiling per fixture (~3 h / ~18 GB at the measured rate). The read-back digest
streams page by page so memory stays bounded, and model work is bounded by `--no-embeddings` /
`--embed-frames <n>` (embed-all remains the default only up to 20,000 frames). Dev-only: no schema,
settings, IPC or shipped-runtime change.

## 2026-11-21 — Off-arc: `evalfixture` personas and JSON export (dev-only)

**Question (spec silent; one contradiction).** Neither `02` nor `03` defines synthetic personas
or a JSON export, and the repository has no approved arc past 0.4.5; the maintainer asked for
both as an off-arc extension of the dev-only `evalfixture` crate. The brief's environment axis
asked for "all three OS flavours" (Windows/macOS/Linux), which contradicts the product's hard
Windows-only rule (`CLAUDE.md`) and the maintainer's in-session correction of 2026-11-21 ("It's
a windows only app RTFM").

**Resolution (owner: maintainer; requested 2026-11-21).**

- Personas are **data definitions**: `crates/evalfixture/src/gen/personas/` holds three files of
  `Persona { .. }` literals plus shared localized label packs. A definition sets who (occupation,
  age band, invented name, employer or none), environment (language and locale, country, fixed
  UTC offset, one or two monitors), Windows tools (apps with `app_hint` stems, sites, file types,
  folders), rhythm (a cycle of weekday patterns so shifts/part-time/weekends are data, the active
  window, a daily nap, national holidays and whole vacation weeks) and content (contexts with
  week ranges that encode started/dropped/resumed work, documents, searches, media). Adding a
  persona later is one literal, no new Rust logic; `gen/life.rs` plans the timeline and
  `gen/render.rs` draws the screens generically from the data.
- The catalogue is 33 personas across 14 languages and 25 countries; 29 are non-technical lives
  (no terminal, no code editor, no code host). **Every persona is a Windows desktop user**: the
  OS axis was removed after the correction above, and the persisted `os` is always `"windows"`.
  The brief's "all three OS flavours" coverage is deliberately dropped as contradictory with
  product scope; the catalogue varies the other axes instead.
- CLI: `gen --persona <id>`, `gen --persona random` (picked from the seed) and
  `gen --list-personas` (`id<TAB>description`, one line each). Without `--persona` the pinned
  default fixture is unchanged (committed digest `69dac6e6...`); the same seed and persona print
  the same digest, and another persona produces different frames, apps and text.
- `export --db <path> --out <file.json>` writes one plain UTF-8 JSON file (persona, range,
  projects, sessions with apps/titles/word fragments, per-day activity): no SQLite, no vectors,
  no images, no full captured text. The same database always produces a byte-identical file, and
  the project-grouping rule, timestamps and word rules are documented in `docs/TESTING.md`.
- The persona identity is persisted in the `evalfixture.persona` settings key; a fixture
  generated without `--persona` writes no such key and exports with the documented
  `northwind-tech` identity. Dev-only: no schema, settings, IPC, runtime or network change, and
  nothing outside the dev-only crate.

## 2026-12-06 — Reliability arc: spec-silent points (decided 2026-12-06/07; see each point)

Found while drafting the SPEC units of `docs/kickoffs/RELIABILITY-2026-12.md`. Each point is
silent in `02`/`03`; none was guessed in code. Proposals are in `06` (#157–#168).

1. **Windows session end.** `03 §7d` defines quit (tray menu, or window close with close-to-tray
   off) as a clean shutdown but says nothing about sign-out, restart or power-off. Production log
   gaps were all power-offs (step 1, `05`). Question: should `WM_ENDSESSION` run the graceful
   shutdown, and within what budget? → `06` #168.
   **Resolved** by `06` #168 (PR #189). `03 §7d` "Session end" now specifies it:
   `WM_QUERYENDSESSION` is answered yes; a confirmed `WM_ENDSESSION` (including Restart Manager
   `ENDSESSION_CLOSEAPP`) runs the one graceful shutdown under `SESSION_END_BUDGET_MS = 4000`; the
   run marker is cleared only when the shutdown completed; the log is always flushed; a shutdown
   block reason is held only while a Telegram send is in flight. The handler ends the process itself
   after flushing. The 4 s worst case is not measured (new entry below).
2. **On-demand vision vs `embed_text` priority.** The code gives on-demand vision priority 10 and
   cites `03 §5`, but `§5` only says "`embed_text` (priority normal)" (`03:579`). Question: which
   lane is claimed first when both are queued? → `06` #161 / A161.
   **Resolved** by `06` #161 (PR #189). `03 §5` now names the ladder as kernel constants:
   `PRIO_EMBED_TEXT = 20` > `PRIO_VISION_ONDEMAND = 10` > 0 for every background kind, so a fresh
   frame becomes searchable before any vision backlog, including an explicit range request.
   `session_summarize` is claimed only in a second claim step when nothing else is claimable (`06`
   #162, ruled 2026-12-07). Existing priority-0 `embed_text` rows still drain.
3. **A failed scheduled week is a missed week.** This rule (PR #140) is recorded only in
   `specs/archive/07_KNOWN_GAPS.v0.4.2.md:16-26`, never in `03 §8e`; its edge cases (a)–(d) are
   still open. Question: write it into `§8e`, and does it hold once automatic retry exists? →
   `06` #157 / A157 (d).
   **Partly resolved** by `06` #157 (PR #189). `03 §8e` now carries the rule with A157 (a)–(e): a
   FAILED scheduled week counts as missed only when it is terminal, i.e. no automatic retry is
   pending (`191a462`; `docs/API.md`). Case (d) (does a recorded missed week stay after a later
   successful regeneration?) remains open, and R5 (listing terminally FAILED scheduled days in
   `missed_windows`) stays deferred as approved.
4. **Reasoning in report passes.** `03 §8b`/`§8c` budget report passes in tokens but do not say
   whether a reasoning model may think inside them; both registry answer models reason and the
   reasoning shares the 2048-token reply budget. Question: request reasoning off per pass? →
   `06` #160 / A160 (decision T).
   **Resolved** by `06` #160 (PR #189), with a deviation ruled 2026-12-07. Measured on llama.cpp
   build 12629 with the Quality answer model: the per-request switches
   (`chat_template_kwargs.enable_thinking=false`, `reasoning_effort`, `reasoning_budget`,
   `thinking_budget_tokens`) are ignored, and a 2048- or 4096-token reply is spent entirely on
   reasoning. Report passes therefore append a closed, non-empty `<think>` assistant prefill when
   the loaded template contains `<think>` (`GET /props`, read once per spawn). `03 §8b` records the
   mechanism; reasoning text never counts as summary text. The Default tier is not measured (new
   entry below).

**Resolved in this arc, recorded elsewhere:** crash tracing (panic hook, unclean-exit marker, log
retention) was spec-silent and is now normative in `03 §9`/`§6`, merged in #185 (`06` #155). Shutdown
cancellation of a report run was not silent: `03 §8c` already requires the run to return to
queued; the code is fixed in PR #187 (U2, `fix/memory-pipeline-visibility`).

## 2026-12-07 — Reliability arc part 2: readings and new gaps

Recorded while implementing `06` #154–#168 on `feat/reliability-arc-2` (PR #189,
`docs/kickoffs/RELIABILITY-2026-12-PART2.md`). Readings are how the code answers a point the spec
leaves open; gaps are open items with an owner.


### Readings (implemented; recorded so they are not re-asked)

- **Heartbeat tick lifetime (A158, trap 5).** The capture heartbeat tick runs for the kernel's
  whole life once started, with capture on or off: every 60 s it rolls the counter window and
  refreshes the `/v1/health` snapshot. Only its INFO log line needs capture intent. Owner: agent.
  Status: implemented (`snapshot_refreshes_while_capture_is_off`).
- **Stall accounting (A159, trap 7).** A frame or `unchanged` on any monitor resets the stall
  timer. Gated cycles (lock, own window, excluded app), cycles while locked or idle (input ≥ 60 s or
  unreadable), error-only cycles and an all-`no_frame` cycle with an `own_window` monitor neither
  count nor reset. A probe error counts as no frame. Owner: agent. Status: implemented.
- **Automatic-retry ownership and receipts (A157).** Ownership is checked at due time only: a
  disable and re-enable before the due time with the same `schedule_id` keeps the retry; a
  cancelled retry is not revived by re-enabling. A FAILED attempt with a pending retry still
  records vault, index and Telegram skip receipts, as manual Retry does; a later success creates
  linked attempts. Retry timing follows the wall clock. Owner: agent. Status: implemented.
- **Legacy FAILED runs (A157).** Runs that failed before automatic retry existed carry no
  `auto_retry` and are not retried automatically (for example the production runs of 2026-12-02
  and 2026-12-03); manual Retry remains the path. Owner: maintainer. Status: by design.

### Gaps

- **Block-reason skip.** Not taken: the Telegram block reason was implemented (#168), so there is
  no skip to record.
- **Low-disk degrade target (A166).** Spec-silent stopping point; **resolved** by ruling
  2026-12-07: while low on disk the sweep degrades the oldest screenshots, text kept, until free
  space reaches `storage.min_free_gb` + 1 GiB, then stops (`03 §8` row amended). Recorded here as
  decided.
- **"Capture never waits" in `03 §7e` and `§8c` (A166).** A166 amended only `§5` and `§7h.7`;
  **resolved** by ruling 2026-12-07: both now carry the bounded-wait wording.
