# 06 - Patch Plan

The 0.4.5 arc shipped in v0.4.5. Ten phases, PRs #150-#166: P1 #150 `e27f42c`, P2 #151 `7e73e30`,
P3 #153 `0dfa2f5`, P4 #155 `aceca58`, P5 #157 `722f29e` (plus the review-fix pass #159), P6 #160
`6d906a7`, P7 #161 `5d15301`, `60c60d8`, `8e0883a`, P8 #164 `eb556d1`, P9 #165 `9112087` and
P10 #166 `e459185`. Every contradiction and ruling raised in those phases is archived at
`specs/archive/06_PATCH_PLAN.v0.4.5.md`. The rows that were still open or deferred when the arc closed
are carried forward here: `## Still open from earlier arcs` holds every one of them, re-checked
against the v0.4.5 tree (`9c45ae8`, #172) on 2026-11-09. New rows start below.

## Still open from earlier arcs

| # | Priority | Issue | Source (spec §, file:line) | Fix | Status |
|---|---|---|---|---|---|
| 15 | P5 | **Upstream llama.cpp multimodal host-memory leak (build 9842).** ~149 MB committed host RAM leaked per vision inference; VRAM flat. Mitigated locally by the `sidecar.recycle_*` valve (recycle at a committed-RAM ceiling). Real fix requires a newer bundled `llama-server` build. | `07` #72; `specs/03_MASTER_PRODUCTION_SPEC.md §8`; `crates/inference` sidecar lifecycle | **Open (upstream).** Local mitigation shipped (`sidecar.recycle_enabled` default true, `sidecar.recycle_rss_mb` default 0=auto). Upgrade the bundled llama-server build when a fix lands upstream; re-run the 60-frame isolated test to confirm RSS stays flat. | open — owner: maintainer (upstream). Status 2026-11-09: still open — the installer now resolves the newest upstream release instead of a pinned 9842 (`crates/inference/src/download.rs:119-121`, fallback asset `b11739` at `:136`), but no 60-frame RSS re-run is recorded anywhere, `07` #72 (`:281`) still says "re-run the 60-frame test when it lands", and the valve still ships (`crates/kernel/src/settings.rs:449-450`, `03` §8 `:1825`). status unverified: no RSS measurement taken in this pass. Gap close (2026-11-09): the leak itself is untouched — the new level-2 relief and the embedder idle-unload only shorten how long a leaky process or session stays resident. Retest 2026-12-07 (reliability U7, `05`): on build 12629 (installed) the vision sidecar grew 180.9 MB per request (164.0 after warm-up) over 33 requests; `--parallel 2` and CPU-only gave the same slope. The growth is llama-server's host-RAM prompt cache (`--cache-ram`, default 8192 MiB), not an unbounded leak: with `--cache-ram 0` the slope is 1.0 MB per request over 120 requests at the same speed (1.62 s vs 1.66 s). The vision lane now launches with `--cache-ram 0` when the binary lists the flag (`7848ed4`, ruled 2026-12-07, `03 §6`, PR #189); the recycle valve stays as the backstop. Live in an isolated profile: the capability probe reports `cache_ram: true` and 21 vision requests logged no prompt-cache growth line. The newest release, `b11739` and the CUDA build were not measured (downloads refused in that session). Build-pin decisions move to #169. |
| 23 | P3 | **PDH `\GPU Engine(*)\Utilization Percentage` is blind to the sidecar's Vulkan compute** on this NVIDIA box: ~1–2 % summed across all engines while `nvidia-smi` reads 80–100 % during vision inference. `crates/sysmon`'s GPU pressure probe uses exactly these counters, so the 0.2.1 enrichment throttle's GPU arm (`throttle.gpu_enter_pct`) can never engage for the workload it was built to throttle — `gpu_monitored=true` yet effectively unmonitored. CPU arm unaffected. Found while profiling `05` Pass 3 (v0.3.1 archive). | `crates/sysmon` (PDH probe); `03 §5` (throttle contract) | Not a 0.3.1 item (no new subsystems — D8). Future arc: NVML-based probe or per-`engtype` counter audit on Vulkan workloads. | open — owner: maintainer (future arc). Status 2026-11-09: still live at `9c45ae8` — PDH probe unchanged (`crates/sysmon/src/gpu.rs:99`, crate untouched since 0.2.1 #46, no NVML in history), sidecar still ships Windows x64 Vulkan llama.cpp (`crates/inference/src/download.rs:4`), GPU throttle arm still consumed (`crates/kernel/src/throttle.rs:89`). Gap close (2026-11-09): re-measured and refined — the sidecar's Vulkan work is filed under `engtype_3d` alone (max 25.5 %), `compute 0/1` read 0 % for that pid, and the PDH sum peaked at 37.6 % against `nvidia-smi` 96 % (≈2.6× under-report), so `gpu_enter_pct = 90` is unreachable during real vision inference. NVML was proved usable on this box without bundling anything (`nvmlInit_v2` rc 0, `nvmlDeviceGetHandleByIndex_v2` rc 0, `nvmlDeviceGetUtilizationRates` rc 0 → 12 % / 7 %). Options and the measurement are in `07` "Maintainer decisions"; no implementation on this branch. |
| 29 | P2 | **Density is a Settings choice with no key (found writing the P2/P7 kickoffs).** `UI_REFERENCE §8` says the `compact` density token is "a choice in Settings", but the `03 §8` settings v2 table has no density key and the ceiling of 25 UI keys is closed, so P7 has nothing to bind the control to. | `UI_REFERENCE §8`; `03 §8`; `07` "Maintainer decisions" (density) | Maintainer picks one: add a density key as a 26th UI key (breaking the ceiling), treat density as an `advanced.toml` value P7 shows read-only under Advanced, or drop the user-facing choice and keep `comfortable` fixed. | open — owner: maintainer. Status 2026-11-09: still open — `specs/UI_REFERENCE.md:396` still promises "`compact` is a choice in Settings", `03 §8` still carries no density row (a grep for "density" in `specs/03_MASTER_PRODUCTION_SPEC.md` finds only the unrelated `focus_min_density`), P10 added no control (archive #142), and `07`'s "Maintainer decisions" section records that the density gap stays open and unchanged. |
| 30 | P3 | **`03 §4` does not describe the as-built v13 baseline.** Ten differences, all verified by grep against the dump: `ocr_text` / `ocr_text_fts` still declared though v3 dropped them; `frames.image_purged` missing; `frames.session_id` shown as an `ALTER` instead of a column; `text_spans.line_index` missing; `embeddings` UNIQUE(frame_id, chunk_index) missing; `frame_text_raw_fts` and its three triggers only in prose; `report_runs` / `report_deliveries` / `report_files` and their four indexes absent; `idx_jobs_frame_kind_state`; `idx_frames_image_retention`; the `jobs.kind` comment still lists `embed_image`. | `03 §4`; `crates/store/src/schema.rs`; `crates/store/tests/p3_schema_parity.rs` | The baseline was cut from the as-built dump, so code and behaviour are correct and the twenty parity checks pass. P3 added a parity test that pins every section 4 declaration against `BASELINE_SQL` plus these documented deltas, so drift now fails a test instead of going unnoticed. §4 still needs one documentation pass to restore the omitted DDL; recorded rather than silently edited, because the spec is the contract other phases read. | open — owner: maintainer (the `03 §4` documentation pass). Status 2026-11-09: still open, every listed difference intact — `ocr_text`/`ocr_text_fts` declared at `specs/03_MASTER_PRODUCTION_SPEC.md:233-241`, no `image_purged` and no `idx_frames_image_retention`, `session_id` still an `ALTER` (`:359`), no `line_index`, no `UNIQUE(frame_id, chunk_index)`, no `frame_text_raw_fts`, no report DDL or indexes, no `idx_jobs_frame_kind_state`; the drift is test-pinned by `crates/store/tests/p3_schema_parity.rs` and named in `crates/store/src/schema.rs:44-47`. |
| 32 | P3 | **The rebuild carry set is wider than the kickoff list.** `text_spans`, `vision_analysis`, `tags` / `frame_tags` and `report_deliveries` are carried, because dropping them would delete OCR span geometry, paid vision output, user tags and pending report deliveries. The kickoff's list did not name them. | `crates/rebuild/src/lib.rs` `CARRY_TABLES` | Maintainer confirms the wider set, or names the tables to drop. The copy is generic, so a table move is one line and no data path changes. | open — owner: maintainer. Status 2026-11-09: still open — `CARRY_TABLES` still carries all thirteen tables, the five unnamed ones included (`crates/rebuild/src/lib.rs:59-73`), and `07`'s "Maintainer decisions" section still lists the carry set as an open P3 outcome question for the maintainer. |
| 33 | P3 | **Three `03 §8` defaults disagree with the as-built code,** and P3 kept the code value because behaviour preservation is the stronger rule: `storage.max_width` table 1280 vs code 0 (native, no downscale), `storage.retention_days` table "0 = keep" vs code 30, `text.chrome_suppress_min_seen` table 12 vs code 4 (the code comment records a deliberate audit lowering). | `03 §8`; `crates/traits/src/ipc.rs` | Maintainer decides per row: correct the table to the code (recommended for all three, since each code value is documented as deliberate) or change the code, which changes a user-visible default. | open — owner: maintainer. Status 2026-11-09: still open and unchanged — `03 §8` still reads `1280` (`:1832`), `0` = keep (`:1833`) and `12` (`:1836`) against code defaults `0` (`crates/traits/src/ipc.rs:640`), `30` (`:644`) and `4` (`crates/traits/src/advanced.rs:321`); `07`'s "Maintainer decisions" section still carries it. 2026-12-07 (`06` #166, PR #189): the retention part is resolved by the new `storage.retention_days` row in `03 §8` (A166); the `max_width` part stays open (A166 decision c). |
| 42 | P5 | **The `03 §4` `jobs.kind` comment is stale after the additive registry edit.** The DDL prose lists only `'embed_text' \| 'vision_tag'` (and notes no CHECK), while the phase legitimately persists four more `graph_*` tokens. The code and `crates/traits/src/jobs.rs` are correct; only the schema prose is behind. | `03 §4` `jobs` table comment; `crates/store/src/schema.rs`; `crates/traits/src/jobs.rs` | P5 does not own the DDL prose (only P3 edits `03 §4`). **Open doc gap**: a later spec-documentation pass should add the four tokens to the comment (and P6's own token beside them). Also flagged for P6 in `07`: `claim_kinds` is a fixed `[JobKind; 6]` array, so P6 must extend it as well as the three registry sites named in its kickoff. | fixed in the 0.4.6 stabilisation run, comment only: both copies now list all eight tokens (`embed_text`, `vision_tag`, `graph_extract`, `graph_normalize`, `graph_cluster`, `graph_backfill`, `session_embed`, `insight_generate`) and name `JobKind` (`crates/traits/src/jobs.rs`) as the source of truth; no SQL token, column, constraint, index, default or Rust type changed; `crates/store/tests/p3_schema_parity.rs` still passes (2 passed, 0 failed, run by the lead) and the full gate was green. History: open as a prose gap on 2026-11-09, when `specs/03_MASTER_PRODUCTION_SPEC.md:382` still listed just `'embed_text' \| 'vision_tag'` while `JobKind` already had eight variants (`crates/traits/src/jobs.rs:16-36`) and `claim_kinds` had already become `[JobKind; 8]` (`crates/kernel/src/worker_pool.rs:259`). |
| 64 | P7 | **The kickoff's destructive Data actions do not all exist.** `P7.md` requires "data export and history deletion in Data" behind a confirm dialog; `export_data` exists, but a grep of `src-tauri/src` for `delete_history\|wipe\|purge_history\|clear_history` returns nothing, so history deletion would need a new IPC command (`crates/`/`src-tauri/`, outside P7). | `docs/kickoffs/P7.md` stop conditions; `src-tauri/src/lib.rs` command registry; `ui/src/lib/ipc/commands.ts` | **Maintainer 2026-11-05: export only.** Data ships the confirmed export plus the two storage rows; history deletion is recorded as needing a command (owner: maintainer) — no stub, no disabled button. | deferred — owner: maintainer (the missing command). Status 2026-11-09: still deferred — Settings · Data renders only the export row (`ui/src/routes/settings/Data.tsx:62`), the registry holds `export_data` and no delete/purge command (`src-tauri/src/lib.rs:1763`), and a grep of `src-tauri`, `crates` and `ui/src` for `delete_history` finds nothing. |
| 96 | P8 | **`insight_evidence` cannot reference a report.** `03 §7j.2` allows `kind='report'` with "`ref_id` is the referenced row's id", but `insight_evidence.ref_id` is `INTEGER` while `report_runs.run_id` is a `TEXT` UUID — so `open_loop`'s "an open question from a weekly synthesis" has no legal evidence id. | `03 §4` (`insight_evidence`, and no `report_runs` DDL at all); `crates/store/src/schema.rs:348,413-414`; `03 §7j.1`/`§7j.2` | **Maintainer 2026-11-06: defer the source, do not change the schema.** `open_loop` derives from unresolved marks and abandoned threads; `EvidenceKind::Report` stays in the enum (the DDL `CHECK` lists it) but no generator emits it. A first-class report reference needs a `03 §4` amendment (owner: maintainer). | deferred — owner: maintainer (the `03 §4` amendment). Status 2026-11-09: still deferred — `ref_id` is still `INTEGER NOT NULL` (`specs/03_MASTER_PRODUCTION_SPEC.md:496`, `crates/store/src/schema.rs:349`) against `report_runs.run_id TEXT PRIMARY KEY NOT NULL` (`crates/store/src/schema.rs:416`), and `'report'` is still in the kind CHECK (`:495`). |
| 115 | P9 acceptance (ergonomic, deferred) | **The split dialog's confirm button sits after every member row in tab order.** The dialog is 217 member checkboxes followed by `Cancel`/`Split N sessions` inside a focus trap, so reaching the confirm from the first row needs 217 Tabs forward; Shift+Tab twice wraps backwards from the first row to the footer. The dialog is operable — the walk completed it both ways — but the forward path is unusable on a large thread. | `ui/src/components/intelligence/threadOverrides.tsx` (`SplitThreadDialog`); `ui/src/components/primitives/Dialog.tsx:17` (the trap's focusable selector) | **Deferred to P10.** A fix is either a roving tabindex over the row list — a list pattern `UI_REFERENCE §2` does not define, and the reason `RadioGroup`/`Segmented` own their own roving behaviour — or moving the actions above the list, which changes the dialog's visual order everywhere it is used. That is a pattern decision, not an acceptance fix; the mitigation used in the walk (Shift+Tab from the first row) is recorded in `05`. | deferred — owner: none recorded (P10 shipped without it). Status 2026-11-09: still deferred and unchanged — `SplitThreadDialog` still passes its `actions` footer after the member list (`ui/src/components/intelligence/threadOverrides.tsx:296-320`) and the list carries no roving tabindex (no `tabIndex`/roving code in the file). |
| 116 | P9 acceptance (cross-phase, owner: P6) | **A turn whose provider never answers stays open indefinitely.** With inference attached but no answer weights present, `answer_provider()` returns `Some`, so the turn is created, planned and streamed — and the stream then emits nothing: no token, no `citations`, no `done`, and no `error`. The UI renders `Reading…` with a working `Stop answering`; `Stop` produces the documented failed state (`1 turn has no answer yet` + `No answer was recorded for this turn.` + `Retry`). Nothing in the delta protocol lets the UI tell "slow" from "dead": `AnswerDelta` has no timeout and the relay ends silently when the channel closes. | `ui/src/lib/ipc/useAskConversation.ts:93-124`; `crates/kernel/src/ask.rs:111-140`; `src-tauri/src/lib.rs:597-608` (`relay_answer_deltas`); observed live in `05` | **Not fixed here; recorded with the phase that owns the stream.** The UI already treats a stream that closes without `done` as unfinished and the persisted row (`answer IS NULL`) as the record, so the fix belongs upstream — an `error` delta when the provider cannot start generating, or a first-token deadline — and the existing `case "error"` plus the failed-turn rendering handle it with no UI change. | open — owner: P6 / ask stream. Status 2026-11-09: open, partly addressed — terminal-error paths now exist (`crates/inference/src/answer.rs:281-290` sends `AnswerDelta::Error` on any setup or stream failure, and `crates/kernel/src/ask.rs:543-566` sends one when the provider returns `Err` without streaming), but no first-token deadline exists (`crates/kernel/src/ask.rs:636` is still the only timeout, a 250 ms cancel grace). status unverified: the live "no answer weights" stall was not re-observed. Status 2026-11-10: **blocked on a spec decision** (`0.4.6` stabilisation run, item 2). The surviving non-terminal path is confirmed at this base: the forwarder's whole wait is a two-arm `select!` on consumer-closed and `prx.recv()` with no elapsed-time arm (`crates/kernel/src/ask.rs:466-476`), and with no answer weights `AnswerSidecar::ensure_spec` enters the unbounded first-use download (`crates/inference/src/answer.rs:94-113`), so nothing terminal is ever emitted; the 30 s connect and per-chunk idle timeouts apply only after the streaming request starts (`crates/inference/src/client.rs:32-33`, `:305-326`). A provider that returns `Ok` after zero deltas would today synthesize `Citations` + `Done` and persist an empty answer (`crates/kernel/src/ask.rs:543-616`), unreachable only because the sole production provider always sends a terminal delta first. No code changed, because the closure needs a bound the specs never give (`03 §7i` defines no turn deadline; `03 §8` forbids a hardcoded threshold and the Settings key set is a closed 26-key ceiling). The question that blocks it, with the three sub-decisions and the threshold's required home, is logged in `specs/07_KNOWN_GAPS.md` under `06` #116. |
| 137 | P10 | **`Expander` has live importers, contrary to the kickoff.** The kickoff deletes it because "P7 has replaced it, and nothing else imports `Expander` today"; at this base `/ask` imports it (P9) and both dev gallery routes do, and `UI_REFERENCE §5`'s own `Expander` note names only the gallery — the note was true when P7 deleted the single-file `Settings.tsx`, and P9's Ask panel brought a third importer afterwards. Deleting it breaks `/ask`, `/kitchen` and `/kitchen/primitives`, none of which is a P10 path. | `docs/kickoffs/P10.md` "One primitives-path deletion"; `specs/UI_REFERENCE.md:322`; `ui/src/routes/Ask.tsx:45,582,696`; `ui/src/routes/Kitchen.tsx:20,306,322`; `ui/src/routes/KitchenPrimitives.tsx:24,152,161,232`; `ui/src/components/primitives/index.ts:13` | **Kept, not deleted** — the kickoff's own fallback applies ("If a screen still imports it after your refont, keep it and record why in `specs/07_KNOWN_GAPS.md`"). Nothing in `ui/src/components/primitives` is touched, the barrel line stays, and `Ask.tsx`/`Kitchen*` are not edited. The removal belongs to the phase that removes Ask's last use; recorded with that owner in `07` P10 (deferrals). | deferred — owner: the phase that removes Ask's last use. Status 2026-11-09: still deferred — `Expander` is unchanged and still imported by the three named files (`ui/src/components/primitives/Expander.tsx:41`, barrel `ui/src/components/primitives/index.ts:13`, `ui/src/routes/Ask.tsx:46`, `ui/src/routes/Kitchen.tsx:20`, `ui/src/routes/KitchenPrimitives.tsx:24`). **2026-11-10 (0.4.6 stabilisation, item 6): recorded as unremovable at this base, no code changed.** `Expander` has four live references: it is re-exported by the primitives barrel (`ui/src/components/primitives/index.ts:13`), used twice by the Ask scope panel (`ui/src/routes/Ask.tsx:46,593-707`), once by the dev gallery (`ui/src/routes/Kitchen.tsx:20,306-322`) and three times by the gallery specimens (`ui/src/routes/KitchenPrimitives.tsx:24,152-179,232-239`). `KitchenPrimitives` is not dead: `Kitchen.tsx:39` imports `KitchenGallery` from it, and the only dev route is `/kitchen` (`ui/src/app/router.tsx:84-86`). The kickoff's "nothing else imports it" premise was true when P7 deleted the single-file `Settings.tsx`, before P9's Ask panel landed. |
| 138 | P10 | **`ui/src/components/icons.tsx` has six unowned importers.** The kickoff deletes it "when it has no importers left". It has 19: 13 in P10 paths (4 routes, 5 domain components, 4 overlay files) and six that are not — `app/nav.ts` (P7's nav data), `shell/StatusRail.tsx` and `shell/useShellCommands.ts` (P7), `routes/Work.tsx`, `routes/Thread.tsx` and `routes/Insights.tsx` (P9). The v2 glyph set is a different module, `ui/src/components/primitives/icons/`, which the primitives import as `./icons`. | `docs/kickoffs/P10.md` "Delete dead components"; `specs/UI_REFERENCE.md:24`; `ui/src/app/nav.ts:24`; `ui/src/components/shell/StatusRail.tsx:15`; `ui/src/components/shell/useShellCommands.ts:30`; `ui/src/routes/Work.tsx:48`; `ui/src/routes/Thread.tsx:44`; `ui/src/routes/Insights.tsx:44` | **Kept whole; no half-migration.** The importer-free condition is false, and converting only the 13 owned call sites would leave the file half-alive (and the `nav.ts` glyph imports are P7's data). Nothing in it is edited; the file and its importers are recorded with the owner of the conversion in `07` P10 (deferrals). | deferred — owner: the owner of the glyph conversion. Status 2026-11-09: still deferred — `ui/src/components/icons.tsx` is present (12 importing files) and the six unowned importers are still live: `ui/src/app/nav.ts:24`, `ui/src/components/shell/StatusRail.tsx:15` and `useShellCommands.ts:30` (both via `"../icons"`), `ui/src/routes/Work.tsx:48`, `Thread.tsx:44`, `Insights.tsx:44`; the v2 set is still a separate module at `ui/src/components/primitives/icons/index.tsx`. **2026-11-10 (0.4.6 stabilisation, item 6): recorded as unremovable at this base, no code changed.** `ui/src/components/icons` has 27 importing files: the primitives barrel consumers (`Badge`, `Button`, `Checkbox`, `Chip`, `Combobox`, `Dialog`, `ErrorState`, `Expander`, `ListRow`, `Select`, `Sheet`, `Slider`, `Spinner`, `Table`, `Toast`), the shell and nav (`app/nav.ts:24`, and the shell files the row already lists), the overlay set (`FlowOverlay.tsx:16`, `MarkToast.tsx:14`, `OverlayAsk.tsx:4`, `WhereWasIStrip.tsx:10`) and the routes `Deck`, `Insights`, `Moment`, `Recall`, `Session`, `Thread`, `Work`. It is not the v2 glyph module; that is `ui/src/components/primitives/icons/`. |
| 143 | P10 | **The `get_insights` removal is assigned to P10 by P9 but needs files the kickoff forbids.** P9's #112 left the command, the `insights_summary` aggregate, the IPC type and its two store tests alive because `routes/Deck.tsx` still reads them for its enrichment line, and named P10 as one owner of the removal. Removing them means editing `src-tauri/src/lib.rs`, `crates/traits/src/contracts.rs`, `crates/store/src/lib.rs` and two store tests — and the kickoff lists "`crates/` (P5, P6, P8)" as not P10's, with a stop condition for exactly that. | `06` #112; `docs/kickoffs/P9.md:164-169`; `ui/src/routes/Deck.tsx:29,72`; `src-tauri/src/lib.rs` (command registry); `docs/kickoffs/P10.md` "You own these paths", "Not yours", Stop conditions | **Recorded as a gap, not as work.** Deck's refont keeps the enrichment line on the same read (`useInsights(today, TODAY_BUCKETS)`), so the call stays live and nothing is left half-migrated; the removal, carrying the trait default, the store impl and its two tests, belongs to the next backend phase. No stub, no disabled control, no dead code introduced. | deferred — owner: next backend phase. Status 2026-11-09: still deferred — `get_insights` is still a registered command (`src-tauri/src/lib.rs:1175`, `:1738`), still exposed (`ui/src/lib/ipc/commands.ts:215`) and still read by Deck for its enrichment line (`ui/src/routes/Deck.tsx:72,104-105`). **2026-11-10 (0.4.6 stabilisation, item 5): recorded as unremovable at this base, no code changed.** The removal condition (no live importer) is false: `getInsights` is the only caller of the IPC wrapper (`ui/src/lib/ipc/commands.ts:211-215`), the `useInsights` query wraps it (`ui/src/lib/ipc/queries.ts:303-311`), and `routes/Deck.tsx:29,72` reads it on mount for its enrichment line. The `insights_summary` aggregate and its two store tests therefore still have a live consumer, so deleting the command, the contract type or the aggregate would break the Deck. The P10 ownership dispute is unchanged and the row stays open for whoever owns all four paths. |
| 149 | P10 | **`§4`'s Settings · Data empty cell names a string the product has never rendered.** The row reads `no saved reports → "Nothing saved yet" (the section still explains setup)`; the shipped arm is *"No reports yet. Choose dates to run a report or enable a daily or weekly schedule."* (`ui/src/components/domain/MemoryPanel.tsx:612`), and there is a second, unlisted arm — *"No reports for this filter."* (`:341`). The divergence is not P10's: the string arrived with the memory-reports feature in `be36f61` (#122), while the `§4` row was written fresh for 0.4.5 in `e27f42c` (#150), so the contract was authored against copy that was already different. | `specs/UI_REFERENCE.md:238`; `ui/src/components/domain/MemoryPanel.tsx:341,612`; `git log -S` on both strings | **The premise holds and the contract is the side that is wrong, but the fix is a copy decision, not a refont.** P10 restyles the panel and does not rewrite user-facing copy: the implemented strings stay, the matrix cell in `05` quotes what actually renders and names the `§4` string it does not match, and adopting "Nothing saved yet" (or changing `§4` to match the shipped copy) is the maintainer's call. Recorded here so the matrix cannot be read as proof that the contract's string exists. | open — owner: maintainer (copy decision). Status 2026-11-09: still open — `specs/UI_REFERENCE.md:238` still carries the `"Nothing saved yet"` cell while the two shipped arms are unchanged (`ui/src/components/domain/MemoryPanel.tsx:612` and `:341`). |

## Added by the 2026-11-09 gap close (off-arc)

| # | Priority | Issue | Source (spec §, file:line) | Fix | Status |
|---|---|---|---|---|---|
| 150 | P1 | **The shipped 0.4.5 build panics on launch most attempts, before the window is usable.** stderr: `state() called before manage() for screensearch_lib::update::UpdaterState`, exit `3221226505` (`0xC0000409`, WER `BEX64`), observed on 2026-11-07 and 2026-11-09. The webview mounts before the setup hook finishes. **Source correction, 2026-11-10:** `get_update_status` already takes `AppHandle` (`src-tauri/src/update.rs:199`); its `current_status` calls `app.state::<UpdaterState>()` (`:72`), which panics. The earlier row incorrectly attributed the panic to `State<T>` argument extraction; that extraction returns an invoke error (`tauri-2.11.3/src/state.rs:60-68`). | `ui/src/lib/ipc/queries.ts` (`getUpdateStatus` on mount); `src-tauri/src/update.rs:71-77,197-201`; Tauri `src/app.rs:2521-2532` creates config windows before calling the app setup hook. | **First fix shape implemented:** manage the plain `UpdaterState` on the Tauri builder, before any webview exists. The alternative would change `current_status` to `try_state`, not change the command signature. No retry loop. | **Fixed and verified locally, not shipped.** `manage_pre_window_state` is the single registration site and `run()` uses it before `build()`. The integration regression fails with the original panic under the old ordering and passes after. Twenty consecutive isolated cold dev launches passed with zero panics and zero early exits, including ten seconds of observation after readiness per launch. The pre-fix dev control also passed 8/8, so the live dev series alone does not discriminate; the failing-first regression does. Raw evidence and full gate output: `05`, 2026-11-10 item 1. |

## Current arc

Branch `feat/system-memory-relief` (PR #175) carries the memory-relief work recorded in `05`/`08`;
these rows are its review findings.

| # | Priority | Issue | Source (spec §, file:line) | Fix | Status |
|---|---|---|---|---|---|
| 151 | P2 | **A cancelled first embed can start a second ONNX load beside the first and lose both.** `acquire()` took `load_gate.lock().await` in the caller's own future and then awaited `spawn_blocking(M::load)`. Dropping that future — a cancelled embed, a lost race, a shutting-down task — released the borrowed guard immediately, while `spawn_blocking` keeps running for its awaiting caller, so the load continued allocating with the gate free. The next embed then found the slot empty, passed the sweep's strong-count test (nothing resident to protect) and started a second `M::load`; the first model was never published, so its allocation was made and discarded without serving an embed. Found in review of PR #175 on commit `959b008` (comment `4518433333`). Distinct from #150: the launch panic is a different failure and is not fixed here. | `crates/embeddings/src/lib.rs` (`LazyEmbedder::acquire`); `03 §5` lazy-holder contract; `05`/`08` PR #175 review pass | The flight guard is owned by the load instead of by the awaiting caller: the gate is taken by value and moved into the blocking closure with the slot and the idle clock, which load, publish and last-use stamp the session before releasing it, and the waiting caller only awaits the join. Cancelling an embed therefore cannot release the flight before `M::load` and publication are complete, and the next embed reuses the published session. `03 §5` states the rule; the proof test is `cancelled_cold_load_publishes_one_session`. | resolved — review-fix pass on PR #175. Fail side (`artifact://422`) 2 loads against 1 (`left 2 / right 1`) with the gate neutered; pass side focused 1 passed / 0 failed / 11 filtered (`artifact://424`), affected module 10 passed / 0 failed / 2 ignored, ignored real-model tests 2 passed / 0 failed / 10 filtered (`artifact://428`); full ordered gate (`artifact://429`, tail `artifact://432`, log `Temp/ss-pr175-review-gate.log`) `ui_ci`, `ui_lint`, `ui_build`, `stage_mcp`, `cargo_fmt`, `cargo_clippy`, `cargo_build`, `cargo_test`, `bindings_diff` all `EXIT=0`, verified workspace aggregate `{"suites":86,"passed":1652,"failed":0,"ignored":17}`, `git diff --check` exit 0. The fix landed as `63e22f1` on `feat/system-memory-relief`; the automated re-review of that exact head completed with no findings (issue-comment summary `6752419125`, `has_any_findings=false`, `has_unresolved_findings=false`), and the original inline finding `4518433333` stays resolved. No REST review was requested for a later head, so no bot review of the next commit is claimed. |
| 152 | P4 | **A `sysmon` test justified its inconsistent input with a syscall split that does not exist.** `status_clamps_inconsistent_counter_snapshots` said the two commit counters are separate snapshots, so a pagefile shrink between them could leave the charge above the limit. Both `CommitTotal` and `CommitLimit` come from one `GetPerformanceInfo` call, so that rationale was wrong even though the assertion it guards is right. Found by review of PR #175 head `63e22f1`. | `crates/sysmon/src/mem.rs:203-205`; `03 §5` throttle contract; `05`/`08` PR #175 follow-up | **Documentation only.** State that the deliberately inconsistent input is normalized defensively, with the single-snapshot fact named; no assertion, code path, threshold or behaviour changes. No test is added for source wording — a comment carries no behaviour to fail without, so none would be honest. | resolved — comment wording corrected, no code change. Focused results, parent-observed: `failed_load_releases_the_gate_for_a_retry` 1 passed / 0 failed / 11 filtered and `sysmon mem::tests::host_reports_a_plausible_memory_reading` 1 passed / 0 failed / 17 filtered. Advisory gate (`artifact://471`, log `Temp/ss-pr175-advisory-gate.log`): `sysmon_module EXIT=0` (`ok. 18 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out`, doctests 0), `cargo_fmt`, `cargo_clippy`, `cargo_build`, `cargo_test`, `bindings_diff` and `diff_check` all `EXIT=0`, computed workspace aggregate `{"suites":86,"passed":1652,"failed":0,"ignored":17}`. The full UI gate was not rerun: this pass changes no UI, Node or dependency file. No SHA is cited — the commit is the parent's next step. |

## Added by the 2026-11-21 off-arc (dev-only `evalfixture` personas/export)

| # | Priority | Issue | Source (spec §, file:line) | Fix | Status |
|---|---|---|---|---|---|
| 153 | — | **The off-arc brief's persona environment asked for "all three OS flavours", contradicting the product's Windows-only hard rule.** A fixture simulating macOS/Linux desktop captures for a Windows-only capture app would encode an impossible environment. | Session task brief TASK 1.1/1.2 (not in `specs/`); `CLAUDE.md` hard rule "Windows-only by design"; maintainer in-session correction 2026-11-21 | **Resolved with the maintainer's instruction: personas are Windows-only.** The OS axis was removed from the persona schema and renderer and all definitions were converted to Windows apps, paths and chrome; `os` is always `windows` in the persisted identity and JSON export. The all-three-OS coverage line is dropped; recorded in `07` (same date). No code outside the dev-only crate changed. | resolved — dev-only crate; no shipping impact |

## Added by the 2026-12-06 reliability arc (`docs/kickoffs/RELIABILITY-2026-12.md`)

Rows 154 and 155 were implemented and merged (U0 #184, U1 #185). Rows 156–168 were written for a maintainer
decision. **On 2026-12-06 the maintainer approved all of them with the recommended option in each
A-block ("all approved"), and stated that the `0.0.0.0` API bind (#167) is intended.**
They are implemented on one branch, `feat/reliability-arc-2` (PR #189); the maintainer ruled on
the STOP items on 2026-12-07 (all recommended options), named in each row's Status and in the
dated `05` entry; U7 adds row #169. Evidence for the
F-numbers is the 2026-12-06 step 1 entry in `05` (production DB copy, Event Viewer). Line anchors
in rows 157–168 and A157–A166 are for `main@1335a5a`, before U0 and U1 merged.

| # | Priority | Issue | Source (spec §, file:line) | Fix | Status |
|---|---|---|---|---|---|
| 154 | P3 | **U0 bundles one behaviour change into an observability patch: the idle insight timer enqueues one pass per idle episode instead of one full pass every 30 s tick while idle.** Before: with `TICK` 30 s and `IDLE_MS` 300 000 (`crates/kernel/src/insights.rs:75`, `:81`) a replace-all `insight_generate` pass was enqueued after each previous one finished for as long as the machine stayed idle (production DB: 9,935 `insight_generate` jobs done). After: a `TickState` flag (in memory only, so a restart starts a new episode) allows one enqueue per idle stretch; the on-demand path is untouched. **Review follow-up (PR #184, Codex P2):** a pass taken while graph backfill, extraction, clustering, normalization or the session-vector backlog was still catching up would leave insights stale for the rest of the episode, so the episode is re-armed once when that catch-up drains (upstream quiet on 2 consecutive ticks, which covers the gap before the graph scheduler queues its cluster pass). A pass taken with upstream quiet still spends the episode. | `03 §7j.3` (`specs/03_MASTER_PRODUCTION_SPEC.md:1720-1725`: generation runs "on demand and on idle only, under the existing scheduler and pressure throttle") is silent on frequency, so this narrows unspecified behaviour rather than contradicting the spec; patch `0001-silent-failure-observability.patch`, `insights.rs` `tick()` | **Maintainer decision (2026-12-06): apply the patch as-is and record the frequency change here for review.** If accepted, add one sentence to `03 §7j.3`: "The idle trigger enqueues one pass per idle episode, plus one refresh if graph or session-vector enrichment was still catching up at that pass and has since drained; a new episode starts when input resumes." If rejected, revert the `tick()` hunk; the rest of U0 is independent of it. | merged in #184 (2026-12-06), so the per-episode behaviour ships; **accepted by the maintainer 2026-12-06**; the `03 §7j.3` sentence is added on `feat/reliability-arc-2` (`a4f113b`), PR #189 — **resolved** |
| 155 | P2 | **U1: an unclean end leaves no trace, and spec 03 is silent on every piece of crash tracing.** There was no panic hook (the release build has no console, `src-tauri/src/main.rs:2`, so a panic message went nowhere), no unclean-exit detection, no log retention (`rolling::daily` without `max_log_files`), the sidecar log was truncated on every spawn including the respawn right after a crash (`crates/inference/src/process.rs` `open_inheritable_log`), and the child's exit code was read only to compare with `STILL_ACTIVE`. Production evidence (`05`, 2026-12-06): 21 starts in 9 log days; the 7 unexplained log ends were Windows power-offs or restarts (System 1074), which only an outside source could show. | `03 §9` (said only "daily-rotating file"), `§6` lifecycle item 4; `CLAUDE.md` "Spec silent → STOP, ask" | **Maintainer decision (2026-12-06): U1 approved; the PR adds the normative text.** `03 §9` "Crash tracing" (14-file retention, panic hook with backtrace plus synchronous `logs/panic.log`, run marker with `system restarted since` / `same boot` cause, flush on clean exit) and `03 §6` item 4 "Diagnostics" (exit code on every observed exit, `llama-server.prev.log`). Implemented on `fix/crash-trace`. | resolved — merged in #185 (2026-12-06) |
| 156 | P3 | **Release backtraces carry no symbols.** `[profile.release]` sets `strip = true` (`Cargo.toml:167-170`), so the U1 panic hook's backtrace in a shipped build shows addresses only. | `Cargo.toml:167-170`; `03 §9` (amended, #155) | Proposal, not implemented: `debug = "line-tables-only"` plus `strip = "debuginfo"` keeps function names and file:line in backtraces for a modest binary-size increase; measure the NSIS installer size before and after. | implemented on `feat/reliability-arc-2`, PR #189 (`7548e41`), as a deviation from the proposed fix, ruled 2026-12-07. Measured first (`05`): on MSVC, function names in a backtrace come only from the PDB beside the exe; with the exe alone both today's profile and the proposed one (`debug = "line-tables-only"`, `strip = "debuginfo"`) give the panic location line only. Exe 59.2 MB either way; PDB 25.3 MB today, 112.4 MB proposed. The release profile is therefore **unchanged**. Instead the PDB is published and panics are symbolicated offline: a startup line and every panic record log a `module:` line (exe name, load base, PDB name, GUID+age); `release.yml` attaches `screensearch.pdb` to the release; `docs/TESTING.md` documents offline symbolication; `03 §9` amended. Not verified live: the id logged by a real `strip = true` release exe against `llvm-pdbutil dump --summary`. |
| 157 | P2 | **U2-retry: a FAILED scheduled report is never retried, so the day or week is lost (F4).** `03` defines no automatic retry for report generation; the only automatic retries in the spec are Telegram delivery's (`§8d`). The daily schedule cursor advances at enqueue (`src-tauri/src/memory.rs:965-972`) and nothing re-claims a finished FAILED run (`crates/store/src/memory.rs:180-186`). Weekly: `record_failed_weeks` (`memory_weekly.rs:307-338`) permanently merges every FAILED scheduled week into `memory.weekly.gaps`; that rule is the PR #140 decision recorded only in `specs/archive/07_KNOWN_GAPS.v0.4.2.md:16-26`, never in `03 §8e`. Production DB (2026-12-06, `05`): 2 of 5 runs FAILED; local days 12-02 and 12-03 have no report. | `03 §8c` `:2024-2028`, `:2035-2037`, `:2051-2053`; `03 §8d` `:2183-2185`; `03 §8e` `:2237-2238`, `:2329-2331`; `03 §7f.5` `:1183`; `02 §5f` `:226-228` | Amendment **A157** below: bounded automatic requeue of the same run for scheduled base runs, state in the run payload JSON (no DDL), weekly gap recorded only after retries are exhausted. Decisions R1–R5. The non-SPEC half of U2 (shutdown cancellation never persists FAILED) is implemented separately in PR #187 (`fix/memory-pipeline-visibility`). | implemented on `feat/reliability-arc-2`, PR #189 (`70db548`, `191a462`). Deviations and readings for review: the catch-up cap is read as "the run's window is among the 7 daily / 4 weekly most recent windows up to the schedule cursor" (DST-rounded; **confirm** the off-by-one); ownership is checked at due time only (a cancelled retry is never revived); a FAILED attempt with a pending retry still records skip receipts; runs that failed before the upgrade are not retried automatically; no UI line shows a pending retry; R5 deferred and PR #140 case (d) still open as approved (`07`). Not verified live (`05`). |
| 158 | P2 | **U3: `/v1/health` carries no health and every capture skip path is silent (F1, F13).** `HealthResponse` is `{version, uptime_secs, capturing}` and `capturing` is only "a controller handle exists" (`crates/kernel/src/lib.rs:958-961`). Lock, own-window and excluded-app skips are bare `continue`s (`crates/capture/src/lib.rs:350-370`); an empty frame pool and the diff gate return `Ok(None)` unlogged (`crates/capture/src/wgc.rs:199,203,258,266`). | `03 §7c:874`; `§7f.2:1148,1152`; `§7f.7:1312`; `§9:2393-2395`; `crates/api/src/routes.rs:27-42`; `crates/api/src/lib.rs:120-127,574` | Amendment **A158**: additive `HealthStatus` served from a ≤60 s in-memory heartbeat snapshot (never a live store query, since the store is one connection behind one mutex); a 60 s capture heartbeat line at info; closed `CaptureHealthState` and `CaptureSkipReason`; every skip path counted. No MCP tool, no IPC/UI change. | implemented on `feat/reliability-arc-2`, PR #189 (`dcecb1e`; ruling `e84350e`). Deviation, ruled 2026-12-07: `running` means a cycle within `max(60 s, 2 × the effective capture interval)` (event mode: `capture.event_fallback_interval_ms`; timer mode: `capture.interval_ms`), not a flat 60 s, which read `error` on a healthy machine with a long interval (`03 §7f.6`, `docs/API.md`). Readings: the heartbeat tick runs for the kernel's whole life and only its log line needs capture intent (trap 5); gate-skipped cycles count as answered; `db_bytes` excludes the WAL. Verified live in an isolated profile: `/v1/health` document and the heartbeat line (`05`). |
| 159 | P1 | **U4: capture never self-heals (F1).** Only `SourceShutdown` clears the slot and sets readiness `Error`, with no rebuild (`crates/kernel/src/lib.rs:1043-1075`); a panic inside the capture task skips that, so `is_capturing()` stays true (`:959-961`); the WGC worker has no topology handling and an empty pool returns `Ok(None)` forever (`crates/capture/src/wgc.rs:63-105,199,257-259`); the own-window gate skips every monitor (`crates/capture/src/lib.rs:358-361`). `07` #91 is blocked on reading `§7f.2` as forbidding any watchdog (`07:225-226`), but that text governs *reporting* inferred inactivity, not *recovering* a dead source. | `03 §7f.2:1150-1152`; `§3:68-72`; `§12:2462`; `07` #91 (`:206-243`); `UI_REFERENCE.md:234` | Amendment **A159**: clarify `§7f.2` (reporting ≠ recovery); new `§7k` capture supervisor (rebuild on shutdown, panic, topology change, or stall with positive evidence); `capture.stall_rebuild_secs` file-only 300; per-monitor own-window skip; `§3` per-cycle outcome reporting. Answers `07` #91 Q1–Q6. | implemented on `feat/reliability-arc-2`, PR #189 (`c5cce5c`; rulings `55195fb`, `22c9f0d`, `1b2ab6b`). Deviation, ruled 2026-12-07: stall trigger 4 runs only after a frame-pool liveness probe finds every captured monitor silent (a healthy static screen answers `no_frame` on WGC); new `file-only` key `capture.stall_rebuild_secs` (300; `0` disables; clamp 60..=3600). Also: `MonitorCycleOutcome::OwnWindow` added for the per-monitor own-window skip; frames from other monitors carry null window labels (UIA falls back to OCR). Open: the Deck Start/Stop button still follows readiness, not intent; a resolution change may rebuild twice (`07`). Not verified live (`05`). |
| 160 | P2 | **U5: PARTIAL is structurally guaranteed for every real day, and report passes are fragile (F3, F4).** (1) Sampling counts as truncation (`crates/kernel/src/reports.rs:381-385`). (2) A one-day window is capped by `weekly_top_k` (`:1486-1498`), and even uncapped, `daily_top_k=398` would need about 100 passes against `MAX_REPORT_PASSES` 64 (`:61`). (3) A blank map pass is dropped (`:476`) and a blank reduce pass pushes an empty summary node without marking the report truncated (`:525`), so content can vanish from an OK report. (4) Report passes send no reasoning control (`crates/inference/src/client.rs:297-303`) while both registry answer models reason (`MODEL_REGISTRY.md:29-30`) and reasoning shares the 2048-token reply budget (`src-tauri/src/lib.rs:56`). (5) No first-token bound beyond the client's 30 s, no run deadline. Weekly treats a PARTIAL daily as missing (`reports.rs:1303-1312`). Production: PARTIAL 189 sampled / 180 summarized in 57 passes, and 199 / 162 in 30 passes (454 s). | `03 §8b:1905-1920`; `§8c:1938-1941,1965-1969,2064-2067,2108-2109`; `§8:1748-1751,1816-1818`; `§8e:2239-2245`; `§7f.6:1259-1261,1277-1279`; `06` #116 | Amendment **A160**: define the coverage outcome (sampling is not loss); a single-period window is not capped by `weekly_top_k`; thin the sample to the pass budget before any model call; retry a blank pass once and never produce an empty reduce node; request reasoning off per pass; three new file-only keys (`reports.reply_budget` 2048, `reports.first_token_timeout_secs` 120, `reports.run_deadline_secs` 3600). Decisions T, D, F, B, C, K. | implemented on `feat/reliability-arc-2`, PR #189 (`f301568`, `2b00308`). Deviations, ruled 2026-12-07: (1) T1 fallback result — on build 12629 every per-request reasoning switch is ignored and a 4096-token reply is spent entirely on reasoning, so report passes send a closed, non-empty `<think>` assistant prefill when the loaded template contains `<think>` (probed from `GET /props`); `reports.reply_budget` stays 2048; (2) A160 wording amended to match the code: the first-data bound waits for the first SSE piece (headers do not count), and the run deadline is a signal distinct from shutdown cancellation that settles FAILED and is never requeued (`03 §8b`, `§8`). Banner copy as listed under the A-block header (**confirm**). Default-tier (Ministral) template not measured. Not verified live (`05`). |
| 161 | P2 | **U6: the vision budget cannot keep up and the throttle pauses the app's own vision batches (F8, F9).** The timer enqueues 20 frames per tick (about 480 a day) against 700–5,900 captured a day; idle drain is off by default (`crates/traits/src/advanced.rs:221-223`). On-demand vision (priority 10, `VISION_RANGE_CAP` 1000, `crates/kernel/src/lib.rs:651-655`) is claimed before `embed_text` (priority 0, `capture_loop.rs:204`); the code comment cites `03 §5` for that ordering, but `§5` only says "`embed_text` (priority normal)" (`03:579`) — the spec is silent, not overridden. Level 1 engages 10–13 s at a time during own batches (1,518 level changes in 9 days); level-2 relief is edge-triggered on any arm (`throttle.rs:236-238,301-315`), so CPU alone can unload the model mid-batch. `§8:1848` states the intent that the default does not throttle the app's own vision, but only the memory arm is tuned for it. | `03 §5:579-647`; `§8:1803-1807,1840,1843,1848`; `CLAUDE.md` "No real-time vision"; `crates/kernel/src/vision_scheduler.rs:96-221`; `crates/kernel/src/worker_pool.rs:268-336`; `crates/sysmon/src/lib.rs:59-80` | Amendment **A161**: named priority ladder (`embed_text` 20 > on-demand vision 10 > background 0); idle drain on and `vision_batch_size` 200 by default; CPU/GPU arms discount the app's own processes while memory arms stay whole-machine; relief only from the memory arm (when it caused level 2, or once per level-2 episode when it turns hot while level 2 holds), plus a 10-minute cooldown on background vision and summary claims after a relief. Idle and timer remain the only automatic triggers, so the no-real-time-vision rule holds. Decisions U6.a–f. | implemented on `feat/reliability-arc-2`, PR #189 (`7bf10aa`). Defaults now `enrich.vision_batch_size = 200`, `enrich.vision_idle_enabled = true`; ladder `PRIO_EMBED_TEXT = 20` > `PRIO_VISION_ONDEMAND = 10` > 0; the CPU arm discounts the app's own and the sidecar's CPU; relief only from the memory arm, once per level-2 episode, with a 10-minute cooldown when a model was released. Open: profiles whose `advanced.toml` was ever rewritten pin the old vision defaults (U6.f, no migration as approved; `07`). The idle drain ran live in an isolated profile; the throttle discount and relief cooldown are not verified live (`05`). |
| 162 | P3 | **U8: session summaries are only produced when a Session page is opened (D3), but three later contracts read them (F10).** `graph_normalize` always skips ("no recent session summaries", 67 times, 0 applied, `crates/kernel/src/graph_normalize.rs:93-98`), `session_vectors` stays empty, and the Ask session stage and `semantic_neighbour` insights have no input. Production DB: 44 sessions, 0 with a summary. | `03 §7e:1088-1097`; `§7h.2:1551-1555`; `§7i.2:1651-1653`; `§7j.1:1699`; `docs/0.4.0.md:253-256,297,335-337`; `02 §5d:172`; `src-tauri/src/lib.rs:113-163,400-420` | Amendment **A162**: amend D3 — an idle-gated, throttle-gated `session_summarize` job for frozen sessions without a summary, never while vision work is pending or running, enforced at claim time as well as at enqueue (one sidecar serves both lanes, `03:668-671`, so interleaving would swap models). API/MCP stay read-only. Decisions U8.a–e. | implemented on `feat/reliability-arc-2`, PR #189 (`d4c20d6`; merge fix `87c6bb1`). Deviation, accepted 2026-12-07: `session_summarize` is claimed only in a second claim step, under the pool claim lock, when no other kind is claimable; only that step reads the `vision_tag` pending/running count (`03 §5`, `§7e` amended in `7848ed4`). Open: an idle episode that starts with a summary backlog does not re-arm insights (trap 18, `07`). Not verified live (`05`). |
| 163 | P2 | **U9: thread clustering chains every session through a few hub entities (F11).** Any shared entity at confidence ≥ 0.7 within 30 days joins two sessions (`crates/graph/src/clustering.rs:251-263`) and nothing limits hubs; all 221 completion lines say `threads=1`. The kickoff's "`domain` alone does not seed" rule would change nothing: production capture stores `browser_url = None` (`crates/kernel/src/capture_loop.rs:160`), the only source of `domain` entities. Q5 (`05`, 2026-12-06): the top hub is a background-process executable `file` entity (31 of 44 sessions), then `ref` tokens `UTF-8` 22, `SHA-256` 12, `#1` 9. | `03 §7h.4:1576-1589`; `§7h.1:1534-1541`; `crates/graph/src/clustering.rs:68,153-189,233-339` | Amendment **A163**: document-frequency cap — an entity linked to more than `max(10, ⌊0.5 × N⌋)` sessions keeps its rows but seeds no edge, names no thread and enters no `cluster_key`. Pair with #164. Decisions U9.a–d. | implemented on `feat/reliability-arc-2`, PR #189 (`826252b`). Hub cap `max(10, 0.5 × sessions)` on strong document frequency. Deviation, accepted 2026-12-07: the fixture still forms one thread (single linkage over mid-frequency entities), so the ">1 thread on the fixture" check is not met; judged on a copy of the real database instead (threads 1 → 2, one still 37 of 39 sessions: single-linkage chaining, new `07` entry). **Confirm:** a rename that named a clusterer thread replaced by the re-plan is lost (`03 §7h.6`). |
| 164 | P2 | **U9 extraction: four rules produce the hubs and bogus entities behind #163.** (1) The ticket-key rule `ABC-123` (0.85) matches `UTF-8`, `SHA-256`, `GMT-5`, `GPT-6`, `GPT-62`. (2) The any-text absolute-path rule (0.95) accepts any extension, so an executable becomes a `file`. (3) The terminal working-directory rule splits on whitespace, so `C:\Program Files\…` becomes the repo `C:/Program`. (4) A qualified `#n` key carries no repository, so every "fix #1" is one entity. | `03 §7h.2:1543-1558`; rule table `docs/kickoffs/P5.md:70-84`; `crates/graph/src/extraction.rs:42,52-56,158-162,284-315,366-383,398-403,587-593,616-629` | Amendment **A164**: closed exclusion constants (non-ticket prefixes, non-artifact extensions), whole-span working-directory parsing, `#n` without repository scope at 0.60 (never seeds). Existing rows need a rebuild path: the queue is the only backfill checkpoint (`crates/store/src/graph.rs:1057`). | implemented on `feat/reliability-arc-2`, PR #189 (`826252b`; U9.c `3098166`, ruled 2026-12-07 as recommended; merge fix `304a1ab`). Rules-versioned rebuild (`graph.rules_version = 2`): deletes all `session_entities`, heuristic aliases, unaliased heuristic entities and **every** `graph_extract` row (the backfill cursor reads all states), and stores the old cursor in the internal KV row `graph.rebuild_target_frame_id` until re-extraction catches up. Real-DB copy: 1226 links, 825 heuristic entities, 3895 extract jobs deleted; 0 rows on the "bad rows" query afterwards; a second run deletes nothing. **Confirm:** a terminal title with no ` - ` is read whole as the directory. PR review follow-up `ddcc1f7`: tests that a dead target frame still ends the clustering pause. |
| 165 | P3 | **U10: UIA walks can block foreground apps for seconds (F12).** Walks of 2.5 s and 10.4 s were logged; the over-budget warning is sampled 1 in 64 with no app name (`crates/uia/src/worker.rs:81-82,179-190`); breaker state lives in memory only (`src-tauri/src/lib.rs:2817,2831-2834`) and opened 14 times. `§8:1792` says a 2× hard timeout guards a wedged worker, but it only bounds the capture loop's wait (`crates/uia/src/lib.rs:175,207-236`). `§8:1798` says `uia_text_enabled` hot-applies per frame, but the code applies it at startup (`src-tauri/src/lib.rs:2747-2748`). `07` #92 said to promote the breaker constants "only if real use shows the 3-bad-walks / 30-minute back-off is wrong"; this is that evidence. | `03 §8:1792,1798,1887-1895`; `07` #92 (`:104-106`); `crates/uia/src/breaker.rs:22-25,103-160` | Amendment **A165**: unsampled warn for every walk ≥ 1 s with the app name; escalating breaker (30 min × 4^(k−1), capped at 7 days, one-strike at 20× budget) persisted in internal KV `uia.breaker_state`; fix the two `§8` statements. Default stays `true` pending the kickoff §3 two-day trial with a stated pass mark. | implemented on `feat/reliability-arc-2`, PR #189 (`2f9a35f`, `8030ef5`; merge fix `b3761b1`). Escalating breaker persisted in `uia.breaker_state`; every walk ≥ 1 s logs one WARN. **Confirm:** a level-6 opening saturates (the 7 days of its own cooldown count as quiet time); `03 §8` says `capture.uia_text_enabled` is read at startup (spec corrected to the code). `capture.uia_text_enabled` stays `true`; the two-day UIA-off trial and the 48 h slow-walk comparison are maintainer runs. |
| 166 | P2 | **U11: storage is only partly bounded, and three spec statements contradict the code (F14, F15).** `§8:1833` says `retention_days` 0 = keep and other values prune frames; the code defaults to 30 and deletes images only (`crates/traits/src/ipc.rs:641-644`, `src-tauri/src/lib.rs:2442-2446`; `06` #33). `§5:603` and `§7h.7:1621` promise capture never waits on workers, yet everything shares one store connection behind one mutex (`crates/store/src/lib.rs:63-71`). `§4:216` still says JPEG. No size cap, no free-disk guard, no done-job pruning (production: about 127,000 `done` rows), no OCR timeout (`crates/ocr/src/lib.rs:83-101`). **Hazard:** pruning `done` jobs as the kickoff wrote it would move the graph rebuild's resume point (`MAX(frame_id) … kind='graph_extract'`, `crates/store/src/graph.rs:1024`) backwards and re-extract the whole history. | `03 §4:206,216,384`; `§5:603-604`; `§7h.7:1620-1622`; `§8:1832-1833`; `§12:2463`; `06` #33; `crates/kernel/src/capture_loop.rs:130-216` | Amendment **A166**: correct the retention row; file-only `storage.max_frames_gb` 100, `storage.min_free_gb` 5, `jobs.done_retention_days` 7, `capture.ocr_timeout_ms` 15000; done-job pruning that exempts the `graph_extract` checkpoint row; a read-only second connection; frame, OCR and `embed_text` writes in one transaction; background writer transactions bounded to `BACKGROUND_WRITE_HOLD_MS` (a reader does not stop graph writes from holding the single writer), with §5/§7h.7 reworded from "never wait" to a bounded wait. No schema change. Measure what fills the 2.39 GB first (`dbstat`). | implemented on `feat/reliability-arc-2`, PR #189 (`401f96b`, `e4f0fc4`, `2d12baa`, `970141f`, `83d3502`, `5a7f9c1`; rulings `2981901`; merge fix `5dbbf24`). Retention row and WebP corrected; `capture.ocr_timeout_ms` (15 s) with worker respawn; done-job pruning after `jobs.done_retention_days` (7); `storage.max_frames_gb` (100) cap and `storage.min_free_gb` (5) low-disk pause with 1 GiB hysteresis; a read-only reader connection; one capture transaction; `BACKGROUND_WRITE_HOLD_MS = 250`. Deviations: (1) every `graph_extract` row is exempt from pruning (Task 10d, trap 11), which keeps the backfill cursor and `done_extract` stable but leaves those rows unbounded (`07`); (2) ruled 2026-12-07: while low on disk the sweep degrades the oldest screenshots, text kept, until free space reaches `min_free_gb` + 1 GiB, then stops (the A-block named no stopping point); (3) ruled 2026-12-07: `03 §7e` and `§8c` also carry the bounded-wait wording; (4) ruled 2026-12-07, no code change: the thread plan is still one transaction, not staged; it stays under 250 ms up to roughly 45,000–50,000 sessions (97 ms at 20,000, 313 ms at 60,000) and the maintainer's database has 46 sessions (`07`). Not verified live: low-disk pause/degrade/resume, the frames cap, the OCR timeout, the backlog prune (`05`). |
| 167 | P1 | **F16: the installed app's local API listens on `0.0.0.0:43210`.** Confirmed on the production DB copy (2026-12-06): `api.enabled = true`, `api.bind_address = '0.0.0.0'`, `api.port = 43210`. The code default is loopback (`crates/api/src/lib.rs:52`; `src-tauri/src/local_api.rs:417-423`; `crates/kernel/src/settings.rs:223-224`) and every commit since #122 keeps it, so this value was written through Settings > Integrations (or by a pre-#122 dev build). The API is plain HTTP: any machine that can reach the port and holds the token can read the full history (`CLAUDE.md`, `03 §7c`). | `03 §7c:819-822`; `§8:1769` | **No spec or code change.** Maintainer decides whether the wildcard bind is intended; if not, set the bind address back to `127.0.0.1` in Settings > Integrations. If the port was ever reachable from another machine (LAN, VPN, a firewall rule allowing it), also rotate the API token, and any separate read credentials, since a token sent over plain HTTP must be treated as exposed. | closed: the `0.0.0.0` bind is intended (maintainer, 2026-12-06); no change |
| 168 | P2 | **Windows session end (sign-out, restart, power-off) ends the app without its clean shutdown (F2).** Step 1 (`05`, 2026-12-06): every unexplained production log end matches a System 1074 power-off followed by 6006. Nothing in `src-tauri` or `crates` handles `WM_QUERYENDSESSION`/`WM_ENDSESSION`, so `graceful_shutdown` never runs. Capture is not stopped; a running report run is left `running` and is only requeued at the next start (`crates/store/src/memory.rs:344-345`); a `sending` Telegram delivery becomes `unknown` on restart (`:346-351`), which then needs manual review; the non-blocking log writer can lose its tail. `03 §7d` "Quit is a clean shutdown" covers tray quit and window close only; session end is unspecified (`07`, same date). | `03 §7d:982-984`; `§8c:1943-1947`; `§6`; `src-tauri/src/lib.rs` (`graceful_shutdown`, run loop) | **Proposal:** treat `WM_ENDSESSION` (session really ending) as a quit: run the same graceful shutdown under a bounded budget, since Windows may terminate a process that is slow to return, then clear the U1 run marker. Optionally hold a `ShutdownBlockReasonCreate` reason only while a Telegram send is in flight. U1 (#155) already tells "system restarted since" from "same boot", so this row is about preserving state, not diagnosis. | implemented on `feat/reliability-arc-2`, PR #189 (`9934347`). The block reason is held only while a Telegram send is in flight (not skipped). The handler ends the process itself after the bounded shutdown (Restart Manager does not end it). Open: the 4 s budget is not measured; by static count the shutdown can exceed it (`07`). Sign-out, restart and Restart Manager close not verified live (`05`). |
| 169 | P3 | **U7: pin the llama.cpp build.** The sidecar is not pinned: `crates/inference/src/download.rs` takes the newest release asset, with `b11739` as the fixed fallback, so a measured behaviour (the build-9842 growth in #15, the prompt-cache growth on 12629) holds only for the build it was measured on. | `06` #15, `07` #72; `crates/inference/src/download.rs`; `05` 2026-12-07 U7 | Decisions, recommended option first: (1) pin: stay on newest-with-fallback; the growth on 12629 is a cache setting, fixed by `--cache-ram 0`, so a pin is not needed for it; revisit the pin separately. (2) flag: `--cache-ram 0` on the vision lane, capability-probed, no measured speed cost; the answer lane keeps the default. (3) how a pin would be updated later: a constant in `download.rs` reviewed per release, versus newest-with-fallback as today; no recommendation until (1) changes. (4) CUDA build: not measured; a second download path (NVIDIA-only asset) is new scope under the Rust-only ML runtime rules; no recommendation. | open — maintainer decision on the pin (1, 3, 4); not implemented. The flag (2) was decided 2026-12-07 and is implemented on `feat/reliability-arc-2`, PR #189 (`7848ed4`). |

### Proposed amendment texts A157–A166

Drafted 2026-12-06 from a read-only reading of `main@1335a5a` and the cited spec sections. Each
block gives the current governing text, the code that implements it today, the proposed normative
text, the decisions it needs (recommended option first), its contract impact and the verification
a PR would need. Line anchors in `src-tauri/src/memory.rs` move after
`fix/memory-pipeline-visibility` (U2, non-SPEC half). **Approved 2026-12-06:** the maintainer
accepted every block below with its recommended option. Where a block left a choice without a
recommendation, the implementation uses the default listed here and the PR names it for review:

- A160 banner copy: a PARTIAL note names the loss that occurred (unsummarized sampled frames, pass
  limit, blank pass, evidence no longer retained) instead of "uses sampled evidence".
- A165 `§8:1798`: the spec is corrected to match the code (`uia_text_enabled` is read at startup).
- #168 block reason: registered only while a Telegram send is in flight, and skipped if that cannot
  be observed without restructuring the send path.

The implementation (2026-12-07) adds four readings the PR also names for confirmation: the
A157 catch-up-cap off-by-one (7 daily / 4 weekly most recent windows up to the cursor); a terminal
title with no ` - ` is read whole as the directory (A164); a rename that named a clusterer thread
replaced by the re-plan is lost (A163/A164, `03 §7h.6`); a level-6 UIA breaker opening saturates
at 6 (A165).

Merging still needs separate maintainer approval.

#### A157: U2-retry (row #157): bounded automatic retry of failed scheduled reports

**1. Current governing text (verbatim)**

- `03:1943-1945` (§8c): "Shutdown stops enqueue, sets cancellation, joins the report worker before sidecar shutdown and preserves recoverable durable state."
- `03:2024-2027` (§8c): "- New runs: queued/null → running/null → finished/OK, PARTIAL, NO_DATA or FAILED; a missing prerequisite yields blocked/BLOCKED. Retry clears the failure and requeues the **same run** when no result exists. Saved results remain immutable: retry resumes pending/failed delivery without another generation. A failed vault write never discards a successful saved report."
- `03:2028`: "- Restart changes interrupted running generation to queued, preserving identity/config/window."
- `03:2035-2037`: "Run history expires after 90 days from last terminal update. Never prune queued/running/blocked runs or runs with active pending/sending/unknown/conflict delivery or failed delivery with nonnull next_attempt_at."
- `03:2051-2053`: "On restart process eligible missed windows oldest-first, at most seven daily windows; persist and expose older omitted gaps so later ticks do not silently catch them up or claim coverage. No duplicate finalized UTC window for the same schedule."
- `03:2004` (IPC): "`retry_memory_report(run_id) -> ReportRun`". This is the manual retry only.
- `03:2183-2185` (§8d, the only automatic-retry precedent): "Bound automatic retries to **three after the first attempt**, with delays 30 s, 120 s, 600 s; honor a larger valid Telegram `retry_after`."
- `03:2237-2238` (§8e): "- Uniqueness is `(schedule_id, window)`; retries reuse the run; Regenerate creates a linked revision, mirroring `§8c`."
- `03:2329-2331` (§8e): "- Restart catch-up processes missed weeks oldest-first, capped at the 4 most recent complete ISO weeks; older gaps stay visible and are never claimed as covered."
- `03:1183` (§7f.5): "Phase/outcome are current observations; filtered pagination is not a status-update feed and may change during execution. Clients re-list a window to discover transitions."
- `03:2347` (§8e non-goals): "No report generation, retry or delivery over HTTP/MCP". Automatic retry is local, so it is unaffected. The same holds for the `02 §5h` fence at `02:283`.
- `02:227-228` (§5f): "`03 §8c` freezes the approved activation, DST, retry/regenerate, provenance, retention, ownership and error rules". This is why the change needs a maintainer decision. `02:321` and `02:329-331` (§5i) repeat "retries reuse the run" and the 4-week catch-up cap.
- **Not in `03`:** "a failed scheduled week is a missed week". That rule is Nico's PR #140 decision, recorded only in archive `specs/archive/07_KNOWN_GAPS.v0.4.2.md:16-26`. Edge cases (a)–(d) listed there are still open.
- No settings key exists for report generation retry.

**2. Code that implements today's behaviour**

- Daily schedule: `src-tauri/src/memory.rs:917-982` (`schedule_due`). The cursor advances at enqueue (`:965-972`) and nothing ever re-queues a FAILED run.
- Outcome classification: `memory.rs:1899-1916` (`settle_generation_failure`). `MODEL_UNAVAILABLE` and `SOURCE_UNAVAILABLE` become BLOCKED; everything else becomes FAILED.
- `memory.rs:1918-1938` (`process_run`).
- Worker loop: `memory.rs:1950-2020`. Only `Queued` runs are claimed (`:1980`); `list_pending_report_runs` selects only queued/running/blocked runs or runs with pending deliveries (`crates/store/src/memory.rs:180-186`). A finished FAILED run is therefore never picked up again.
- Manual retry: `memory.rs:763-826`.
- Recovery at startup: `crates/store/src/memory.rs:344-345` (running → queued).
- Cancellation: shutdown sets cancel (`memory.rs:2028-2031`). `crates/kernel/src/report_service.rs:101-123` maps any error, cancellation included, to `GENERATION_FAILED` "failed or was cancelled". This is the "shutdown can persist FAILED" path, which is U2's non-SPEC part.
- Weekly: `src-tauri/src/memory_weekly.rs:292-305` (`schedule_due`) and `:307-338` (`record_failed_weeks`), which merges every `schedule_id`-set, non-revision FAILED run into `GAPS_KEY`. The type comment is at `crates/traits/src/memory.rs:229-232`.
- Delivery after a later success already works:
  - `file_delivery` replaces a skipped vault/index receipt with a new linked attempt (`memory.rs:1312-1328`).
  - Telegram eligibility is re-checked (`memory.rs:2183-2193`).
  - Telegram retry backoff precedent: `memory.rs:2044-2048` (`retry_delay` 30/120/600 s).
- Data: `ReportRun` (`crates/traits/src/memory.rs:140-168`); `report_runs` DDL (`crates/store/src/schema.rs:416-431`, payload is JSON). The schema version (15) is unchanged.

**3. Proposed normative text**

(a) `03 §8c`: insert a new bullet after `:2027`.

> - **Automatic retry (scheduled base runs).** A run with `schedule_id` set and `revision_of` null, of any `kind`, that settles finished/FAILED with `GENERATION_FAILED` or `STORE_ERROR` is requeued automatically as the **same run**, with the same window and config snapshot (the Retry transition above). This happens at most **two times after the first attempt**, no sooner than **15 min** and then **2 h** after the failed attempt settled.
> - Pending state is `ReportRun.auto_retry: Option<ReportAutoRetry { attempts: u32, next_attempt_at: Option<i64> }>` in the run JSON. It is absent in legacy payloads, which means no retry is pending. No SQL DDL change; the schema version is unchanged. The stored UTC time survives restart.
> - Never retried automatically: manual and explicit-range runs, revisions, BLOCKED, `INVALID_CONFIG`, a run whose owning schedule is disabled when the retry falls due, and a window more than the catch-up cap behind the cursor (7 daily windows, 4 weekly).
> - Shutdown cancellation is not an attempt: the run returns to queued (restart rule below) and is never persisted FAILED.
> - A FAILED run with `next_attempt_at` set is non-terminal. It becomes terminal when attempts are exhausted or the pending retry is cancelled.
> - Manual Retry requeues immediately and clears `next_attempt_at`; `attempts` is unchanged. Regenerate cancels the base run's pending automatic retry.
> - Each automatic requeue logs at info, and exhaustion logs at warn, with run ID, attempt and error code.

(b) `03 §8c :2036`, after "Never prune queued/running/blocked runs": insert ", FAILED runs with a pending automatic retry".

(c) `03 §8e :2237`: replace "retries reuse the run" with "retries — manual and the `§8c` automatic retry — reuse the run".

(d) `03 §8e`: add a bullet after `:2331`. This writes the PR #140 rule into the spec, amended for retries.

> - A scheduled week whose base run is terminally FAILED (automatic retries exhausted or not applicable) is a missed week in `memory.weekly.gaps` and is never claimed as covered. A FAILED week with a pending automatic retry is not yet missed.

(e) `03 §7f.5`: append after `:1183`.

> A scheduled base run's FAILED outcome is not terminal while a `§8c` automatic retry is pending: it can return to queued/null and finish with another outcome. Retry state is not projected.

**Decisions needed (recommendation first)**

- **R1, count and backoff:**
  - (a) **2 retries at +15 min and +2 h** (recommended). This outlasts a reboot or a sidecar recycle.
  - (b) 3 retries at 30 s/120 s/600 s, mirroring §8d. These are used up in about 13 min, too fast for a stuck model.
  - (c) 1 retry at the next app start only.
- **R2, which errors are retried:** (a) **`GENERATION_FAILED` + `STORE_ERROR`** (recommended), or (b) `GENERATION_FAILED` only.
- **R3, where the values live:**
  - (a) **Fixed in the spec, like §8d's retry bounds** (recommended). This is policy, not tuning.
  - (b) New advanced.toml keys (the spec calls these "file-only") `reports.auto_retry_max` and `reports.auto_retry_delays_secs`, per `03 §8 :1751` "Thresholds are settings".
- **R4, schedule disabled:** a pending retry **stops** (recommended), or still fires.
- **R5, daily missed windows:**
  - **Defer** (recommended). Recording terminally FAILED scheduled days in `MemoryStatus.missed_windows` would change its meaning and the UI copy at `ui/src/components/domain/MemoryPanel.tsx:606`.
  - Also still open from PR #140: whether a week recorded missed stays in history after a later successful retry or regeneration (case (d)).

**4. Contract impact**

- **Schema:** no DDL. `report_runs.payload` gains an optional field, following the `requested_range` precedent at `03:2112-2115`. New store method selecting finished FAILED scheduled first runs whose `$.auto_retry.next_attempt_at` is at or before now, filtered in SQL (the `03 §7f.5 :1193` precedent). `prune_report_runs` must exclude those runs.
- **Settings:** none under R3(a).
- **IPC / ts-rs:** `ui/src/bindings/ReportRun.ts` gains `auto_retry`, plus a new `ReportAutoRetry.ts`. The binding-diff check will show the change. `MemoryStatus` is unchanged (it reaches the UI through `latest_run`).
- **HTTP (§7f):** no shape change. The closed enums at `03:1259-1261` and the `ReportSummary`/`ReportDetail` fields at `03:1269-1279` are unchanged. The visible change for external consumers is semantic: FAILED on a scheduled run can later become queued, then OK or PARTIAL. This fits "current observations" (`:1183`) and is made explicit by (e).
- **MCP:** none (`crates/mcp/src/tools.rs:128` enum unchanged).
- **UI:** optionally show "Automatic retry n of 2 at HH:MM" in `MemoryPanel`. "Missed weeks" then lists only weeks whose retries are exhausted.
- **Telegram and vault:** a success after retry follows normal delivery under its original config snapshot.

**5. Verification a PR needs**

- **Failing-first unit tests** using a fake clock:
  - `scheduled_failed_daily_requeued_after_backoff`
  - `auto_retry_bounded_and_survives_restart`
  - `manual_range_and_revision_runs_not_auto_retried`
  - `blocked_and_invalid_config_not_auto_retried`
  - `shutdown_cancel_requeues_without_consuming_attempt`
  - `disabled_schedule_cancels_pending_retry`
  - `window_older_than_cap_not_retried`
  - `manual_retry_clears_pending_auto_retry`
  - `regenerate_cancels_base_auto_retry`
  - `prune_keeps_failed_run_with_pending_retry`
  - `retried_success_writes_note_and_sends_eligible_telegram`
  - `legacy_run_payload_without_auto_retry_parses`
- **Weekly:** amend `weekly_failed_scheduled_week_is_recorded_as_missed` so the gap is recorded only after exhaustion, and add `weekly_retry_success_records_no_gap`.
- **HTTP:** `failed_run_with_pending_retry_projects_unchanged` (no new fields; still listed under `outcome=FAILED`).
- **Gates:** full `CLAUDE.md` build/verify sequence, with a binding diff limited to `ReportRun.ts` and `ReportAutoRetry.ts`.
- **Native Windows:** force a `GENERATION_FAILED` on a scheduled run (for example, kill `llama-server` mid-run). Paste the raw `report_runs` rows and log lines showing requeue at +15 min, the attempt count, and either a final outcome or exhaustion.

#### A158: U3 (row #158): capture heartbeat and a real `/v1/health`

**1. What the spec says today (explicit, but very thin)**
- §7c:874 `- GET /v1/health — version, uptime, capture state.`
- §7f.2:1152 "Keep `/health` compatible and cheap; coverage is a separate read."
- §7f.2:1148 calls the capture-enabled state "explicitly intent, not proof of health".
- §7f.7:1312 `| GET /v1/health | none | history.read | allow | allow |`. No MCP tool is mapped to health.
- §9:2393–2395: "Job-queue depth, sidecar state transitions, and model load/evict are logged at info… Diagnostics surface dead-letter jobs."
- The spec says nothing about a heartbeat or about skip paths.

**2. Code anchors**
- `crates/api/src/routes.rs:27-42`: `HealthResponse { version, uptime_secs, capturing }`.
- `crates/api/src/lib.rs:120-127` (`ApiHost` trait), `:574` (route).
- `src-tauri/src/local_api.rs:114-120` → `crates/kernel/src/lib.rs:958-961`: `capturing` is just `self.capture.lock().await.is_some()`.
- Silent skip paths: `crates/capture/src/lib.rs:350-370` (lock, own window, excluded app, each a bare `continue`) and `crates/capture/src/wgc.rs:199,203,258,266` (empty frame pool and diff-gate both return `Ok(None)` without logging).
- Queue counts: `crates/store/src/jobs.rs:229-262` (`GROUP BY state, kind` over every row).
- Disk: `src-tauri/src/lib.rs:2324` `storage_stats` walks the frames folder on every call, so it is not cheap.
- Nothing in MCP calls `/v1/health` (`crates/mcp/src` has zero matches). The only consumers are `crates/harness/src/eval/client.rs:75-83,219-246` (which uses `#[serde(default)]`, so extra fields are tolerated), the self-probe at `src-tauri/src/local_api.rs:999`, and `docs/API.md:156-160`.

**3. Proposed amendment**

§7c:874, replace the bullet:
> - `GET /v1/health` — liveness plus an observed-health snapshot (`HealthStatus`, `§7f.6`). Additive: `version`, `uptime_secs`, `capturing` keep name, type and meaning (`capturing` = a controller handle exists; intent, never proof of stored frames). Cheap: the handler reads process memory only — live capture counters and the last heartbeat snapshot (`§9`) — never the store connection, the frames directory, capture or inference. `snapshot_at` dates the snapshot; one older than 180 s means the heartbeat itself stalled.

§7f.6, append after `CaptureObservations` (~1258):
> - `HealthStatus { version: String, uptime_secs: u64, capturing: bool, observed_at: i64, snapshot_at: Option<i64>, capture: CaptureHealth, queue: Vec<QueueDepth>, dead_jobs: u64, last_report: Option<ReportHealth>, disk: DiskHealth }`.
> - `CaptureHealth { state: CaptureHealthState, last_frame_at: Option<i64>, last_cycle_at: Option<i64>, window: CaptureWindowCounts, rebuilds_total: u64 }`. `CaptureHealthState` serializes `off|starting|running|recovering|error`: `off` no intent; `starting` handle, no cycle answered yet; `running` handle and the source answered a cycle within 60 s; `recovering` supervisor backoff (`§7k`); `error` intent on and neither running nor recovering. No state asserts frames were stored.
> - `CaptureWindowCounts { window_secs: u32, grabbed: u64, stored: u64, skipped: Vec<SkipCount> }`; `SkipCount { reason: CaptureSkipReason, count: u64 }`. `CaptureSkipReason` serializes `locked|own_window|excluded_app|unchanged|no_frame|capture_error|process_error|ocr_timeout|low_disk`. Closed; every member listed, zeros present. Counts cover the last complete heartbeat window, are process-local and reset at restart.
> - `QueueDepth { kind: JobKind, pending: u64, running: u64, dead: u64 }`: one entry per `JobKind`, registry order.
> - `ReportHealth { run_id, kind, phase, outcome, error_code, updated_at }`: newest run by `updated_at`; same projection and allowlist as `ReportSummary` (`§7f.5`).
> - `DiskHealth { data_free_bytes: Option<u64>, db_bytes: Option<u64>, frames_bytes: Option<u64>, frames_measured_at: Option<i64> }`: free bytes on the app-data volume; frames bytes from the last storage sweep, never walked per request; null = not measured, never 0.
> No path, app name, title or text in any health field.

§9, append:
> **Capture heartbeat.** While a capture controller exists the kernel logs one `info` line every 60 s (fixed constant, not a setting): `state`, `grabbed`, `stored`, per-`CaptureSkipReason` counts, `last_frame_age_secs` (null if none this process). Counts only; excluded-app skips are counted, never named. Every capture skip path increments a reason counter; none returns silently. The same tick refreshes the health snapshot with one store read (`WHERE state IN ('pending','running','dead') GROUP BY kind, state`, latest report run, `db_bytes`, free space); a failed refresh keeps the prior snapshot and logs `warn`.

**Decisions for you (recommended option first):**
- (a) Health served from a ≤60 s snapshot, not live queries. Reason: the store is one connection behind one mutex, so health would hang exactly when the store is wedged.
- (b) Heartbeat interval: a fixed 60 s constant, using the same "fixed constant" style as §7c:837.
- (c) No new MCP tool; the §7f.7 "none" stays. Possible later: `get_capture_health`.
- (d) No new IPC command or UI in U3.

**4. Contract impact**
- Schema: none. Settings: none.
- HTTP: additive fields on `/v1/health`. `docs/API.md:156-160` needs updating.
- New DTOs go in `traits` (per §7f.6:1199), API-only with no `ts-rs` export, so bindings are unchanged.
- `ApiHost` gains `health_snapshot()` with a default implementation, so the seven implementors keep compiling (api tests, mcp tests and examples, evalfixture, src-tauri).
- Permission row unchanged.

**5. Verification**
- Extend `crates/api/tests/http_api.rs:408`: every field is present, nulls are explicit, the enums are closed, and the response still carries `version/uptime_secs/capturing`.
- Health answers while a test holds the store mutex.
- `support/permissions.rs` matrix still passes.
- Kernel test with a FakeCapture through the factory seam (`crates/kernel/tests/pipeline.rs:28-58`): every gate increments its reason.
- On Windows: lock the screen for 2 min (`locked`), focus the app (`own_window`), and confirm one info line per minute. Repeat the §7c remote 200/401 check.

#### A159: U4 (row #159): capture supervisor

**1. What the spec says today (silent on recovery, contradictory in practice)**
- §7f.2 never says "watchdog". The text read as forbidding one is §7f.2:1150, "do not infer sleep, lock, privacy exclusion or crash durations from missing frame timestamps", and :1152, "Even enabled capture plus no frames cannot prove inactivity: diff gating, errors and privacy gates exist."
- `07`:225-226 turns that into a ban: "A frame-timeout watchdog is not admissible: `03 §7f.2` says absent frames cannot prove inactivity, and limits interruption records to observed start/stop and worker errors."
- That text is about *reporting* gaps, not about *recovering*. This amendment makes the distinction explicit.
- `07` #91 Q1–Q6 (220-243) are all open. §12:2462 only covers "Corrupt/oversized frame → mark + skip".

**2. Code anchors**
- `crates/kernel/src/lib.rs:1043-1075`: only `SourceShutdown` clears the slot and sets readiness `Error`. There is no rebuild. A panic inside the spawned task skips all of this, so `is_capturing()` stays true (`:959-961`).
- `crates/capture/src/wgc.rs:63-105`: the worker has no topology handling. An empty pool returns `Ok(None)` forever (`:199,257-259`).
- `crates/capture/src/lib.rs:358-361`: the own-window gate skips *all* monitors. `:362` takes app and title from the foreground window for every monitor's frame.
- §3:68-72 `CaptureSource` exposes no per-cycle outcome, so the kernel cannot tell "empty pool" from "unchanged".

**3. Proposed amendment**

§7f.2, append to :1152:
> This bars *reporting* inferred inactivity, not *recovery*. The capture supervisor (`§7k`) may rebuild a source on positive evidence of a dead source; a rebuild records an observed `worker_error` at detection time, closed by the next observed start, never backdated to the last stored frame.

New section **§7k Capture supervision (proposed 2026-12)**, after §7j:
> While capture intent is on, the kernel rebuilds the source (drop, re-enumerate, recreate) on: (1) loop exit `SourceShutdown`; (2) loop-task panic — the handle is cleared first, so `is_capturing()` never reports a dead task; (3) topology change — `WM_DISPLAYCHANGE` received by a hidden, never-shown **top-level** window (`WS_POPUP`, not a message-only `HWND_MESSAGE` window, which does not receive broadcasts; Windows sends `WM_DISPLAYCHANGE` only to top-level windows) owned by `crates/capture` on its own message-pump thread, debounced 2 s, or `GraphicsCaptureItem.Closed` on any captured monitor. `Closed` alone misses a display that is added while every captured monitor keeps working; a resolution or scale change also raises `WM_DISPLAYCHANGE` and causes one debounced rebuild; (4) stall — for `capture.stall_rebuild_secs` every cycle returned `no_frame` on every captured monitor while the session was unlocked, last keyboard/mouse input < 60 s old, and no privacy gate skipped the cycle. `unchanged`, `locked`, `own_window` and `excluded_app` cycles never count toward a stall. Failed-rebuild backoff 2 s doubling to 300 s, retried while intent is on; success resets it. During backoff `readiness.capture = error`, detail `recovering (attempt n)`; one error toast per episode, one info toast on recovery. A user stop cancels supervision immediately.
> Topology: with `capture.monitors` empty, the rebuild captures the new enumeration (replug resumes automatically). With an explicit selection, if any selected index is missing or the monitor count changed, do not capture: `readiness.capture = error`, detail names the change, the user re-selects (never silently capture an unchosen display). Index semantics stay positional.
> Own-window gate: skip only monitors the ScreenSearch window rect intersects; frames from other monitors store `app_hint`, `window_title`, `target_rect` as null. Lock and excluded-app gates still skip the whole cycle; a `capture_now` while our window is focused is still denied.
> `CaptureSource` reports each cycle's per-monitor outcome (`stored|unchanged|no_frame|error`) or gate skip to the kernel (`§3` trait addition).

§8, add a row:
`capture.stall_rebuild_secs` | `300` | file-only | advanced.toml | Clamp 60..=3600; `0` disables stall rebuild (triggers 1–3 stay).

§12, add a bullet: "Capture source lost / panicked / stalled → supervised rebuild with backoff (`§7k`), visible readiness error, never a silent stall."

In `07` #91, record §7k as the answer to Q1–Q6 and un-defer it. Update `UI_REFERENCE.md:234`, which still says "#91 stays out of scope".

**Decisions for you (recommended option first):**
- Stall evidence: an empty pool while the user is active and the screen is unlocked. The kickoff's "no stored frame for N minutes" would wrongly fire on static screens because of the diff gate.
- N = 300 s.
- Explicit monitor selection plus a topology change: halt with an error rather than rebuild positionally.
- Excluded apps keep skipping the whole cycle; only the own-window skip becomes per-monitor.
- Reuse the existing `worker_error` reason rather than adding a `source_rebuilt` value, which would be a §7f.6 wire change.

**4. Contract impact**
- Schema: none.
- One new file-only key. `CaptureAdvanced` regenerates `ui/src/bindings/CaptureAdvanced.ts`. The §8:1748 count sentence goes from 49 to 50 file-only rows.
- §3 `CaptureSource` gains cycle reporting.
- Readiness and coverage enums are unchanged. Health state `recovering` comes from U3.
- UI: only the existing readiness, toast and tray surfaces.

**5. Verification**
- Kernel tests through the factory seam:
  - a source returning `Ok(None)` gets rebuilt, with observations `worker_error` then `started`;
  - a panicking source clears the handle and gets rebuilt;
  - a source that never yields, with injected `IdleSource` and lock probes under a paused clock, is rebuilt after N;
  - no rebuild when locked or when only `unchanged`;
  - the backoff schedule;
  - a stop during backoff cancels.
- Pure unit test: own-window monitor intersection and null labels.
- Windows: with capture on and `capture.monitors` empty, attach a display (or enable a disabled one in Display settings) while the existing monitor keeps capturing; the topology rebuild log line appears within the debounce and the new monitor is captured. Repeat with a resolution change (one rebuild, no loop).
- Windows, kickoff §4 matrix (unplug, resolution change, RDP, sleep/resume, Win+Ctrl+Shift+B): frames resume within 60 s. A mismatched selection shows the error.
- U12 72 h soak.

#### A160: U5 (row #160): PARTIAL semantics and report pass robustness

**1. Current governing text (verbatim)**

- `03:1907-1913` (§8b): "*Daily / small range* → **single pass** … only ~20 frames fit the pinned 8192 answer context in the worst case …" and "*Weekly / large range* → **map-reduce**: batch-summarize frames to fit 8192, then summarize the summaries (triggered above `reports.map_reduce_min_frames`, `§8`, so frames are batched rather than dropped)."
- `03:1914-1917`: "Retrieval depth and reply budget are **per-request** … The existing answer budgeter (`crates/inference`) already packs frames best-first, drops overflow, and cites only what the model actually read." and "`sidecar.ctx_size` stays the existing power-user / hardware knob — **not** bumped by default."
- `03:1918-1919`: "**Honest framing:** "retrieve up to N, summarize what fits" — not a guarantee that all N frames are read."
- `03:1938-1941` (§8c): "After a positive usable-content probe, coverage generation returning empty or blank prose is GENERATION_FAILED, never a successful empty note/NO_DATA."
- `03:1965-1969` (§8c `SavedReport`): "… `frames_sampled: u32, frames_summarized: u32, periods_total: u32, periods_covered: u32, passes: u32, truncated: bool }`." **No definition of `truncated` or PARTIAL is given anywhere in §8c.**
- `03:2064-2067`: "OK and PARTIAL write saved content; PARTIAL prominently explains incomplete coverage. NO_DATA writes a factual no-data note without a model. BLOCKED/FAILED write no daily note and remain visible in app status. Empty evidence is only a successful inspection; sampling never implies exhaustive capture. Missing later evidence is disclosed, not silently treated as still available."
- `03:2108-2109`: "real-evidence output is PARTIAL with its exact as-of time". This is the only explicit PARTIAL cause in §8c (in-progress range).
- `03:2239-2242` (§8e): "`PARTIAL` when any day in the window lacks a saved daily report or its coverage is marked partial/truncated; … `OK` only with complete measured coverage of the window."
- `03:1748-1751` (§8): "48 of the 49 `file-only` rows … Thresholds are settings, never hardcoded".
- `03:1816`: "| `reports.daily_top_k` | `40` | UI | Intelligence | Daily report frame cap. |"
- `03:1818`: "| `reports.weekly_top_k` | `200` | file-only | advanced.toml | Weekly report frame cap. |"
- `03:1817`: `map_reduce_min_frames` 20.
- `03:99`: "`pub struct AnswerOpts { pub thinking: bool, pub max_tokens: u32 }`". `03:1768` `answer.thinking` is the Ask-only UI toggle.
- **External exposure:**
  - `03:1259-1261` (§7f.6) "outcomes `OK|PARTIAL|NO_DATA|BLOCKED|FAILED`. Unknown enum values are JSON 400".
  - `03:1277-1279`: `truncated` is part of "the complete public saved-result shape".
  - Frontmatter: `03:2079-2082` (`status`, `truncated`).
  - Telegram: `03:2168-2169` "PARTIAL sends with a prominent limitation".
- **Timeouts:** the spec has none for report passes or runs. `03:1946-1947` covers only the shutdown timeout. `06` #116 records that `03 §7i` gives no deadline and that a deadline needs a settings home.
- `02 §5i :321-322`: "truthful statuses reuse the daily set … (`03 §8c`)".
- **Settings bounds in code:**
  - `crates/traits/src/advanced.rs:67-69`: `map_reduce_min_frames` 1..=1000, `weekly_top_k` 1..=2000.
  - `crates/traits/src/advanced.rs:248-262`: defaults 20 and 200.
  - `crates/kernel/src/settings.rs:205`: `daily_top_k` 1..=1000. Loaded at `:57`; advanced registry at `:436-439`.
  - `crates/traits/src/ipc.rs:577-578`, `:665`: default 40.
  - `src-tauri/src/lib.rs:56`: `REPORT_REPLY_BUDGET = 2048`, hardcoded.
  - `crates/traits/src/domain.rs:529-531`: `effective_reply_budget` caps the reply at half the context window.

**2. Code that implements today's behaviour**

- **Quota:**
  - `crates/kernel/src/reports.rs:1486-1498` (`plan_depth`): for one period, `398×1 > 200` gives `200/1`.
  - Called at `:308`.
  - Constants: `MIN_FRAMES_PER_PERIOD`=3 (`:52`), `MAX_PERIODS`=31 (`:57`), `MAX_REPORT_PASSES`=64 (`:61`), structural and not in the spec.
- **Truncation:**
  - Coverage path: `reports.rs:381-385`.
  - The prompt path (`total_in_range >= weekly_top_k`) is never reached by memory reports, because `:226-230` forces no prompt for `MemoryDaily`.
  - `:443` and `:553` (`summarized < frames_sampled`).
  - `:484-487`, `:502-504`, `:526-529` (pass ceiling).
- **Blank passes:**
  - Map drop: `reports.rs:476-483`.
  - If every map pass is blank, the report comes back as "empty", which `report_service.rs:126-140` turns into GENERATION_FAILED (`:489-491`).
  - Empty reduce node: `reports.rs:516-525`.
  - Final pass: `:540-547`.
  - The weekly engine has the same code at `:820-880`.
  - Weekly line `:705` is lost retained evidence, not sampling, so it stays as is.
- **Possible second cause of summarized < sampled:**
  - The kernel batch planner (`reports.rs:1543`) does not reserve the per-pass instruction tokens.
  - The inference packer does (`crates/inference/src/answer.rs:479-483`).
  - So a full batch can lose frames at packing time. Unverified as the cause of the 9 and 37 lost frames.
- **Reasoning:**
  - Report passes set `thinking:false` (`reports.rs:232-235`), but that flag only controls what is passed back to the caller.
  - `summarize` → `collect_stream` throws reasoning away (`answer.rs:299-315`, `:503-534`).
  - The request carries no reasoning control (`crates/inference/src/client.rs:297-303`).
  - The sidecar launch sets no reasoning flag (only `--model/--mmproj/--ctx-size/--ngl/--flash-attn/--cache-type-*/--device/--host/--port`).
- **Timeouts:**
  - `client.rs:27-35` (`stream_connect` 30 s, `stream_idle` 30 s, also covering the first piece of data).
  - Used at `:305-316` and `:324-326`. No run deadline exists.
- **Outcome:**
  - `src-tauri/src/memory.rs:1105-1149` (`save_execution`): PARTIAL = `out.truncated || missing evidence || in-progress`.
  - The banner copy at `:1129` says "uses sampled evidence".
- **Weekly:** `reports.rs:1303-1312` (`daily_is_partial`).
- **Snapshot:** `src-tauri/src/memory.rs:353-406`, `:1047-1054`.
- **The engine is shared with the on-demand Recall report:** `src-tauri/src/lib.rs:721-724`, `:840-843`.
- **Production reading:**
  - Both PARTIAL runs: the 200 cap gives 189 and 199 sampled frames, below the roughly 2,000 in a day, so PARTIAL is guaranteed. Separately, 9 and 37 sampled frames were not summarized.
  - "No usable text" FAILED: consistent with every map pass blank or a blank final pass. Reasoning using up the reply budget is the leading suspect (unverified).
  - The "failed or was cancelled" run went from 12-04 09:10:02Z to 10:08:51Z, around the Windows restart at 10:03:53Z (`05` Event Viewer). Its cause is unknown because the error was discarded (U0 fixes that).
  - The 30-pass run took 454 s, about 15 s per pass.

**3. Proposed normative text**

(a) `03 §8b`: insert after `:1916`.

> - *Sampling depth.* Each active period's quota is `reports.daily_top_k`. `reports.weekly_top_k` caps the summed quota only when the window has two or more periods; it never caps a single-period (one local day) window. After hydration and before any model call, the engine evenly thins each period's sample, keeping `MIN_FRAMES_PER_PERIOD` (3) per active period, until the planned map + reduce + final passes fit `MAX_REPORT_PASSES` (64). The planned or thinned sample is sampling, not truncation (`§8c` Coverage outcome). Planner and inference packer reserve identical prompt costs, so every frame planned into a batch is packed.
> - *Blank passes.* A map, reduce or final pass that returns blank answer text, or misses its first-data bound, is retried once with the same input; the retry counts in `passes`. A map pass still blank leaves its frames unsummarized. A reduce pass still blank carries its children forward unreduced when they fit the next level; otherwise their frames are unsummarized. A reduce pass never produces an empty node. A final pass still blank is GENERATION_FAILED.
> - *Reasoning.* Report passes request reasoning off where the loaded answer template honours a per-request switch. Reasoning text never counts as summary text. `reports.reply_budget` is the per-pass reply reservation, capped by `effective_reply_budget`.
> - *Bounds.* A report pass fails when no response data (headers or the first SSE piece, reasoning or content) arrives within `reports.first_token_timeout_secs` of dispatch; the existing inter-chunk idle bound applies afterwards. A daily or weekly run not finished within `reports.run_deadline_secs` of its claim sets cancellation and settles FAILED/`GENERATION_FAILED` with a deadline message. The deadline is per attempt and is not persisted. No new error code.

(b) `03 §8c :2064-2067`: replace with the following.

> **Coverage outcome.** Sampling is not loss: `frames_sampled` is the evenly spread sample the engine planned to read (`§8b`).
> OK requires all of: every sampled frame summarized (`frames_summarized = frames_sampled`), every active period with usable text represented, and no stop at the pass ceiling.
> PARTIAL is real loss: sampled evidence left unsummarized, the pass ceiling reached, a pass still blank after its retry, recorded evidence no longer retained, or an in-progress range. `truncated` records only the engine's own losses (the first three of those) and the relevance path's search-cap hit; sampling never sets it.
> OK and PARTIAL write saved content; PARTIAL names the loss that occurred. NO_DATA writes a factual no-data note without a model. BLOCKED/FAILED write no daily note and remain visible in app status. Every OK/PARTIAL note states its sampled and summarized counts; sampling never implies exhaustive capture. Missing later evidence is disclosed, not silently treated as still available.
> The rule applies to runs generated after this amendment; saved outcomes are immutable and never recomputed.

(c) `03 :1968`: append "`truncated` is defined by "Coverage outcome" below."

(d) `03 §8` table:
- Rewrite `:1816` notes: "Per-period sampled-frame target (one local day = one period); clamp 1..=1000; never capped by `reports.weekly_top_k` for a single-period window (`§8b`)."
- Rewrite `:1818` notes: "Summed sampled-frame cap for windows of two or more periods; clamp 1..=2000."
- Add three rows (advanced.toml keys, `[reports]` section):
  - `reports.reply_budget` = `2048`, clamp 256..=8192. It replaces `REPORT_REPLY_BUDGET`, and the effective value is capped at half the answer context.
  - `reports.first_token_timeout_secs` = `120`, clamp 10..=600.
  - `reports.run_deadline_secs` = `3600`, clamp 600..=21600.
- At `:1748`, change "48 of the 49" to "51 of the 52".

(e) `03 §8e :2241`: after "partial/truncated", insert "(the `§8c` Coverage outcome; a daily saved before this amendment keeps its stored outcome)".

(f) `03 §7f.6`: after `:1279`, insert "PARTIAL and `truncated` follow the `§8c` Coverage outcome; stored values are never recomputed."

**Decisions needed (recommendation first)**

- **T, reasoning:**
  - T1: **request reasoning off per pass, keep `reports.reply_budget` default 2048** (recommended, provided native evidence shows the switch works on both registry answer models). If the quality tier ignores it, set the default to 4096 instead of adding per-tier logic.
  - T2: leave reasoning on with a default of 4096. That halves the evidence per pass, and the thinning step absorbs it.
  - T3: server-wide `--reasoning-budget 0` (rejected: it would also turn off Ask's thinking, since Ask shares the sidecar and `answer.thinking` is a Settings toggle).
- **D, run deadline:** 30 min / **60 min** (recommended, about 8× the observed 454 s run) / 120 min.
- **F, first-token bound:** 60 s / **120 s** (recommended, as in the kickoff) / 300 s.
- **B, blank-pass retries:** **1** (recommended) or 2.
- **C, the cap on a single day:**
  - (a) **A single-period window ignores `weekly_top_k`** (recommended).
  - (b) A separate key such as `reports.daily_max_frames`.
  - (c) Only raise the `weekly_top_k` default (the kickoff's no-code mitigation; a day is still capped and weekly depth changes).
- **K, the number of frames in the window:**
  - **Do not store it** (recommended).
  - Option: add `frames_in_window: Option<u32>` to `SavedReport`. That is a §7f.6 wire change and a frontmatter v3 bump.
- **Copy:** the banner text at `memory.rs:1129` needs new wording naming the actual loss. That is a copy decision.
- **M, cutover marker** (the meaning of PARTIAL and `truncated` changes while old rows stay as stored, see Contract impact):
  - **Stamp a coverage-rule version** (`coverage_rule: 2`) in the per-run config snapshot (internal JSON, no wire change) and as an additive note frontmatter key (recommended), so a reader of notes or of the run rows can tell the two eras apart without guessing from dates. Whether the additive key needs a frontmatter version bump follows the existing `§8c` frontmatter rule.
  - Also expose it on `SavedReport` for API/MCP consumers: a `§7f.6` wire change and a bindings change.
  - No marker: record the cutover only by release version in `CHANGELOG.md`; consumers compare `created_at` with the release date.

**4. Contract impact**

- **Schema:** none.
- **Settings:**
  - Three new advanced.toml keys. Touches `ReportsAdvanced` (`crates/traits/src/advanced.rs:248-262` plus clamps at `:67-69`), the registry at `crates/kernel/src/settings.rs:436-439`, `ui/src/bindings/ReportsAdvanced.ts`, the read-only Advanced view, and the per-run snapshot (`memory.rs:353-406`).
  - The 26-key Settings UI limit is untouched. No existing default changes.
  - The `advanced.toml` `weekly_top_k = 2000` mitigation is no longer needed for daily reports.
- **HTTP:** the enums at `03:1259-1261` are unchanged. The **meaning of PARTIAL and `truncated` is exposed** to API consumers (`ReportSummary.outcome`, `ReportDetail.result.truncated`), to MCP (`list_reports`/`get_report`, `crates/mcp/src/tools.rs:121-128`), to note frontmatter and to the Telegram limitation text. New runs report more OK and fewer `truncated`; old rows are immutable, so there is a definitional break across the cutover date.
- **ts-rs:** `ReportsAdvanced.ts` only (and `SavedReport.ts` only under option K).
- **UI:** `MemoryPanel.tsx:161-166` copy stays accurate. On-demand Recall (`§8b`) shares the engine, so its `truncated` flag changes too.
- **Weekly:** dailies under the new rule become OK more often, so weeklies can reach OK. Legacy PARTIAL dailies still mark their days missing until regenerated.

**5. Verification a PR needs**

- **Failing-first kernel tests:**
  - `plan_depth_single_period_ignores_weekly_cap`
  - `multi_period_still_capped_by_weekly_top_k`
  - `sample_thinned_to_pass_budget_is_not_truncated`
  - `coverage_sampling_alone_is_ok` (2,000-frame day, all sampled frames summarized)
  - `unsummarized_sampled_frames_are_partial`
  - `blank_map_pass_retried_once_then_partial`
  - `blank_reduce_never_yields_empty_node` (regression for `reports.rs:525`)
  - `blank_final_after_retry_is_generation_failed`
  - `pass_ceiling_is_partial`
  - `planner_batches_fit_inference_packer`
  - `relevance_path_truncation_unchanged`
  - weekly equivalents of the blank-pass tests
  - `weekly_over_ok_sampled_dailies_is_ok`
  - `legacy_partial_daily_still_marks_day_missing`
- **Inference tests:**
  - `report_request_carries_reasoning_off`
  - `first_token_timeout_fails_pass` (fake server delaying its first byte, paused tokio clock)
  - `run_deadline_settles_failed_with_deadline_message`
- **Settings tests:** parse and clamp for the three keys, and the snapshot keeps the run's own values.
- **Gates:** full `CLAUDE.md` sequence, with the binding diff limited to `ReportsAdvanced.ts`.
- **Native Windows:** a real daily report over a real roughly 2,000-frame day with `daily_top_k=398` and default `weekly_top_k`, on **both** answer tiers. Paste:
  - outcome, passes, sampled/summarized, wall time;
  - number of pass retries;
  - reasoning SSE pieces per pass (proves whether T1 is honoured);
  - the installed `llama-server --version` (the build is not pinned, F7).

#### A161: U6 (row #161): vision budget and throttle self-load

##### 1. Current spec text
- **Explicit, `03 §5:578-585`:** "After `insert_ocr` succeeds → enqueue `embed_text` (priority normal). … `vision_tag` is **never auto-enqueued per frame.** It is enqueued only by: 1. **On-demand** … 2. **Timer** — a scheduler enqueues up to *N* untagged frames every *interval*. 3. **Idle** …"
- **Explicit, `:590-591`:** jobs are claimed `ORDER BY priority DESC, id`.
- **Silent:** no numeric priorities anywhere. "Priority normal" is undefined. The code's on-demand priority of 10 (`lib.rs:651-653`, "On-demand vision jobs outrank the background embedding backlog … (`03 §5`)") cites a rule `§5` does not contain.
- **Explicit, `:598-602`:** "at level ≥ 1 (High) the claim-kind gate drops `vision_tag` … at level 2 … **and the resident inference model is released**."
- **Explicit, `:633-642`:** "on the *transition into* level 2 (edge-triggered, never per tick) the governor calls a `PressureRelief` hook … Holding level 2 does not retry …" Relief does not depend on which arm escalated.
- **Contradictory intent, `§8:1848`** (`mem_enter_pct`): "90/80 sits above this app's own measured vision peak … so the default does not throttle its own vision batches there." The spec intends that the app's own batches do not throttle themselves, but only the memory arm is tuned for that. The CPU arm (`:1840`, 85/65) has no such provision, and F8 shows the app does throttle itself (which arm fires is unverified).
- **Explicit, `§8` rows `:1803-1807`:** `vision_batch_size` `20`, `vision_idle_enabled` `false`, `vision_idle_secs` `300`, timer `false` / `3600000`.
- **Minor drift:** `:1805` gives no clamp for `vision_idle_secs`; the code clamps it to 60..=86400 (`advanced.rs:62`).
- **Hard rule, `CLAUDE.md:94`:** "No real-time vision — vision runs on-demand / timer / idle only (`03 §5`)."

##### 2. Code anchors
- Defaults: `crates/traits/src/advanced.rs:221-223`; clamps `:61-62`.
- Timer loop: `crates/kernel/src/vision_scheduler.rs:96-119`. Idle loop: `:127-168`, with the low-water mark at batch/4 (`:156`) and keep-warm. Scheduler-enqueued jobs use priority 0 (`:208`).
- On-demand vision: `crates/kernel/src/lib.rs:653` (`VISION_ONDEMAND_PRIORITY = 10`), `:655` (`VISION_RANGE_CAP = 1000`), `:1518`. `embed_text` priority 0: `capture_loop.rs:204`.
- Claim gate: `crates/kernel/src/worker_pool.rs:268-316`. `vision_tag` is claimable only at level 0 (`:282`), as are graph, session-embed and insight jobs.
- Throttle arms: `throttle.rs:103-122`. Dwell logic: `:129-155`. Relief predicate: `:236-238`. Relief fires on any L2 entry: `:301-315`.
- Probe: whole-machine readings only (`sysmon/src/lib.rs:59-80`). `PressureSample` fields: `traits/src/ipc.rs:1124-1154`.
- A per-process memory reading for the sidecar already exists: `inference/src/process.rs:262` (`query_private_bytes`).
- Relief implementation: `supervisor.rs:728-736`.

##### 3. Proposed amendment text

**`03 §5`, Producers, replace the first bullet and add after the three triggers:**
> - After `insert_ocr` succeeds → enqueue `embed_text` at `PRIO_EMBED_TEXT`.
> - **Priority ladder (amended 2026-12, `06` #161).** Job priorities are named kernel constants, never settings: `PRIO_EMBED_TEXT = 20` > `PRIO_VISION_ONDEMAND = 10` (single frame and range) > `0` (timer/idle `vision_tag`, every `graph_*`, `session_embed`, `insight_generate`, `session_summarize`). A fresh frame becomes searchable before any vision backlog, including an explicit range request, is serviced. Equal priorities claim in `id` order.
> - **Default budget.** Idle drain is on by default (`enrich.vision_idle_enabled = true`) and a timer/idle tick enqueues up to `enrich.vision_batch_size = 200` frames. Idle is still one of the three triggers above, so vision is never enqueued per frame (no real-time vision).

**`03 §5` throttle, insert after "…they describe the same exhausted resource." (`:632`):**
> **Self-load (amended 2026-12).** The CPU arm compares **external** busy% = machine busy% − the busy% of the app's own process and its `llama-server` child over the same interval (floored at 0). A GPU arm with per-process attribution does the same, and one without it is unchanged (`06` #23). The memory arms stay **whole-machine**: memory the sidecar keeps resident is real pressure on the user's machine, and relief exists to free it. The sample carries `self_cpu_pct` (and `self_private_mb`) beside the machine readings. The UI shows machine figures; the level uses external ones.

**Replace "**Level-2 relief:** … on the *transition into* level 2 …" with:**
> … on the transition into level 2, **when the memory arm is at or above its enter threshold in the sample that caused the transition**, the governor calls `PressureRelief`. Level 2 reached through CPU or GPU alone floors `embed_text` and does not unload: unloading frees memory, not compute, and level 1 has already paused `vision_tag`.
> **Memory escalation while at level 2.** The governor tracks, per level-2 episode (entry into level 2 until the level leaves 2), whether relief has fired. While level 2 holds without relief, the first sample in which the memory arm reaches its enter threshold calls `PressureRelief` once. This covers level 2 entered through CPU or GPU while memory was cool and memory then rising: `observe` makes no new transition there, and memory pressure itself blocks the exit dwell, so without this trigger the model would stay resident. Holding level 2 still never retries: at most one relief per episode, whichever trigger fires it.
> **Cooldown.** After a relief that released a model, by either trigger, `vision_tag` and `session_summarize` (A162; it uses the same sidecar) stay unclaimable for `RELIEF_COOLDOWN_MS = 600_000` (a named constant) even if the level falls to 0, so a self-inflicted load→relief→reload cycle cannot repeat faster than the cooldown. The cooldown gates only these background claims: a relief is never delayed by it, and user-initiated Ask and report generation are not blocked by it. A pinned model still outranks relief.

**`03 §8` rows:**
> `enrich.vision_batch_size` | `200` | … Clamp 1..=500; max still-untagged frames a timer/idle tick enqueues; the idle low-water mark is ⌊batch/4⌋.
> `enrich.vision_idle_enabled` | `true` | … Idle-triggered vision drain (§5); off = timer/on-demand only.
> `enrich.vision_idle_secs` | `300` | … Clamp 60..=86400 (fixes the existing drift).

**Maintainer choices (recommended value in bold):**
- **U6.a idle drain default:** **`true`** / `false`. The recommendation assumes the maintainer accepts GPU use while away. There is no AC-power gate today; adding one would be a new probe.
- **U6.b batch default:** **`200`** (about 4,800 a day on the hourly timer, matching the kickoff mitigation) / `100` / `500`. Bigger drains mean more sidecar recycles (F7, about one every 100 to 120 frames). The valve already handles that.
- **U6.c ladder:** **`embed_text` 20 above all vision** / range requests drop to 0 while a single frame stays at 10 and `embed_text` stays at 0.
- **U6.d self-load:** **CPU and GPU arms discount own load; memory arms do not** / discount every arm (rejected: a resident sidecar could hold the machine at 92 % with no throttle) / discount only while the user is idle.
- **U6.e relief guard:** **relief only from the memory arm (on the L2 transition, or once per L2 episode when memory turns hot while L2 holds), plus a 10-minute cooldown on background vision and summary claims** / the same without a cooldown.
- **U6.f existing installs:** **leave pinned `advanced.toml` values alone** (the load rule treats file values as the user's) / a one-time marker migration, following the `sessions.gap_close_secs` 300→120 precedent (`docs/0.4.0.md` §7.x).

##### 4. Contract impact
- **Schema:** none. `jobs.priority` already exists (`03:385`).
- **Settings:** two `file-only` defaults change. No UI key, so the 26-key ceiling is untouched.
- **ts-rs:** `PressureSample` gains `self_cpu_pct: Option<f32>` and `self_private_mb: u64`, so `ui/src/bindings/PressureSample.ts` changes and the `bindings_diff` gate applies. `EnrichAdvanced` defaults are not in the bindings.
- **New seam:** `sysmon` needs the sidecar pid (and the app's own pid) for `GetProcessTimes`. That means a `traits`-level provider injected by `src-tauri`, because the kernel forbids `unsafe`.
- **UI:** the Settings pressure readout may show "of which ScreenSearch: N %"; that is optional.
- **API/MCP:** none.
- **`CLAUDE.md:94` (no real-time vision):** respected, since idle and timer remain the only automatic triggers. The amendment text says so explicitly.
- **`03 §6.3`** wording (`:683-686`) on relief versus keep-warm needs the matching "memory arm only" edit.

##### 5. Verification a PR needs
- **Pure `ThrottleMachine` and `should_relieve` tests** in `throttle.rs`:
  - machine 95 % with own 40 % gives external 55 %, so no step up;
  - external ≥ 85 % held for the dwell gives L1;
  - L2 through CPU alone: relief not due;
  - L2 with the memory arm hot: relief due;
  - L2 through CPU alone, then the memory arm turns hot while L2 holds: relief fires exactly once, and holding L2 with memory still hot does not fire again;
  - leaving L2 and re-entering starts a new episode (relief may fire again);
  - the cooldown blocks the `vision_tag` and `session_summarize` claims after a relief, by either trigger.
- **`crates/kernel/tests/throttle.rs`:** extend the fake relief (`:405`) to count releases over a simulated oscillation.
- **Claim order:** a store-level test with pending `embed_text` (20) and on-demand `vision_tag` (10) claims `embed_text` first. Extend `worker_pool` claim tests (`:758-817`).
- **Defaults parity:** `advanced.rs` default test, `crates/kernel/tests/settings.rs`, and the `03 §8` table.
- **Bindings:** `bindings_diff`.
- **Real Windows run with `throttle.enabled`, idle drain and manual 1000-frame batches:**
  - level changes per hour before and after (target: no self-induced L1 on an otherwise idle machine);
  - the new info line showing which arm fired;
  - the untagged backlog trending down;
  - the age of the oldest pending `embed_text` during a manual batch.
- **Gate:** the full `CLAUDE.md` gate, with verbatim output.

#### A162: U8 (row #162): background session summaries (amends D3)

##### 1. Current spec text
- **Explicit, `03 §7e:1088-1093`:** "**Lazy intelligence (D3).** Session creation is pure heuristic — zero model calls. Intelligence is generated **on demand**: **Title / summary** generate on first request **from the in-app IPC path** and **cache** on the row … The read-only API/MCP surface … **never** triggers generation."
- **Same decision elsewhere:** `docs/0.4.0.md:335-337` (D3) and `:253-256`; `02 §5d:172`.
- **Contradictory or silent dependency.** Three later contracts read summaries but nothing guarantees they exist:
  - `§7h.2:1551`: "The optional LLM normalization pass reads session summaries …"
  - `§7i.2:1651-1653`: `session_vectors` "… maintained and backfilled by a P6 job kind", built from title and summary (`session_vectors.rs:4-6`).
  - `§7j.1:1699`: `semantic_neighbour` works "via session vectors".
- **Existing contradiction:** `docs/0.4.0.md:297` says "`include_summary` triggers lazy generation" for `GET /v1/sessions/{id}`, against `§7e:1092`. `§7e` (D12) is the governing text.

##### 2. Code anchors
- Generator: `crates/kernel/src/sessions_intel.rs:12`. Up to 24 sampled frames of content text, `thinking: false`, `max_tokens: 384`, one retry, and a rejected summary leaves the row NULL (`docs/0.4.0.md:488-501`).
- The only caller is the IPC path: `src-tauri/src/lib.rs:113-163` (`load_session_detail`) and `:400-420`.
- Normalize skip: `graph_normalize.rs:93-98`.
- Pattern to copy: `graph_scheduler.rs:197-201` (throttle drop-out) and `:248-266` (one pass per idle episode, `NORMALIZE_IDLE_MS = 300_000` at `:50`).
- Session vectors: `session_vectors.rs:32-35` (`BATCH = 8`, `TICK = 30 s`).
- `JobKind` is exported through ts-rs: `traits/src/jobs.rs:13-16`.
- The claim array is fixed-size (`[JobKind; 8]`, `worker_pool.rs:268`).
- Spec comment listing job kinds: `03 §4:382`.

##### 3. Proposed amendment text

**`03 §7e`: retitle "Lazy intelligence (D3)" to "Lazy and background intelligence (D3, amended 2026-12, `06` #162)" and append:**
> - **Background summaries.** A kernel producer enqueues `session_summarize` jobs for **frozen** sessions (`sessions.frozen = 1`) whose `title`, `summary` or `summary_model` is NULL, newest `ended_at` first, `SUMMARY_BATCH = 4` sessions per job and one job per producer tick. It enqueues only when all of these hold: an answer provider is attached; the platform reports the user idle for at least `SUMMARY_IDLE_MS = 300_000`; the enrichment throttle is at level 0 (the claim-kind gate, as for `graph_*`); no `vision_tag` job is pending or running (one sidecar process serves both lanes, `§6`, so summaries never interleave with a vision drain); and no relief cooldown is active (A161), so a summary job cannot reload the model right after relief released it.
> - **Execution-time exclusion with vision.** The enqueue-time checks above only keep the producer quiet; the worker pool's claim gate (`worker_pool.rs` claim kinds, where the throttle gate already lives) enforces the ordering when jobs run, because workers claim independently and `vision_scheduler` (timer, idle) and on-demand requests enqueue `vision_tag` at any time. A `session_summarize` job is claimable only while no `vision_tag` job is pending or running. A `vision_tag` job is not claimable while a `session_summarize` job is running; it waits for that one job (bounded: `SUMMARY_BATCH` sessions, each bounded by the generator's token cap and retry), and then claims before any further summary. So vision arriving after a summary was enqueued, or while one runs, costs at most one model swap after the summary, never an interleaving. At most one `session_summarize` runs at a time. The job calls the same generator as the in-app path, with the same validation, single retry and `summary_model` provenance. A session that fails terminally is skipped for the rest of the process run (a kernel-local set, no schema). Unfrozen sessions are summarized only on request, because their boundaries can still change. Session creation still makes zero model calls.
> - The read-only API/MCP rule is unchanged: a GET never generates. It now more often returns a cached value.
> - Background summaries are silent (D11): no notification, badge or event beyond the existing `sessions_changed`.

**`03 §7h.7`:** add `session_summarize` to the job-kind list beside `session_embed`. **`03 §4:382`:** nine kinds.

**`docs/0.4.0.md` D3 and `02 §5d`:** add a line saying it was amended by `03 §7e` (2026-12).

**Maintainer choices (recommended value in bold):**
- **U8.a ordering with vision:** **vision drain first** (summaries wait for an empty `vision_tag` queue, enforced at claim time; a vision job waits for at most the one summary already running) / summaries first / interleave (rejected because of model swaps).
- **U8.b scope:** **frozen sessions only** / every closed session.
- **U8.c mechanism:** **a new `JobKind` (`session_summarize`)**, which gets retry, dead-letter and the throttle gate / an inline scheduler call with no job row.
- **U8.d switch:** **no settings key** (constants, consistent with 0.4.5 D6 and `graph_normalize`/`session_embed`) / a `file-only` `enrich.session_summaries_background` defaulting to `true`.
- **U8.e terminal failures:** **a per-run skip set** / a schema column (`summary_attempted_at`, needs a `schema_version` bump; not recommended).

##### 4. Contract impact
- **Schema:** none. `jobs.kind` has no CHECK; only the `03 §4` comment changes.
- **Settings:** none if U8.d is answered "no key".
- **ts-rs:** a new `JobKind` variant changes `ui/src/bindings/JobKind.ts`. Any exhaustive TypeScript switch over `JobKind` and the queue-depth counts must be checked. `claim_kinds` grows to `[JobKind; 9]`, and the claim gate gains the vision/summary exclusion, which needs a pending-or-running count of `vision_tag` and `session_summarize` at claim time.
- **API/MCP:** no shape change. `get_session` and `list_sessions` return non-null summaries more often; update the `docs/MCP.md` and `docs/API.md` note.
- **UI:** none required; the Session page renders the cached summary without generating.
- **Downstream effects:** `graph_normalize`, `session_embed`, Ask stage 2 and `semantic_neighbour` start receiving input.
- **`CLAUDE.md`:** D3 is an arc decision, so this needs explicit maintainer approval. No-real-time-vision is unaffected (this is the answer lane), but the U8.a guard exists because of the shared sidecar.

##### 5. Verification a PR needs
- **Kernel unit tests**, using the `graph_scheduler` test kit (`no_idle`, `idle_idle_source`, `fake_answer`, `AtomicU8` throttle), each proving the producer does nothing when:
  - the user is not idle;
  - the throttle is at level ≥ 1;
  - no answer provider is attached;
  - only unfrozen sessions are missing summaries;
  - a `vision_tag` job is pending;
  - the A161 relief cooldown is active.
- **Claim-gate tests** (the execution-time exclusion, `worker_pool` claim tests):
  - a summary is queued, then a `vision_tag` arrives before any claim: the vision job is claimed and the summary is not claimable until no vision job is pending or running;
  - a summary is running, then a `vision_tag` arrives: the vision job is not claimable until the summary completes, and is claimed before the next summary;
  - two summaries queued with several idle workers: only one runs at a time.
- **Positive and failure cases:**
  - a frozen session with a NULL summary gets its summary cached with `summary_model`, and a second tick makes no model call;
  - a degenerate answer given twice puts the session in the skip set and nothing is re-enqueued.
- **Existing tests:** extend `crates/kernel/tests/sessions_intel.rs` and keep the API-never-generates test.
- **Gate:** `bindings_diff`.
- **Real DB (copy), app idle for at least 5 minutes:**
  - `SELECT COUNT(*), SUM(summary IS NOT NULL AND summary<>'') FROM sessions WHERE frozen=1` rises;
  - a `graph normalize applied` line appears;
  - `session_vectors` row count > 0;
  - no overlap between vision and summary jobs in the job log.

#### A163/A164: U9 (rows #163, #164): hub suppression and extraction fixes

##### Which rule produced each Q5 entity
All rules below are in `crates/graph/src/extraction.rs`.

| Entity (sessions) | Rule, confidence | Verdict |
|---|---|---|
| `[REDACTED local path]\tool.exe` (31) | any-text absolute Windows path with an extension, 0.95 (`:284-292`). `path_has_extension` accepts any extension (`:587-593`). The text source is the window title or content text; which one is unverified. | Hub. An executable is not a work artifact. |
| `UTF-8` 22, `SHA-256` 12, `GPT-6` 8, `GPT-62` 7, `GMT-5` 6 | `ticket_key`: 2 to 10 uppercase letters, a dash, up to 6 digits, 0.85 (`:293-301`, `:616-629`) | False positives. |
| `#1` 9, `#2` 6 | `#n` next to an issue word (`fix`, `pr`, `merge`, `ref`, `patch`, …, `:158-162`), 0.85 (`:302-315`). The key has no repository in it (`:398-403`). The URL ref rule is ruled out because `browser_url` is always `None`. | Hubs with no project scope. |
| `C:/Program` 6 (repo) | Terminal working directory, 0.80 (`:366-383`). Whitespace tokenization cuts `C:\Program Files\…`. | Tokenization bug. |
| `leophir.com` 9 (repo) | Not a code-host token, so most likely the IDE workspace segment, 0.80 (`:351-361`). Unverified. | Plausibly legitimate (a workspace folder name). |
| `github.com/nicolasestrem/conveyor` 16 | any-text repository identity, 0.95 (`:275-283`) | Legitimate project. It must survive the fix. |
| `domain` | never produced (`capture_loop.rs:160`) | A domain-only rule would be a no-op. |

##### 1. Current spec text
- **Explicit, `§7h.4:1578-1581`:** "Sessions cluster into a `threads` row when they share **at least one** entity with `confidence ≥ 0.7`, and the gap … falls inside a **decaying window** … Beyond 30 days there is no cluster edge."
- **Silent on hubs.** The connected-component semantics (single linkage) are stated only in the code (`clustering.rs:3-17`).
- **Explicit, `§7h.4:1583-1586`:** clustering is deterministic, and "A thread whose membership would change is **rebuilt**". Any new rule must keep both properties.
- **Explicit, `§7h.2:1545-1549`:** "the confidence of the rule that produced it — the rule's own value." The numbers live in the P5 rule table (`docs/kickoffs/P5.md:70-84`), which is silent on exclusions.
- **Explicit, `§7h.1:1537`:** `ref` means "an issue/PR/ticket reference such as `#123` or `ABC-123`".

##### 2. Code anchors
- `clustering.rs:68` (`SEED_CONFIDENCE_MIN`).
- `:153-189` `seed_links`: has `entity_kind` and `canonical_name` available, so the rule can be implemented at this point.
- `:251-263`: joins every pair of sessions that share an entity.
- `:286-339`: seed ids, `cluster_key` and the dominant title (today tool.exe would title the single thread).
- Extraction anchors as in the table above.

##### 3. Proposed amendment text

**`03 §7h.4`, append (#163):**
> **Hub suppression (amended 2026-12, `06` #163).** An entity seeds cluster edges only while it is specific. Its strong document frequency `df(e)` is the number of distinct sessions in the clustering input holding a link to `e` at confidence ≥ 0.7. It must satisfy `df(e) ≤ max(HUB_DF_FLOOR, ⌊HUB_DF_SHARE × N⌋)`, where `N` is the number of input sessions with at least one strong link. `HUB_DF_FLOOR = 10` and `HUB_DF_SHARE = 0.5` are named constants of the clusterer, like 0.7, 7 d and 30 d (not settings, 0.4.5 D6). A hub keeps its entity row and its `session_entities` links: it still renders on sessions and still resolves in Ask (`§7i.1`). It does not join sessions, name a thread or enter a `cluster_key`. `df` is computed from the same input as the edges, so clustering stays deterministic for a given input and override set. An entity that becomes or stops being a hub between runs changes membership, and the affected threads are rebuilt (paragraph 2). Override-managed threads are unaffected (`§7h.5`).

**`03 §7h.2`, append (#164), and amend the P5 rule table:**
> The rule table's exclusion lists are closed constants of `crates/graph`:
> (a) the `ABC-123` rule rejects the prefixes `NON_TICKET_PREFIXES = {UTF, UCS, SHA, MD, GMT, UTC, GPT, ISO, RFC}`;
> (b) the absolute-path `file` rule rejects `NON_ARTIFACT_EXTENSIONS = {exe, dll, sys, msi, lnk}`, because an executable is an application, not a work artifact;
> (c) the terminal working-directory rule takes the whole path span (the title segment before ` - <shell>`, `PS <path>>` up to `>`, `cwd: <path>` to end of line), never a whitespace token, so a path containing spaces is never cut short;
> (d) a text `#<n>` (qualified or bare) carries 0.60. A number with no repository scope can exist as an entity but never seeds a thread. URL `/pull/<n>` keeps 0.95.

**Maintainer choices (recommended value in bold):**
- **U9.a hub rule:**
  - **document-frequency cap**;
  - kind restriction (`file` and `ref` never seed): too blunt, it drops legitimate IDE files and tickets;
  - assign each session to its single most specific entity (no chaining): a larger change to the `§7h.4` "at least one entity" rule;
  - `domain` alone does not seed: inert on this database.
- **U9.b constants:** **share 0.5, floor 10** / share 0.4.
  - At N ≈ 44, 0.5 gives a cap of 22: only `tool.exe` (31) is cut, and `UTF-8` (exactly 22) is left to fix (a).
  - At 0.4 the cap is 17: `UTF-8` is also cut, but `conveyor` (16) sits one session under it, which is fragile.
- **U9.c existing rows:**
  - **add a graph rules version that rebuilds the derived graph tables** (`§7h` intro: recomputable from frames). A version bump resets the backfill and re-extracts; insight rows go stale and are regenerated;
  - apply forward only, in which case the hub cap still covers `tool.exe` but `UTF-8` and the other bad `ref` rows remain.
- **U9.d `#n` scoping:** **demote to 0.60** / scope the key to `owner/repo#n` when the frame has exactly one repo (changes `normalized_key` semantics, so deferred).
- **U9.e `NON_TICKET_PREFIXES` is a closed list, and that is a trade-off.** A team whose real ticket keys use a listed prefix (for example `GPT-123` or `ISO-42`) loses those `ref` entities. **Accept the closed constant** (the Q5 false positives far outnumber such keys on this database) / drop `GPT` and `ISO` from the list and leave `GPT-6`/`GPT-62` to the hub cap (#163) / make the list a file-only setting (rejected: it asks the user to curate a list).

##### 4. Contract impact
- **Schema:** none.
- **Settings:** none (constants).
- **ts-rs, API, MCP:** no type change.
- **Behaviour:**
  - threads split, so `threads.id` and `cluster_key` change once on the first pass, and Work/Thread routes and saved Ask context referencing old thread ids see new ids;
  - thread-based insights (`thread_activity`, `resumption`) are marked stale and regenerated;
  - `thread_overrides` on managed threads keep their pinned membership.
- **The rebuild mechanism under U9.c is new code**, because the queue is the only backfill checkpoint (`store/src/graph.rs:1057`).
- **`CLAUDE.md`:** no hard rule touched.
- **U9 is independent of the U8 alias pass.**

##### 5. Verification a PR needs
- **`crates/graph` clustering tests:**
  - a star of 12 sessions sharing a hub plus two disjoint repo groups gives 2 threads, not 1;
  - the hub is not in any `cluster_key` or title;
  - boundary cases `df = cap` (still seeds) and `cap + 1` (does not);
  - the existing shuffle-determinism test with a hub present;
  - a hub's links are still persisted.
- **Extraction tests:**
  - `UTF-8`, `SHA-256`, `GMT-5`, `GPT-62` produce no `ref`, while `ABC-123` still does;
  - `C:\Users\x\AppData\Local\tool\tool.exe` produces no `file`, while `C:\docs\plan.docx` still does;
  - a terminal title `C:\Program Files\Foo - pwsh` gives the repo `C:/Program Files/Foo` and never `C:/Program`;
  - `fix #1` gives a confidence of 0.60.
- **evalfixture:** `ssv2c-evalfixture graph --db <fixture>` run twice prints identical counts, and the fixture's thread count is > 1.
- **Harness:** the P4 entity recovery and invention metrics do not regress.
- **Real DB (copy):** rebuild per U9.c, re-run Q5 and report the thread count and sizes. The completion line no longer reads `threads=1`.
- **Gate:** the full `CLAUDE.md` gate.

#### A165: U10 (row #165): UIA guard

**1. What the spec says today (silent, with two contradictions)**
- 03 never mentions the breaker. Its thresholds are a user-decided exception in `07`:104-106: "named constants, not settings… promote… only if real use shows the 3-bad-walks / 30-minute back-off is wrong". The evidence now shows that: 14 openings and walks of 2.5 s and 10.4 s.
- §8:1792 says "a 2× hard timeout guards a wedged worker". **Contradicted by the code:** the 2× timeout only bounds how long the capture loop waits (`crates/uia/src/lib.rs:175,207-236`). The worker keeps calling into the target app until its next checkpoint (`crates/uia/src/worker.rs:131-143,166-173`).
- §8:1798 says `uia_text_enabled` "hot-applies per frame". **Contradicted:** `src-tauri/src/lib.rs:2747-2748` says "Applied once at startup; a change requires an app restart", and §8:1748-1749 says `advanced.toml` is read at startup.

**2. Code anchors**
- Over-budget warning sampled 1 in 64, with no app name: `worker.rs:81-82,179-190`.
- Busy skips sampled: `lib.rs:48-50,160-167`.
- The worker `Request` carries no `app_hint`: `worker.rs:~41-45`.
- Breaker: `crates/uia/src/breaker.rs:22-25,103-160`, held in memory only at `src-tauri/src/lib.rs:2817,2831-2834`. Transition log: `:2772-2785`.
- Default `true`: `crates/traits/src/advanced.rs:166-167,188`.

**3. Proposed amendment**

§8, after :1895:
> **UIA walk guard (proposed 2026-12).** Every walk whose worker-measured wall time ≥ 1000 ms logs one unsampled `warn` with `app` (the frame's `app_hint`), `elapsed_ms`, `nodes`, `end` (`completed|error|cancelled`). Sampling stays only for sub-second over-budget walks and busy skips. Breaker escalation: the k-th opening for an app within a rolling 7 days lasts 30 min × 4^(k−1), capped at 7 days; 7 days without an opening drops one level. One walk ≥ 20 × `capture.uia_latency_budget_ms` (3 s at default) opens immediately. State persists in internal KV row `uia.breaker_state` (JSON `{app:{level,open_until_ms,last_opened_at}}`; not typed `Settings`, not ts-rs, pattern of `app.tray_toast_done`), loaded at start, written per transition; a corrupt row is dropped with `warn`. Thresholds remain named constants (`07` #92 amended).

Fix §8:1792: "…the 2× hard timeout bounds the capture loop's wait; the target app's UI thread is bounded only by per-call COM timeouts and in-walk checkpoints."

Fix §8:1798 to match the code ("read at startup"), or change the code. Your call.

**Decision for you:**
- **Recommended:** keep the default `true` and ship the guard now. Settle the default with the kickoff §3 two-day trial against a stated pass mark: if stutter disappears with UIA off and OCR text is acceptable on the top 10 apps, flip the default to `false`.
- Alternatives: flip to `false` now, or add a file-only allowlist key `capture.uia_apps` (empty = all). I don't recommend the allowlist, because it asks the user to curate a list.

**4. Contract impact**
- Schema: none.
- One internal KV marker, documented in the §8 internal-marker paragraph at ~1887.
- No HTTP or IPC change. No `ts-rs` change unless you pick the allowlist.

**5. Verification**
- Pure `breaker.rs` tests: escalation, decay, cap, one-strike; plus a pure slow-walk predicate.
- KV round trip on an in-memory store.
- Windows, 48 h: every walk ≥ 1 s is logged with its app; after a restart, a previously tripped app stays open. Compare the count of walks ≥ 1 s per day before and after.

#### A166: U11 (row #166): storage bounds

**1. What the spec says today (contradictory and silent)**
- §8:1833 `storage.retention_days | 0 = keep | … any other value prunes older frames.` This contradicts:
  - the code default of 30, images only (`crates/traits/src/ipc.rs:641-644`, `src-tauri/src/lib.rs:2442-2446`);
  - §7f.6:1239 `retention_scope: "images_only"`;
  - `06` #33 (open).
- §8:1832 `storage.max_width 1280` vs code `0`, native width (`ipc.rs:638-640`, `06` #33).
- §4:216 still says "relative path to JPEG".
- §5:603-604 "Capture / OCR / storage never throttle — they are structurally outside the worker pool" and §7h.7:1620-1622 "capture, OCR and storage never wait on a graph job". **Both are contradicted** by the single shared store mutex (`crates/store/src/lib.rs:63-71,262-274`).
- Silent: no size cap, no free-disk guard, no pruning of `done` jobs (§4:384 just lists the states), no OCR timeout, and §12:2463 only says "DB busy → WAL + bounded retry".

**2. Code anchors**
- Capture path: OCR, encode and three separate writes, all awaited in line (`crates/kernel/src/capture_loop.rs:130-216`).
- OCR has no timeout: blocking `recv` (`crates/ocr/src/lib.rs:83-101`).
- Retention: `src-tauri/src/lib.rs:66-67,2415-2484`.
- **Pruning hazard:**
  - The graph rebuild's resume point is `SELECT MAX(frame_id) FROM jobs WHERE kind='graph_extract'` (`crates/store/src/graph.rs:1024`), which `crates/kernel/src/graph_backfill.rs:71-125` uses to decide what is left to extract.
  - Pruning `done` rows moves that point backwards, and the whole history gets re-extracted.
  - `done_extract` (`graph.rs:1030-1035`) and `JobStats.done` (`jobs.rs:247`) would also change meaning.
  - Vision dedup only looks at `pending/running/dead` (`crates/store/src/records.rs:705-710`), so it is safe.

**3. Proposed amendment**

§8:1833, replace the row (this resolves that part of `06` #33):
> `storage.retention_days` | `30` | UI | Data | Days before a screenshot is deleted and its frame degrades to text (row, raw/content text, line spans, embeddings kept; `image_purged=1`); `0` keeps screenshots. Retention never deletes rows.

§8, add file-only rows:
- `storage.max_frames_gb` | `100` | Clamp 0..=10000, `0` = no cap. The hourly sweep measures the frames directory once and degrades the oldest screenshots (retention path) until usage is ≤ 90 % of the cap.
- `storage.min_free_gb` | `5` | Clamp 1..=1000. Checked at every heartbeat. Below it, capture stores nothing (skip `low_disk`), `readiness.capture = error` "low disk space", one toast; the sweep degrades the oldest screenshots first. Resumes automatically at the threshold + 1 GiB.
- `jobs.done_retention_days` | `7` | Clamp 1..=365.
- `capture.ocr_timeout_ms` | `15000` | Clamp 1000..=120000. On timeout: drop the frame (skip `ocr_timeout`), `warn`, and respawn the WinRT OCR STA worker if it is still unanswered.

§5, add:
> **Done-job pruning.** The hourly sweep deletes `state='done'` jobs with `updated_at` older than `jobs.done_retention_days`, ≤ 5000 rows per transaction. Never `pending|running|failed|dead`. Exempt the `graph_extract` row holding `MAX(frame_id)` (the `§7h.6` checkpoint) until that cursor moves to a dedicated internal KV row. `JobStats.done` then means "done within retention".

§4 prose, after :206:
> **Connections.** One writer connection behind the store mutex and one reader connection (`PRAGMA query_only=ON`, same pragmas, sqlite-vec registered) behind its own mutex. Read-only Store methods (search, history/report pages, coverage, stats, health snapshot) use the reader; writes and read-your-write reads use the writer. No read transaction is held across an await. The capture path's frame insert, OCR insert and `embed_text` enqueue commit in one writer transaction.

A second connection removes only reader-versus-writer contention. Background writes still take the single writer: for example `graph_apply_thread_plan` (`crates/store/src/graph.rs:851`) applies a whole thread plan in one writer transaction, and the capture insert waits for it. So the reader alone does not make §5:603 and §7h.7:1621 true. Add to §4 prose:
> **Bounded background writes.** A writer transaction opened by background work (graph extraction, backfill, clustering and normalization; the insight pass; session vectors; retention and done-job pruning) commits in chunks whose hold time stays within `BACKGROUND_WRITE_HOLD_MS = 250` (a named store constant), releasing the writer between chunks. A plan that must appear atomically to readers (a thread plan) is staged and switched in one short final transaction. Capture's transaction is never chunked.

and amend §5:603 and §7h.7:1621 from "never wait" to: "Capture, OCR and storage are outside the worker pool and never wait on a background **job**; their writes wait at most one bounded background write transaction (`BACKGROUND_WRITE_HOLD_MS`)." Fix §4:216 to say WebP.

**Decisions for you (recommended option first):**
- (a) Cap default 100 GB. At 1–5 GB/day with 30-day retention, only the heaviest days are affected. Alternative: `0`.
- (b) Low disk: pause capture. Alternative: store text-only rows.
- (c) Don't change the encoder (lossless, native width) in U11. Settle `06` #33's `max_width` separately, after measuring bytes/day at 1920 vs native on your monitors.
- (d) No frame-row retention and no auto-VACUUM. Changing `auto_vacuum` would be a baseline edit plus a `schema_version` 16 bump. First measure what fills the 2.39 GB on a copy: `SELECT name, SUM(pgsize) FROM dbstat GROUP BY name ORDER BY 2 DESC LIMIT 15;`
- (e) No new `jobs(state, updated_at)` index. The `idx_jobs_ready` state prefix is enough for an hourly sweep. Adding the index would be a baseline edit plus a version bump.
- (f) Capture versus background writes: **bounded wait** (chunked background writer transactions under `BACKGROUND_WRITE_HOLD_MS = 250`, guarantee reworded as above). Alternative: keep the absolute "never waits" by moving capture to its own database file, which is a schema and backup-layout change and is not recommended. The thread-plan staging step is new store code either way.

**4. Contract impact**
- Schema: none, if you take (d) and (e).
- Settings: four file-only keys. The `CaptureAdvanced` binding changes, plus a new `[storage]`/`[jobs]` advanced section and its bindings. The §8:1748 count sentence changes. The 26-key UI ceiling is untouched.
- Health `disk` fields and the `low_disk`/`ocr_timeout` reasons (U3).
- No HTTP route change. Coverage `retention_scope` stays `images_only`.
- UI: the existing toast and readiness surfaces.

**5. Verification**
- Store tests:
  - pruning leaves `graph_backfill_status().cursor` unchanged;
  - `pending/running/failed/dead` rows survive;
  - batch boundaries are correct;
  - a reader query completes while a writer transaction is held;
  - `query_only` rejects writes;
  - writer versus writer: while a large `graph_apply_thread_plan` (thousands of memberships) and an insight pass run, a concurrent capture-path transaction (frame, OCR and `embed_text` enqueue) waits at most `BACKGROUND_WRITE_HOLD_MS` plus a stated margin, measured over many iterations (report p50/p99/max);
  - a staged thread plan is never visible half-applied to a reader.
- Free disk through a probe seam (the kernel forbids `unsafe`): pauses below the threshold and resumes with hysteresis.
- Cap sweep degrades oldest-first.
- A fake `OcrProvider` that never returns: the frame is dropped, the loop continues, the reason is counted.
- Windows: a small VHD filled with `fsutil file createnew`; a one-time prune of the existing ~127k `done` rows without capture stalls; heartbeat `stored` holds steady during a vision batch and during a full graph re-cluster on the real DB copy.
