# 06 - Patch Plan

v0.4.8 (tag `v0.4.8`) closes row #170 (launch-at-login, PR #192), archived at
`specs/archive/06_PATCH_PLAN.v0.4.8.md`. v0.4.7 carries the 0.4.6 stabilisation run (never tagged on its own), the memory-pressure relief
(#175), the dev-only `evalfixture` work (#179, #180) and the 2026-12 reliability arc (U0 #184, U1
#185, U2 #187, part 2 PR #189). Every row they closed (#42, #150–#168) and the approved amendment
texts A157–A166 are archived at `specs/archive/06_PATCH_PLAN.v0.4.7.md`; the v0.4.5 arc is at
`specs/archive/06_PATCH_PLAN.v0.4.5.md`. Rows still open are carried forward here: `## Still open
from earlier arcs` was re-checked against the v0.4.5 tree (`9c45ae8`, #172) on 2026-11-09. New rows
start below.

## 2026-12-27 CSS selector parser update

The CSS selector parser update targets Dependabot #63. The candidate selects
7.2.1 and passes the UI lint, test, and production build gates.

## Still open from earlier arcs

| # | Priority | Issue | Source (spec §, file:line) | Fix | Status |
|---|---|---|---|---|---|
| 15 | P5 | **Upstream llama.cpp multimodal host-memory leak (build 9842).** ~149 MB committed host RAM leaked per vision inference; VRAM flat. Mitigated locally by the `sidecar.recycle_*` valve (recycle at a committed-RAM ceiling). Real fix requires a newer bundled `llama-server` build. | `07` #72; `specs/03_MASTER_PRODUCTION_SPEC.md §8`; `crates/inference` sidecar lifecycle | **Open (upstream).** Local mitigation shipped (`sidecar.recycle_enabled` default true, `sidecar.recycle_rss_mb` default 0=auto). Upgrade the bundled llama-server build when a fix lands upstream; re-run the 60-frame isolated test to confirm RSS stays flat. | open — owner: maintainer (upstream). Status 2026-11-09: still open — the installer now resolves the newest upstream release instead of a pinned 9842 (`crates/inference/src/download.rs:119-121`, fallback asset `b11739` at `:136`), but no 60-frame RSS re-run is recorded anywhere, `07` #72 (`:281`) still says "re-run the 60-frame test when it lands", and the valve still ships (`crates/kernel/src/settings.rs:449-450`, `03` §8 `:1825`). status unverified: no RSS measurement taken in this pass. Gap close (2026-11-09): the leak itself is untouched — the new level-2 relief and the embedder idle-unload only shorten how long a leaky process or session stays resident. Retest 2026-12-07 (reliability U7, `05`): on build 12629 (installed) the vision sidecar grew 180.9 MB per request (164.0 after warm-up) over 33 requests; `--parallel 2` and CPU-only gave the same slope. The growth is llama-server's host-RAM prompt cache (`--cache-ram`, default 8192 MiB), not an unbounded leak: with `--cache-ram 0` the slope is 1.0 MB per request over 120 requests at the same speed (1.62 s vs 1.66 s). The vision lane now launches with `--cache-ram 0` when the binary lists the flag (`7848ed4`, ruled 2026-12-07, `03 §6`, PR #189); the recycle valve stays as the backstop. Live in an isolated profile: the capability probe reports `cache_ram: true` and 21 vision requests logged no prompt-cache growth line. The newest release, `b11739` and the CUDA build were not measured (downloads refused in that session). Build-pin decisions move to #169. |
| 23 | P3 | **PDH `\GPU Engine(*)\Utilization Percentage` is blind to the sidecar's Vulkan compute** on this NVIDIA box: ~1–2 % summed across all engines while `nvidia-smi` reads 80–100 % during vision inference. `crates/sysmon`'s GPU pressure probe uses exactly these counters, so the 0.2.1 enrichment throttle's GPU arm (`throttle.gpu_enter_pct`) can never engage for the workload it was built to throttle — `gpu_monitored=true` yet effectively unmonitored. CPU arm unaffected. Found while profiling `05` Pass 3 (v0.3.1 archive). | `crates/sysmon` (PDH probe); `03 §5` (throttle contract) | Not a 0.3.1 item (no new subsystems — D8). Future arc: NVML-based probe or per-`engtype` counter audit on Vulkan workloads. | open — owner: maintainer (future arc). Status 2026-11-09: still live at `9c45ae8` — PDH probe unchanged (`crates/sysmon/src/gpu.rs:99`, crate untouched since 0.2.1 #46, no NVML in history), sidecar still ships Windows x64 Vulkan llama.cpp (`crates/inference/src/download.rs:4`), GPU throttle arm still consumed (`crates/kernel/src/throttle.rs:89`). Gap close (2026-11-09): re-measured and refined — the sidecar's Vulkan work is filed under `engtype_3d` alone (max 25.5 %), `compute 0/1` read 0 % for that pid, and the PDH sum peaked at 37.6 % against `nvidia-smi` 96 % (≈2.6× under-report), so `gpu_enter_pct = 90` is unreachable during real vision inference. NVML was proved usable on this box without bundling anything (`nvmlInit_v2` rc 0, `nvmlDeviceGetHandleByIndex_v2` rc 0, `nvmlDeviceGetUtilizationRates` rc 0 → 12 % / 7 %). Options and the measurement are in `07` "Maintainer decisions"; no implementation on this branch. |
| 29 | P2 | **Density is a Settings choice with no key (found writing the P2/P7 kickoffs).** `UI_REFERENCE §8` says the `compact` density token is "a choice in Settings", but the `03 §8` settings v2 table has no density key and the ceiling of 25 UI keys is closed, so P7 has nothing to bind the control to. | `UI_REFERENCE §8`; `03 §8`; `07` "Maintainer decisions" (density) | Maintainer picks one: add a density key as a 26th UI key (breaking the ceiling), treat density as an `advanced.toml` value P7 shows read-only under Advanced, or drop the user-facing choice and keep `comfortable` fixed. | open — owner: maintainer. Status 2026-11-09: still open — `specs/UI_REFERENCE.md:396` still promises "`compact` is a choice in Settings", `03 §8` still carries no density row (a grep for "density" in `specs/03_MASTER_PRODUCTION_SPEC.md` finds only the unrelated `focus_min_density`), P10 added no control (archive #142), and `07`'s "Maintainer decisions" section records that the density gap stays open and unchanged. |
| 30 | P3 | **`03 §4` does not describe the as-built v13 baseline.** Ten differences, all verified by grep against the dump: `ocr_text` / `ocr_text_fts` still declared though v3 dropped them; `frames.image_purged` missing; `frames.session_id` shown as an `ALTER` instead of a column; `text_spans.line_index` missing; `embeddings` UNIQUE(frame_id, chunk_index) missing; `frame_text_raw_fts` and its three triggers only in prose; `report_runs` / `report_deliveries` / `report_files` and their four indexes absent; `idx_jobs_frame_kind_state`; `idx_frames_image_retention`; the `jobs.kind` comment still lists `embed_image`. | `03 §4`; `crates/store/src/schema.rs`; `crates/store/tests/p3_schema_parity.rs` | The baseline was cut from the as-built dump, so code and behaviour are correct and the twenty parity checks pass. P3 added a parity test that pins every section 4 declaration against `BASELINE_SQL` plus these documented deltas, so drift now fails a test instead of going unnoticed. §4 still needs one documentation pass to restore the omitted DDL; recorded rather than silently edited, because the spec is the contract other phases read. | open — owner: maintainer (the `03 §4` documentation pass). Status 2026-11-09: still open, every listed difference intact — `ocr_text`/`ocr_text_fts` declared at `specs/03_MASTER_PRODUCTION_SPEC.md:233-241`, no `image_purged` and no `idx_frames_image_retention`, `session_id` still an `ALTER` (`:359`), no `line_index`, no `UNIQUE(frame_id, chunk_index)`, no `frame_text_raw_fts`, no report DDL or indexes, no `idx_jobs_frame_kind_state`; the drift is test-pinned by `crates/store/tests/p3_schema_parity.rs` and named in `crates/store/src/schema.rs:44-47`. |
| 32 | P3 | **The rebuild carry set is wider than the kickoff list.** `text_spans`, `vision_analysis`, `tags` / `frame_tags` and `report_deliveries` are carried, because dropping them would delete OCR span geometry, paid vision output, user tags and pending report deliveries. The kickoff's list did not name them. | `crates/rebuild/src/lib.rs` `CARRY_TABLES` | Maintainer confirms the wider set, or names the tables to drop. The copy is generic, so a table move is one line and no data path changes. | open — owner: maintainer. Status 2026-11-09: still open — `CARRY_TABLES` still carries all thirteen tables, the five unnamed ones included (`crates/rebuild/src/lib.rs:59-73`), and `07`'s "Maintainer decisions" section still lists the carry set as an open P3 outcome question for the maintainer. |
| 33 | P3 | **Three `03 §8` defaults disagree with the as-built code,** and P3 kept the code value because behaviour preservation is the stronger rule: `storage.max_width` table 1280 vs code 0 (native, no downscale), `storage.retention_days` table "0 = keep" vs code 30, `text.chrome_suppress_min_seen` table 12 vs code 4 (the code comment records a deliberate audit lowering). | `03 §8`; `crates/traits/src/ipc.rs` | Maintainer decides per row: correct the table to the code (recommended for all three, since each code value is documented as deliberate) or change the code, which changes a user-visible default. | open — owner: maintainer. Status 2026-11-09: still open and unchanged — `03 §8` still reads `1280` (`:1832`), `0` = keep (`:1833`) and `12` (`:1836`) against code defaults `0` (`crates/traits/src/ipc.rs:640`), `30` (`:644`) and `4` (`crates/traits/src/advanced.rs:321`); `07`'s "Maintainer decisions" section still carries it. 2026-12-07 (`06` #166, PR #189): the retention part is resolved by the new `storage.retention_days` row in `03 §8` (A166); the `max_width` part stays open (A166 decision c). |
| 64 | P7 | **The kickoff's destructive Data actions do not all exist.** `P7.md` requires "data export and history deletion in Data" behind a confirm dialog; `export_data` exists, but a grep of `src-tauri/src` for `delete_history\|wipe\|purge_history\|clear_history` returns nothing, so history deletion would need a new IPC command (`crates/`/`src-tauri/`, outside P7). | `docs/kickoffs/P7.md` stop conditions; `src-tauri/src/lib.rs` command registry; `ui/src/lib/ipc/commands.ts` | **Maintainer 2026-11-05: export only.** Data ships the confirmed export plus the two storage rows; history deletion is recorded as needing a command (owner: maintainer) — no stub, no disabled button. | deferred — owner: maintainer (the missing command). Status 2026-11-09: still deferred — Settings · Data renders only the export row (`ui/src/routes/settings/Data.tsx:62`), the registry holds `export_data` and no delete/purge command (`src-tauri/src/lib.rs:1763`), and a grep of `src-tauri`, `crates` and `ui/src` for `delete_history` finds nothing. |
| 96 | P8 | **`insight_evidence` cannot reference a report.** `03 §7j.2` allows `kind='report'` with "`ref_id` is the referenced row's id", but `insight_evidence.ref_id` is `INTEGER` while `report_runs.run_id` is a `TEXT` UUID — so `open_loop`'s "an open question from a weekly synthesis" has no legal evidence id. | `03 §4` (`insight_evidence`, and no `report_runs` DDL at all); `crates/store/src/schema.rs:348,413-414`; `03 §7j.1`/`§7j.2` | **Maintainer 2026-11-06: defer the source, do not change the schema.** `open_loop` derives from unresolved marks and abandoned threads; `EvidenceKind::Report` stays in the enum (the DDL `CHECK` lists it) but no generator emits it. A first-class report reference needs a `03 §4` amendment (owner: maintainer). | deferred — owner: maintainer (the `03 §4` amendment). Status 2026-11-09: still deferred — `ref_id` is still `INTEGER NOT NULL` (`specs/03_MASTER_PRODUCTION_SPEC.md:496`, `crates/store/src/schema.rs:349`) against `report_runs.run_id TEXT PRIMARY KEY NOT NULL` (`crates/store/src/schema.rs:416`), and `'report'` is still in the kind CHECK (`:495`). |
| 115 | P9 acceptance (ergonomic, deferred) | **The split dialog's confirm button sits after every member row in tab order.** The dialog is 217 member checkboxes followed by `Cancel`/`Split N sessions` inside a focus trap, so reaching the confirm from the first row needs 217 Tabs forward; Shift+Tab twice wraps backwards from the first row to the footer. The dialog is operable — the walk completed it both ways — but the forward path is unusable on a large thread. | `ui/src/components/intelligence/threadOverrides.tsx` (`SplitThreadDialog`); `ui/src/components/primitives/Dialog.tsx:17` (the trap's focusable selector) | **Deferred to P10.** A fix is either a roving tabindex over the row list — a list pattern `UI_REFERENCE §2` does not define, and the reason `RadioGroup`/`Segmented` own their own roving behaviour — or moving the actions above the list, which changes the dialog's visual order everywhere it is used. That is a pattern decision, not an acceptance fix; the mitigation used in the walk (Shift+Tab from the first row) is recorded in `05`. | deferred — owner: none recorded (P10 shipped without it). Status 2026-11-09: still deferred and unchanged — `SplitThreadDialog` still passes its `actions` footer after the member list (`ui/src/components/intelligence/threadOverrides.tsx:296-320`) and the list carries no roving tabindex (no `tabIndex`/roving code in the file). |
| 116 | P9 acceptance (cross-phase, owner: P6) | **A turn whose provider never answers stays open indefinitely.** With inference attached but no answer weights present, `answer_provider()` returns `Some`, so the turn is created, planned and streamed — and the stream then emits nothing: no token, no `citations`, no `done`, and no `error`. The UI renders `Reading…` with a working `Stop answering`; `Stop` produces the documented failed state (`1 turn has no answer yet` + `No answer was recorded for this turn.` + `Retry`). Nothing in the delta protocol lets the UI tell "slow" from "dead": `AnswerDelta` has no timeout and the relay ends silently when the channel closes. | `ui/src/lib/ipc/useAskConversation.ts:93-124`; `crates/kernel/src/ask.rs:111-140`; `src-tauri/src/lib.rs:597-608` (`relay_answer_deltas`); observed live in `05` | **Not fixed here; recorded with the phase that owns the stream.** The UI already treats a stream that closes without `done` as unfinished and the persisted row (`answer IS NULL`) as the record, so the fix belongs upstream — an `error` delta when the provider cannot start generating, or a first-token deadline — and the existing `case "error"` plus the failed-turn rendering handle it with no UI change. | open — owner: P6 / ask stream. Status 2026-11-09: open, partly addressed — terminal-error paths now exist (`crates/inference/src/answer.rs:281-290` sends `AnswerDelta::Error` on any setup or stream failure, and `crates/kernel/src/ask.rs:543-566` sends one when the provider returns `Err` without streaming), but no first-token deadline exists (`crates/kernel/src/ask.rs:636` is still the only timeout, a 250 ms cancel grace). status unverified: the live "no answer weights" stall was not re-observed. Status 2026-11-10: **blocked on a spec decision** (`0.4.6` stabilisation run, item 2). The surviving non-terminal path is confirmed at this base: the forwarder's whole wait is a two-arm `select!` on consumer-closed and `prx.recv()` with no elapsed-time arm (`crates/kernel/src/ask.rs:466-476`), and with no answer weights `AnswerSidecar::ensure_spec` enters the unbounded first-use download (`crates/inference/src/answer.rs:94-113`), so nothing terminal is ever emitted; the 30 s connect and per-chunk idle timeouts apply only after the streaming request starts (`crates/inference/src/client.rs:32-33`, `:305-326`). A provider that returns `Ok` after zero deltas would today synthesize `Citations` + `Done` and persist an empty answer (`crates/kernel/src/ask.rs:543-616`), unreachable only because the sole production provider always sends a terminal delta first. No code changed, because the closure needs a bound the specs never give (`03 §7i` defines no turn deadline; `03 §8` forbids a hardcoded threshold and the Settings key set is a closed 26-key ceiling). The question that blocks it, with the three sub-decisions and the threshold's required home, is logged in `specs/07_KNOWN_GAPS.md` under `06` #116. |
| 137 | P10 | **`Expander` has live importers, contrary to the kickoff.** The kickoff deletes it because "P7 has replaced it, and nothing else imports `Expander` today"; at this base `/ask` imports it (P9) and both dev gallery routes do, and `UI_REFERENCE §5`'s own `Expander` note names only the gallery — the note was true when P7 deleted the single-file `Settings.tsx`, and P9's Ask panel brought a third importer afterwards. Deleting it breaks `/ask`, `/kitchen` and `/kitchen/primitives`, none of which is a P10 path. | `docs/kickoffs/P10.md` "One primitives-path deletion"; `specs/UI_REFERENCE.md:322`; `ui/src/routes/Ask.tsx:45,582,696`; `ui/src/routes/Kitchen.tsx:20,306,322`; `ui/src/routes/KitchenPrimitives.tsx:24,152,161,232`; `ui/src/components/primitives/index.ts:13` | **Kept, not deleted** — the kickoff's own fallback applies ("If a screen still imports it after your refont, keep it and record why in `specs/07_KNOWN_GAPS.md`"). Nothing in `ui/src/components/primitives` is touched, the barrel line stays, and `Ask.tsx`/`Kitchen*` are not edited. The removal belongs to the phase that removes Ask's last use; recorded with that owner in `07` P10 (deferrals). | deferred — owner: the phase that removes Ask's last use. Status 2026-11-09: still deferred — `Expander` is unchanged and still imported by the three named files (`ui/src/components/primitives/Expander.tsx:41`, barrel `ui/src/components/primitives/index.ts:13`, `ui/src/routes/Ask.tsx:46`, `ui/src/routes/Kitchen.tsx:20`, `ui/src/routes/KitchenPrimitives.tsx:24`). **2026-11-10 (0.4.6 stabilisation, item 6): recorded as unremovable at this base, no code changed.** `Expander` has four live references: it is re-exported by the primitives barrel (`ui/src/components/primitives/index.ts:13`), used twice by the Ask scope panel (`ui/src/routes/Ask.tsx:46,593-707`), once by the dev gallery (`ui/src/routes/Kitchen.tsx:20,306-322`) and three times by the gallery specimens (`ui/src/routes/KitchenPrimitives.tsx:24,152-179,232-239`). `KitchenPrimitives` is not dead: `Kitchen.tsx:39` imports `KitchenGallery` from it, and the only dev route is `/kitchen` (`ui/src/app/router.tsx:84-86`). The kickoff's "nothing else imports it" premise was true when P7 deleted the single-file `Settings.tsx`, before P9's Ask panel landed. |
| 138 | P10 | **`ui/src/components/icons.tsx` has six unowned importers.** The kickoff deletes it "when it has no importers left". It has 19: 13 in P10 paths (4 routes, 5 domain components, 4 overlay files) and six that are not — `app/nav.ts` (P7's nav data), `shell/StatusRail.tsx` and `shell/useShellCommands.ts` (P7), `routes/Work.tsx`, `routes/Thread.tsx` and `routes/Insights.tsx` (P9). The v2 glyph set is a different module, `ui/src/components/primitives/icons/`, which the primitives import as `./icons`. | `docs/kickoffs/P10.md` "Delete dead components"; `specs/UI_REFERENCE.md:24`; `ui/src/app/nav.ts:24`; `ui/src/components/shell/StatusRail.tsx:15`; `ui/src/components/shell/useShellCommands.ts:30`; `ui/src/routes/Work.tsx:48`; `ui/src/routes/Thread.tsx:44`; `ui/src/routes/Insights.tsx:44` | **Kept whole; no half-migration.** The importer-free condition is false, and converting only the 13 owned call sites would leave the file half-alive (and the `nav.ts` glyph imports are P7's data). Nothing in it is edited; the file and its importers are recorded with the owner of the conversion in `07` P10 (deferrals). | deferred — owner: the owner of the glyph conversion. Status 2026-11-09: still deferred — `ui/src/components/icons.tsx` is present (12 importing files) and the six unowned importers are still live: `ui/src/app/nav.ts:24`, `ui/src/components/shell/StatusRail.tsx:15` and `useShellCommands.ts:30` (both via `"../icons"`), `ui/src/routes/Work.tsx:48`, `Thread.tsx:44`, `Insights.tsx:44`; the v2 set is still a separate module at `ui/src/components/primitives/icons/index.tsx`. **2026-11-10 (0.4.6 stabilisation, item 6): recorded as unremovable at this base, no code changed.** `ui/src/components/icons` has 27 importing files: the primitives barrel consumers (`Badge`, `Button`, `Checkbox`, `Chip`, `Combobox`, `Dialog`, `ErrorState`, `Expander`, `ListRow`, `Select`, `Sheet`, `Slider`, `Spinner`, `Table`, `Toast`), the shell and nav (`app/nav.ts:24`, and the shell files the row already lists), the overlay set (`FlowOverlay.tsx:16`, `MarkToast.tsx:14`, `OverlayAsk.tsx:4`, `WhereWasIStrip.tsx:10`) and the routes `Deck`, `Insights`, `Moment`, `Recall`, `Session`, `Thread`, `Work`. It is not the v2 glyph module; that is `ui/src/components/primitives/icons/`. |
| 143 | P10 | **The `get_insights` removal is assigned to P10 by P9 but needs files the kickoff forbids.** P9's #112 left the command, the `insights_summary` aggregate, the IPC type and its two store tests alive because `routes/Deck.tsx` still reads them for its enrichment line, and named P10 as one owner of the removal. Removing them means editing `src-tauri/src/lib.rs`, `crates/traits/src/contracts.rs`, `crates/store/src/lib.rs` and two store tests — and the kickoff lists "`crates/` (P5, P6, P8)" as not P10's, with a stop condition for exactly that. | `06` #112; `docs/kickoffs/P9.md:164-169`; `ui/src/routes/Deck.tsx:29,72`; `src-tauri/src/lib.rs` (command registry); `docs/kickoffs/P10.md` "You own these paths", "Not yours", Stop conditions | **Recorded as a gap, not as work.** Deck's refont keeps the enrichment line on the same read (`useInsights(today, TODAY_BUCKETS)`), so the call stays live and nothing is left half-migrated; the removal, carrying the trait default, the store impl and its two tests, belongs to the next backend phase. No stub, no disabled control, no dead code introduced. | deferred — owner: next backend phase. Status 2026-11-09: still deferred — `get_insights` is still a registered command (`src-tauri/src/lib.rs:1175`, `:1738`), still exposed (`ui/src/lib/ipc/commands.ts:215`) and still read by Deck for its enrichment line (`ui/src/routes/Deck.tsx:72,104-105`). **2026-11-10 (0.4.6 stabilisation, item 5): recorded as unremovable at this base, no code changed.** The removal condition (no live importer) is false: `getInsights` is the only caller of the IPC wrapper (`ui/src/lib/ipc/commands.ts:211-215`), the `useInsights` query wraps it (`ui/src/lib/ipc/queries.ts:303-311`), and `routes/Deck.tsx:29,72` reads it on mount for its enrichment line. The `insights_summary` aggregate and its two store tests therefore still have a live consumer, so deleting the command, the contract type or the aggregate would break the Deck. The P10 ownership dispute is unchanged and the row stays open for whoever owns all four paths. |
| 149 | P10 | **`§4`'s Settings · Data empty cell names a string the product has never rendered.** The row reads `no saved reports → "Nothing saved yet" (the section still explains setup)`; the shipped arm is *"No reports yet. Choose dates to run a report or enable a daily or weekly schedule."* (`ui/src/components/domain/MemoryPanel.tsx:612`), and there is a second, unlisted arm — *"No reports for this filter."* (`:341`). The divergence is not P10's: the string arrived with the memory-reports feature in `be36f61` (#122), while the `§4` row was written fresh for 0.4.5 in `e27f42c` (#150), so the contract was authored against copy that was already different. | `specs/UI_REFERENCE.md:238`; `ui/src/components/domain/MemoryPanel.tsx:341,612`; `git log -S` on both strings | **The premise holds and the contract is the side that is wrong, but the fix is a copy decision, not a refont.** P10 restyles the panel and does not rewrite user-facing copy: the implemented strings stay, the matrix cell in `05` quotes what actually renders and names the `§4` string it does not match, and adopting "Nothing saved yet" (or changing `§4` to match the shipped copy) is the maintainer's call. Recorded here so the matrix cannot be read as proof that the contract's string exists. | open — owner: maintainer (copy decision). Status 2026-11-09: still open — `specs/UI_REFERENCE.md:238` still carries the `"Nothing saved yet"` cell while the two shipped arms are unchanged (`ui/src/components/domain/MemoryPanel.tsx:612` and `:341`). |

## Added by the 2026-12-06 reliability arc (`docs/kickoffs/RELIABILITY-2026-12.md`)

Rows #154–#168 ship in v0.4.7 (archived with their A-blocks) and row #170 in v0.4.8. Row #169 stays open.

| # | Priority | Issue | Source (spec §, file:line) | Fix | Status |
|---|---|---|---|---|---|
| 169 | P3 | **U7: pin the llama.cpp build.** The sidecar is not pinned: `crates/inference/src/download.rs` takes the newest release asset, with `b11739` as the fixed fallback, so a measured behaviour (the build-9842 growth in #15, the prompt-cache growth on 12629) holds only for the build it was measured on. | `06` #15, `07` #72; `crates/inference/src/download.rs`; `05` 2026-12-07 U7 | Decisions, recommended option first: (1) pin: stay on newest-with-fallback; the growth on 12629 is a cache setting, fixed by `--cache-ram 0`, so a pin is not needed for it; revisit the pin separately. (2) flag: `--cache-ram 0` on the vision lane, capability-probed, no measured speed cost; the answer lane keeps the default. (3) how a pin would be updated later: a constant in `download.rs` reviewed per release, versus newest-with-fallback as today; no recommendation until (1) changes. (4) CUDA build: not measured; a second download path (NVIDIA-only asset) is new scope under the Rust-only ML runtime rules; no recommendation. | open — maintainer decision on the pin (1, 3, 4); not implemented. The flag (2) was decided 2026-12-07 and is implemented on `feat/reliability-arc-2`, PR #189 (`7848ed4`). |
| 171 | P3 | **A kernel test flaked on CI.** `run_to_completion_logs_one_post_cluster_line_and_the_second_pass_repeats_it` captured no completion line (`left: []`) on `main` `262a8bf` and on PR #193; `595d8a9` had not fixed it. `tracing-core`'s single-dispatcher path cached the callsite as disabled when another test thread reached it first. | `crates/kernel/src/graph_backfill.rs` `test_support::capture_scope`; `tracing-core` 0.1.36 `src/callsite.rs`; `05` 2026-12-07 | Keep a second live `tracing::Dispatch` for the capture scope (the `graph_cluster` pattern). Test only. | fixed — 2/30 failed before, 0/60 after at `--test-threads=32`. |

## 2026-12-27 dependency maintenance

| # | Priority | Issue | Source | Fix | Status |
|---|---|---|---|---|---|
| 172 | P1 | The desktop updater resolves `zip` 4.6.1. | Dependabot #45–47, `03` §11b | Upgrade `tauri-plugin-updater` to 2.14.1 and keep the resolver on the Tauri 2.12 series. The updater and inference share `zip` 9.9.0. | Candidate fix. Locked Cargo resolution verified. Windows CI build and test passed on `3d10b14` (Actions run 52147796730). A signed old-to-new update installation has not been observed (`07`). |

## 2026-12-30 report quality arc, Part 1 (approved, in progress)

The maintainer approved the arc's design on 2026-12-30: repair the report step first, a report
writer chosen from a model server on this PC later (its own amendment), two extra report types
after that. The rows and A167 below are the Part 1 amendment. **The maintainer approved A167 on
2026-12-30** with the recommended answer, (a), to each of Q1 to Q8, including the cap of 10 lines, the
`## Log` target for promoted lines and code-written headings. Pushing the finished work, the PR and
the merge each still need the maintainer's word.

| # | Priority | Issue | Source (spec §, file:line) | Fix | Status |
|---|---|---|---|---|---|
| 173 | P1 | **Memory reports come out empty or thin although captured data is fine.** The model reads bare text under `[frame N]` with no clock time, app or window; frames are picked evenly by row rank; and in a map-reduce run the final pass sees section numbers instead of frame ids, so it cannot cite. | `03 §8b`, `§8c`, `§8e`; `crates/traits/src/domain.rs:601`; `crates/store/src/frames.rs:67`; `crates/kernel/src/reports.rs:2016` | A167 (a), (b), (c), (d), (h) | built and verified 2026-12-30 (`05`), merged in PR #200 |
| 174 | P1 | **A report that says "no activity" over captured frames is saved as OK.** OK counts frames only; the text is never looked at. | `03 §8c` Coverage outcome; `src-tauri/src/memory.rs:1217`; `src-tauri/src/memory_telegram.rs:107` | A167 (e), (g) | built and verified 2026-12-30 (`05`), merged in PR #200 |
| 175 | P2 | **A 30-day insight is attached to a one-day report.** Rows are selected by overlap with the generation window, and every generated row carries the same 30-day window. | `crates/kernel/src/reports.rs:2287`; `crates/store/src/insights.rs:277`; `crates/kernel/src/insights.rs:46` | A167 (f) | built and verified 2026-12-30 (`05`), merged in PR #200 |
| 176 | P2 | **Text from the second monitor is reported under the focused window's title.** Capture reads one foreground app and title per cycle and stores them on every monitor's frame. Frame 47079 (monitor 1) carries the title of the window on monitor 0. | `crates/capture/src/lib.rs:568,674`; `crates/textfilter/src/lib.rs:170` | A167 (c): the report stops trusting those labels, using stored span roles. The capture side is recorded in `07`. | built and verified 2026-12-30 (`05`), merged in PR #200 |

#### A167: report repair (rows #173–#176)

**1. Current governing text (verbatim)**

- `03:2088-2094` (§8b, Sampling depth): "Each active period's quota is `reports.daily_top_k`. […] After hydration and before any model call, the engine evenly thins each period's sample, keeping `MIN_FRAMES_PER_PERIOD` (3) per active period, until the planned map + reduce + final passes fit `MAX_REPORT_PASSES` (64). […] Planner and inference packer reserve identical prompt costs, so every frame planned into a batch is packed."
- `03:2289` (§8c, Coverage outcome): "Sampling is not loss: `frames_sampled` is the evenly spread sample the engine planned to read (`§8b`)."
- `03:2290`: "OK requires all of: every sampled frame summarized (`frames_summarized = frames_sampled`), every active period with usable text represented, and no stop at the pass ceiling."
- `03:2291`: "PARTIAL is real loss: sampled evidence left unsummarized, the pass ceiling reached, a pass still blank after its retry, recorded evidence no longer retained, or an in-progress range."
- `03:2310-2312` (§8c): "Body headings cover activity, explicitly evidenced decisions, open questions and next steps; tentative screen text is never promoted into a commitment. Existing manual report prose stays compatible; the daily-memory output framing uses the actual dated window, never hardcoded today."
- `03:2395` (§8d): "OK sends; PARTIAL sends with a prominent limitation."
- `03:2521-2524` (§8e): "Every item cites frame/session/daily-run IDs; tentative screen text is never stated as a commitment."
- `03:1229` (§7f.2, coverage API): "No work-duration/activity scoring, no fabricated percentage of a person's day."
- **Not in `03`:** the prompt sentences, the `OK — sampled coverage` digest line, and any rule for the insights block.

**2. Code that implements today's behaviour**

- Sampling: `sample_frames_in_range` (`crates/store/src/frames.rs:67`), once per period (`crates/kernel/src/reports.rs:336`). It does not look at text, so a frame without text uses quota and is dropped later.
- Label: `RetrievedChunk::prompt_header` (`crates/traits/src/domain.rs:601`) prints `[frame N]`. Ask uses the same function, and tests in `crates/inference/src/answer.rs` pin it.
- Headings: two prompts that disagree (`reports.rs:104`, `:2061`), and nothing checks the result.
- Final pass: `nodes_as_chunks` (`reports.rs:2016`) numbers the section summaries 0, 1, 2 as if they were frame ids.
- Outcome: `save_execution` (`src-tauri/src/memory.rs:1217`), `save_weekly_execution` (`:1328`).
- Weekly citation check: `weekly_cites_consumed_daily` (`reports.rs:1113`). One uncited item fails the run.

**3. Proposed normative text**

(a) `03 §8b`, Sampling depth: replace "evenly thins each period's sample" and add:

> - **Selection by window (amended 2026-12, `06` #173).** Inside each active period, frames with
>   usable text are grouped by app and window. The period quota is shared between groups in
>   proportion to their estimated on-screen time (`§8b` Computed section), at least one frame per
>   group. Inside a group the frames are spread over its time, and the one with the most text is
>   taken from each part. An app's `reports.windows_per_app` largest windows of at least
>   `reports.group_min_secs` get their own group; its other windows share one. Apps below
>   `reports.group_min_secs` share one "brief visits" group. A film or video window gets one frame.
>   Groups are merged, smallest first, until the plan fits `MAX_REPORT_PASSES`; every active period
>   keeps `MIN_FRAMES_PER_PERIOD`. Frames without text never use quota. The selection is sampling,
>   not truncation.

(b) `03 §8b`, new bullet, and `§8c` body:

> - **Computed section.** Every report opens with a section written by code, never by the model:
>   a table of app, window, estimated on-screen time, first and last local clock time. Estimated
>   on-screen time is the gap from one capture to the next, capped at `reports.dwell_cap_secs`;
>   what lies beyond the cap is unknown and is not counted. It is labelled as an estimate. It is
>   not a score, carries no percentage of a day, and makes no claim about time without captures
>   (`§7f.2`). The lock screen, Windows shell surfaces and captures with no app are left out.
>   Windows below `reports.group_min_secs` are summed in one row. The section has its own heading,
>   outside the Activity and item headings, so promotion and the citation check never read it as items.

(c) `03 §8b`, new bullet:

> - **Labelled material.** Each piece of text a report pass reads carries its frame id, app and
>   window title. The model never writes clock times: code writes the local time of the cited frame
>   in front of each line and puts the lines in time order. A frame counts as showing the focused window when it has a
>   `content`, `background` or `system` span, or UI Automation text. A frame with `unknown` spans
>   shows another screen: it is labelled "another screen" and never carries the focused window's
>   app or title. Summaries passed on to a later pass are given as notes that keep their frame
>   ids; they are never numbered as frames. The window is stated in local time and as exact bounds.
>   Labels are part of the prompt cost the planner and the packer share. Ask is unchanged.

(d) `03 §8c`, after the body-headings sentence:

> Every Activity bullet cites, as `[frame N]`, a frame the run showed to the model; a bullet that
> does not is removed. Code writes the headings; the model writes only the lines under them. A report
> written by the built-in model has one item list, headed "Possible
> decisions and follow-ups", in place of the three item headings (Q7). It holds at most 10 lines.
> Every line carries the cited frame's local time and a short exact quote, and code checks that the
> quote stands in the cited frame's stored text (letters and digits only, case ignored). An item
> that fails either check is removed before saving, and the note states how many were removed. Items
> are taken from the window notes; a later pass may select among them but never rewrites them. A
> long window writes its Activity in parts, so notes are not cut to fit one pass. A quote proves the
> words were on screen, not that they are a decision; the heading says "possible" for that reason.
> `cited_frame_ids` keeps its meaning: the frames the model was given, not the ids parsed from its
> text.

and, in `03 §8e` (Headings; Project note and promotion):

> A weekly synthesis written by the built-in model uses the same single list, written from the
> dailies' recorded evidence under the same checks, never copied from the dailies' own lists. Lines promoted from it are appended under the project note's `## Log`, because
> the list does not say which kind an item is. Reports saved before this rule keep their three
> headings and still promote into `## Decisions`, `## Open questions` and `## Next steps`. The
> note's four fixed sections do not change.

(e) `03 §8c`, Coverage outcome: "evenly spread sample" becomes "sample", and add:

> PARTIAL also covers one failure that is not loss: the written part reports no activity although
> frames were summarized. The banner names that reason, the computed section is kept, `truncated`
> stays false, and there is no automatic retry. Runs under this rule carry `coverage_rule: 3`.

(f) `03 §8b`, new bullet:

> - **Insights context.** An insight is given to a report only when its own dates lie inside the
>   report window: first and last touched for thread activity, opened for an open loop, both
>   sightings for a recurrence, the session and every neighbour for a semantic neighbour, both
>   ends for a resumption. The generation window of the row is never used for this.

(g) `03 §8d`, Digest: add "A PARTIAL digest names its reason. The computed section is sent as
plain lines, not as a table. Item quotes are screen text and are never sent."

(h) `03 §8e`: the weekly synthesis follows (b), (c), (d), (e) and (f). Its material is still the
saved dailies' recorded evidence. Its computed section covers the week and is computed from stored
captures. A day whose daily is PARTIAL for reason (e) makes the week PARTIAL, as any other PARTIAL
daily does today.

`03 §8` settings table, three file-only rows: `reports.dwell_cap_secs` (120, clamp 10..=600),
`reports.group_min_secs` (120, clamp 0..=3600), `reports.windows_per_app` (3, clamp 1..=20).

**Decisions (all ruled (a) by the maintainer, 2026-12-30)**

- **Q1, Recall on-demand reports and session recaps.** They write free prose without the Activity
  and item headings. (a) **They get (a), (b), (c) and (f); a reply that cites no shown frame at all is
  marked in the response** (recommended; keeps "existing manual report prose stays compatible").
  (b) They also get those headings and rules (d) and (e).
- **Q2, how "reports no activity" is detected.** (a) **Activity holds no bullet that cites a shown
  frame** (recommended). It is wider than "the text says no activity": it also catches an Activity
  section that is vague and cites nothing. (b) Phrase matching inside Activity only.
- **Q3, items without a valid citation or quote.** (a) **Removed and counted** (recommended). (b) Kept and
  marked "no frame cited".
- **Q4, frames from another screen.** (a) **Their own group per period, up to 3 frames**
  (recommended). (b) Left out of reports.
- **Q5, exclusions and video windows.** (a) **Fixed lists in the spec** (recommended): LockApp,
  SearchHost, ShellHost, StartMenuExperienceHost and captures with no app are excluded; a window is
  video when its title names YouTube, Netflix, Prime Video, Twitch or Disney+, or the app is VLC.
  (b) User settings.
- **Q6, weekly items without a citation.** Today one uncited item fails the whole week. (a) **Remove
  the item, and fail only when no cited item is left** (recommended, same rule as Q3). (b) Keep
  failing the run.
- **Q7, decisions, open questions and next steps written by the built-in model. DECIDED 2026-12-30:
  (a).** The maintainer left the choice to the agent, which took its recommendation. The
  measurements below show the model cannot tell these items from other screen text reliably, even
  with checked quotes. (a) **One short, capped list headed "Possible decisions and follow-ups", each
  line with its time and quote.** It replaces the three item headings for built-in-model reports, so
  `02:326`, `03:2310`, `03:2521`, the promotion parser (`src-tauri/src/promotion.rs:438`) and the
  weekly material change with it. (b) Leave the three sections empty until a stronger model writes
  the report (Part 2). (c) Keep the three headings and accept the noise. The cap of 10 lines, the
  `## Log` target for promoted lines and code-written headings are the agent's proposals under this
  choice. The maintainer approved them with A167; none is measured.
- **Q8, quotes in the saved report. DECIDED 2026-12-30 by the maintainer: (a).** They are screen text,
  so they also reach the vault file and anyone who can read saved reports over the API. (a) **Shown
  in the saved report, never in Telegram.** (b) Used for the check only and not saved.

**Measurements (2026-12-30)**

All runs used a copy of the maintainer's database and the built-in Quality model (Qwen3 4B
Thinking, Q4). The repository is public, so report text and screen text are not quoted here.

*Today's engine*, one day (2026-12-29), 50 runs, through
`ssv2c-evalfixture report`. Every run summarized 35 of 35 frames in 4 passes, with no retry, no blank
pass and no truncation, so every one of them counts as OK under today's rule.

| Measure | Result |
|---|---|
| Reports that say there was no activity | 1 of 50 (run 5) |
| Reports that name two topics and say nothing else happened | 1 of 50 (run 49) |
| Reports without a section named exactly `Activity` | 38 of 50 |
| Reports without the three item headings | 6 of 50 |
| Decision, question and next-step lines that cite a shown frame | 0 of 216 |
| Activity sections with any clock time | 16 of 50 |
| Reports that mention the insights block | 33 of 50 |
| Seconds per run, median and maximum | 33.5 and 53.6 |

The `Activity` section is usually there under another name, such as "Key Activities by Time". Two
instructions disagree: the final system prompt asks for "a short overview, then the key activities and
topics" (`reports.rs:104-109`), and the memory instruction asks for `Activity` (`:2061`). Promotion
matches the heading exactly (`promotion.rs:694`, `memory_files.rs:620`), so by code reading the
Activity lines of those 38 reports cannot be promoted into the project note's `## Log`. In the database
copy, 3 of the 4 saved reports have no `## Activity` heading either. No promotion was run to confirm it.

A phrase search flagged 7 runs as "no activity". Read by eye, run 5 is empty, run 49 is described
below, and 5 are false alarms: normal reports that say one kind of activity was absent. This is
evidence against Q2(b), phrase matching. Two of those five still state that captured activity was
absent, or lay outside the window, which is wrong.

Run 49 cites two real frames in its activity part and says nothing else happened, over a day with
other work on screen. **Q2(a) does not catch this**, because cited Activity bullets exist. Under A167
the computed section would still list the other windows, and Activity written from every window's
notes should make it rarer. Neither is a check, so such a report could still be saved as OK.

The seconds were measured while a second measurement shared the GPU for part of the time.

*Prototype 1* (scratch script, not product code; frames grouped by window and labelled; the model
writes times and ids), same day, 2 runs. 79 of 80 final lines cite a frame that was shown. But 0 of 64
clock times lie within 5 minutes of the cited frame's real time. A valid citation does not make a
line true. This is why (c) takes clock times away from the model.

*Prototype 2* (code writes the times, items need a checked quote), 16 model calls per run on
2026-12-29:

| Run | Seconds | Activity lines, all cited | Items proposed | Items kept after the checks |
|---|---|---|---|---|
| 1 | 49.3 | 12 | 28 | 14 |
| 2 | 38.3 | 7 | 28 | 20 |
| 3 | 39.4 | 11 | 31 | 24 |
| 4 | 39.4 | 14 | 30 | 25 |
| 5 | 43.1 | 17 | 25 | 16 |

Kept items were read by eye. Activity is usable, with some wrong or thin lines. Decisions vary from 0
to 5 per run over the same frames, and the clearest one appears in 3 of 5 runs. No run found an open
question. Next steps number 11 to 21 per run and are mostly interface text. An extra selection pass
removed much of the noise and surfaced real open questions, but kept button labels too. This is the
evidence for Q7.

*Prototype 2 on a busy day* (2026-12-24), 2 runs, 56 calls and 184 s and 181 s each: 78 and 82 notes were
cut to fit the final pass, and only 8 and 9 Activity lines were left. This is the reason (d) writes
the Activity of a long window in parts. That change itself is **not measured**.

*Finished after approval, results in `05`:* today's engine on 2026-12-24 to
12-29 (10 runs) and 2026-12-14 to 12-29 (2 runs).

**4. Contract impact**

- **Schema:** none. Everything needed is stored (`frames.monitor_index`, `text_spans.role`,
  `frame_text.primary_source`). `schema_version` stays 15.
- **Settings:** three file-only keys. The 26-key UI ceiling is untouched.
- **IPC / ts-rs:** `AdvancedConfig` binding gains the three keys. Under Q1(a), `ReportResponse`
  gains one optional field.
- **HTTP / MCP:** no shape change and no new outcome. The markdown of a saved report changes: it
  opens with the computed section, PARTIAL can carry the new reason, and the item list carries quotes
  of screen text, which any holder of the saved-report read permission can read (Q8).
- **Promotion:** the parser learns the new heading and appends its lines under `## Log`. The three
  old headings keep working for reports already saved.
- **Vault and Telegram:** `Index.md` topic lines skip the computed section. The digest names the
  reason. Saved reports are never rewritten.
- **UI:** banner copy for the new reason, table rendering in the report view.

**5. Verification a PR needs**

- **Failing-first unit tests:** labels carry app and window; clock times come from
  the cited frame, never from the model; an item whose quote is not in its frame is removed; a
  Telegram digest carries no quote; an `unknown`-span frame never
  carries the focused title; a frame without text uses no quota; time share decides the quota; a day
  with 600 windows stays within 64 passes; the final pass sees real frame ids; an uncited item is
  removed and counted; no cited Activity bullet gives PARTIAL with its reason; an insight outside the
  window is dropped, one inside is kept; the computed section is not promoted; a line of the single
  item list is promoted under `## Log`, and a report with the three old headings promotes as before;
  the list never exceeds its cap; the headings are the same whatever the model writes; Ask prompts are byte-identical.
- **Gates:** the full `CLAUDE.md` build/verify sequence.
- **Real model, on a copy of the maintainer's database:** 2026-12-29, 2026-12-24 to 12-29, then
  every day from 2026-12-14 to 12-29. Decision and open-item lines of 2026-12-29 are checked by hand
  against the stored text.
- **Cannot be verified:** 2026-10-25 and 2026-10-31, named in the design, have no frames left in the
  database (the oldest is 2026-12-14). The Default answer tier is not installed on this PC.
- **Acceptance:** the maintainer reads one week of daily reports (`07`, "Real installed-model
  report quality").

## 2026-12-31 report quality arc, leftovers of Part 1

Small repairs after PR #200, in one PR (#202). Rows #177, #179 and #180 each follow a ruling of the
maintainer, named in the row; #178 adds text to `03 §8c`, approved with the merge. Rows #181 and #182 are
contradictions in `03`; the maintainer ruled on both on 2026-12-31: the text follows the code.

| # | Priority | Issue | Source (spec §, file:line) | Fix | Status |
|---|---|---|---|---|---|
| 177 | P2 | **A window with nothing but left-out captures ends FAILED.** When only the lock screen, parts of Windows or captures without an app were recorded, the run fails with `GENERATION_FAILED`, and such a day makes its week PARTIAL. | `03 §8b` Selection by window, `§8c`, `§8e`; `crates/kernel/src/report_service.rs` `empty_window`; `crates/kernel/src/reports.rs` `only_left_out` | Such a window ends NO_DATA, decided from the stored rows before any model is acquired, and its note says that only such captures had text. The week counts the day as covered. | maintainer's ruling 2026-12-30; merged 2026-12-31 (PR #202, `057dd67`) |
| 178 | P3 | **A very small model context fails even a tiny report without naming the cause.** With `sidecar.ctx_size = 1024` and `reports.reply_budget = 384` no capture fits beside the prompt and the reply (Codex on PR #200). | `03 §8c`; `crates/kernel/src/reports/cited.rs` `NotesJob::has_room`; `crates/kernel/src/report_service.rs` `TOO_SMALL` | The run ends `INVALID_CONFIG` before any pass, names both settings and is not retried automatically. A week that already has lines written by code is still written. The prompt is unchanged. | merged 2026-12-31 (PR #202, `057dd67`) |
| 179 | P2 | **A long time table pushes the follow-ups out of the Telegram digest.** The computed section comes first and can fill the digest's length bound; the longest real day and the real week sent no item. | `03 §8d`; `src-tauri/src/memory_telegram.rs` `digest_body` | The digest sends the five rows with the most time, then one line that says how many more the saved report lists. Saved reports are unchanged. | maintainer's ruling 2026-12-31; merged 2026-12-31 (PR #202, `057dd67`) |
| 180 | P3 | **The time table of a week is long.** A real week gave 89 rows, many of them under one minute. | `03 §8e`; `crates/kernel/src/report_facts.rs` `weekly_computed_section` | Rows under 5 minutes are only counted and summed in one line after the table; when no row reaches 5 minutes, all are listed. The limit is fixed, not a setting. Other tables are unchanged. | maintainer's ruling 2026-12-31; merged 2026-12-31 (PR #202, `057dd67`) |
| 181 | P3 | **`§7f.6` and `§8c` disagree on the saved result.** `§7f.6` calls the `§8c` SavedReport fields the complete public shape and lists eleven. `§8c` now lists a twelfth, `daily_run_ids`, which the code stores and leaves out of HTTP and MCP responses. | `03 §7f.6`, `§8c`; `crates/traits/src/reports.rs` `SavedReportView` | `§7f.6` says "the `§8c` SavedReport fields except `daily_run_ids`". The code already does this. | maintainer's ruling 2026-12-31; text corrected, no code change |
| 182 | P3 | **`§8c` names the headings of a report in two ways.** One sentence asks for activity, decisions, open questions and next steps; the later "Cited lines" text (`06` #173) puts one list in place of the last three. | `03 §8c` | The first sentence names the time section, `Activity` and the one list, and says that Recall reports keep their free prose. The code already does this. | maintainer's ruling 2026-12-31; text corrected, no code change |
