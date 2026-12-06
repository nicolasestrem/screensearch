#!/usr/bin/env node
// Soak checker for unattended runs (reliability arc U12). Dev tooling only: it changes no
// product behaviour and reads the app only through the authenticated `GET /v1/health`
// (`03 §7c`, `§7f.6` `HealthStatus`) and its log folder.
//
//   node scripts/soak-check.mjs watch  --url http://127.0.0.1:<port> --out <file.jsonl>
//   node scripts/soak-check.mjs mark   --out <file.jsonl> "<label>"
//   node scripts/soak-check.mjs report --out <file.jsonl> --logs <log dir> [--min-hours 72]
//                                      [--min-free-gb 5] [--heartbeat "<message>"]
//
// The API token is read only from SCREENSEARCH_API_TOKEN; it is never printed or written.
// `--url` is required on purpose, so the script cannot point at an installed app by accident.
// The output file holds health JSON (which by contract carries no path, app name or title),
// marks and fetch errors as fixed strings. `report` prints counts, times and the fixed message
// part of log lines, never their fields.

import { appendFileSync, existsSync, readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { pathToFileURL } from "node:url";

/** Seconds between `watch` samples. */
export const SAMPLE_INTERVAL_SECS = 60;
/** Per-request timeout for one health fetch. */
export const FETCH_TIMEOUT_MS = 10_000;
/** A sample-to-sample gap above this is "not observed" (sleep, script stopped): never a failure, never coverage. */
export const OBSERVED_GAP_SECS = 180;
/** More consecutive failed fetches than this, while observed, fails "Health reachable". */
export const MAX_CONSECUTIVE_FETCH_FAILURES = 2;
/** `observed_at - snapshot_at` above this means the heartbeat stalled (A158). */
export const SNAPSHOT_MAX_AGE_SECS = 180;
/** While capturing, `capture.last_cycle_at` must advance at least this often. */
export const CYCLE_MAX_GAP_SECS = 180;
/** Frames must resume within this after a marked action or a `recovering` state (kickoff §4). */
export const RECOVERY_SECS = 60;
/** The recovery check is made at the next sample, so it allows one sampling interval of slack. */
export const RECOVERY_SLACK_SECS = SAMPLE_INTERVAL_SECS;
/** Heartbeat lines must be at most this far apart inside observed, capturing spans. */
export const HEARTBEAT_MAX_GAP_SECS = 180;
/** A queue fails "drains" only if it ends above this many pending jobs ... */
export const QUEUE_FAIL_MIN_PENDING = 1_000;
/** ... and above this multiple of its first observed pending count ... */
export const QUEUE_FAIL_GROWTH_FACTOR = 2;
/** ... and its least-squares slope is above this many jobs per hour. */
export const QUEUE_FAIL_SLOPE_PER_HOUR = 100;
/** Default for `--min-free-gb` (the `storage.min_free_gb` default, `03 §8`). */
export const DEFAULT_MIN_FREE_GB = 5;
/** Default heartbeat message (the capture heartbeat line, `03 §9`). Override with `--heartbeat`. */
export const DEFAULT_HEARTBEAT_MESSAGE = "capture heartbeat";

const UNCLEAN_SAME_BOOT = /previous run ended uncleanly.*cause="same boot"/;

// ---------------------------------------------------------------- parsing

/** Parses the JSONL written by `watch`/`mark`; malformed lines are skipped. */
export function parseLines(text) {
  const out = [];
  for (const line of text.split(/\r?\n/)) {
    if (!line.trim()) continue;
    try {
      out.push(JSON.parse(line));
    } catch {
      // A line cut by a crash or power loss; ignore it.
    }
  }
  return out.sort((a, b) => a.t - b.t);
}

/** One app log line: `<rfc3339>  LEVEL target: message key=value ...`. */
export function parseLogLine(line) {
  const m = /^(\d{4}-\d\d-\d\dT[\d:.]+Z)\s+(TRACE|DEBUG|INFO|WARN|ERROR)\s+(\S+?):\s(.*)$/.exec(line);
  if (!m) return null;
  const t = Date.parse(m[1]);
  if (Number.isNaN(t)) return null;
  return { t, level: m[2], target: m[3], message: fixedMessage(m[4]), raw: m[4] };
}

/** The message part of a log line, without its `key=value` fields. */
export function fixedMessage(rest) {
  const idx = rest.search(/\s[A-Za-z_][A-Za-z0-9_.]*=/);
  return (idx === -1 ? rest : rest.slice(0, idx)).trim();
}

/** Reads every `screensearch.log*` file in `dir` and returns parsed lines, oldest first. */
export function readLogDir(dir) {
  if (!dir || !existsSync(dir)) return { lines: [], panics: [] };
  const lines = [];
  const panics = [];
  for (const name of readdirSync(dir)) {
    const path = join(dir, name);
    if (name.startsWith("screensearch.log")) {
      for (const l of readFileSync(path, "utf8").split(/\r?\n/)) {
        const p = parseLogLine(l);
        if (p) lines.push(p);
      }
    } else if (name === "panic.log") {
      for (const l of readFileSync(path, "utf8").split(/\r?\n/)) {
        const m = /^(\d{4}-\d\d-\d\dT[\d:.]+Z) PANIC /.exec(l);
        if (m) panics.push(Date.parse(m[1]));
      }
    }
  }
  lines.sort((a, b) => a.t - b.t);
  return { lines, panics };
}

// ---------------------------------------------------------------- analysis (pure)

/** Observed spans: consecutive records at most OBSERVED_GAP_SECS apart. */
export function observedSpans(records) {
  const spans = [];
  for (let i = 1; i < records.length; i += 1) {
    const a = records[i - 1].t;
    const b = records[i].t;
    if (b - a <= OBSERVED_GAP_SECS * 1000) spans.push([a, b, records[i - 1], records[i]]);
  }
  return spans;
}

function isObservedAt(spans, t) {
  return spans.some(([a, b]) => t >= a && t <= b);
}

function skipCount(health, reason) {
  const list = health?.capture?.window?.skipped ?? [];
  return list.find((s) => s.reason === reason)?.count ?? 0;
}

/** The window shows the screen locked and nothing grabbed: a quiet source is expected. */
function onlyLocked(health) {
  const w = health?.capture?.window;
  if (!w) return false;
  return skipCount(health, "locked") > 0 && (w.grabbed ?? 0) === 0 && (w.stored ?? 0) === 0;
}

function leastSquaresPerHour(points) {
  if (points.length < 2) return 0;
  const n = points.length;
  const xs = points.map((p) => p[0] / 3_600_000);
  const ys = points.map((p) => p[1]);
  const mx = xs.reduce((s, x) => s + x, 0) / n;
  const my = ys.reduce((s, y) => s + y, 0) / n;
  let num = 0;
  let den = 0;
  for (let i = 0; i < n; i += 1) {
    num += (xs[i] - mx) * (ys[i] - my);
    den += (xs[i] - mx) ** 2;
  }
  return den === 0 ? 0 : num / den;
}

/**
 * Runs every check. `records` come from `parseLines`; `logs` from `readLogDir`.
 * Returns `[{ name, pass, detail }]` in a fixed order.
 */
export function analyze(records, logs, opts = {}) {
  const minHours = opts.minHours ?? 72;
  const minFreeBytes = (opts.minFreeGb ?? DEFAULT_MIN_FREE_GB) * 1024 ** 3;
  const heartbeatMessage = opts.heartbeat ?? DEFAULT_HEARTBEAT_MESSAGE;
  const timeline = records.filter((r) => r.health || r.error);
  const samples = records.filter((r) => r.health);
  const marks = records.filter((r) => r.mark);
  const spans = observedSpans(timeline);
  const results = [];
  const add = (name, pass, detail) => results.push({ name, pass, detail });

  // Duration.
  const observedMs = spans.reduce((s, [a, b]) => s + (b - a), 0);
  const observedH = observedMs / 3_600_000;
  add("Duration", observedH >= minHours, `${observedH.toFixed(2)} h observed (need ${minHours} h)`);

  // Health reachable.
  let run = 0;
  let worst = 0;
  for (let i = 0; i < timeline.length; i += 1) {
    const r = timeline[i];
    const prev = timeline[i - 1];
    const contiguous = prev && r.t - prev.t <= OBSERVED_GAP_SECS * 1000;
    if (r.error) {
      run = contiguous ? run + 1 : 1;
      worst = Math.max(worst, run);
    } else {
      run = 0;
    }
  }
  add(
    "Health reachable",
    worst <= MAX_CONSECUTIVE_FETCH_FAILURES,
    `longest run of failed fetches: ${worst} (max ${MAX_CONSECUTIVE_FETCH_FAILURES}); ${timeline.length - samples.length} failed of ${timeline.length}`,
  );

  // Snapshot fresh.
  let stale = 0;
  for (const s of samples) {
    const h = s.health;
    if (h.snapshot_at == null) {
      if ((h.uptime_secs ?? 0) > SNAPSHOT_MAX_AGE_SECS) stale += 1;
      continue;
    }
    if (h.observed_at - h.snapshot_at > SNAPSHOT_MAX_AGE_SECS * 1000) stale += 1;
  }
  add("Snapshot fresh", stale === 0, `${stale} sample(s) with a snapshot older than ${SNAPSHOT_MAX_AGE_SECS} s`);

  // Capture alive: while capturing, last_cycle_at advances at least every CYCLE_MAX_GAP_SECS of observed time.
  let stalls = 0;
  let lastCycle = null;
  let lastAdvance = null;
  for (let i = 0; i < samples.length; i += 1) {
    const s = samples[i];
    const prev = samples[i - 1];
    const h = s.health;
    if (prev && s.t - prev.t > OBSERVED_GAP_SECS * 1000) lastAdvance = s.t; // not observed: restart the clock
    const cycle = h.capture?.last_cycle_at ?? null;
    if (cycle !== lastCycle) {
      lastCycle = cycle;
      lastAdvance = s.t;
    }
    if (lastAdvance === null) lastAdvance = s.t;
    const excused = !h.capturing || onlyLocked(h) || h.capture?.state === "recovering";
    if (excused) {
      lastAdvance = s.t;
    } else if (s.t - lastAdvance > CYCLE_MAX_GAP_SECS * 1000) {
      stalls += 1;
      lastAdvance = s.t;
    }
  }
  add("Capture alive", stalls === 0, `${stalls} stall(s): last_cycle_at did not advance for over ${CYCLE_MAX_GAP_SECS} s while capturing`);

  // Recovery after marks and after recovering states.
  const recoveredBy = (from, deadline) =>
    samples.some(
      (s) =>
        s.t >= from &&
        s.t <= deadline &&
        s.health.capture?.state === "running" &&
        (s.health.capture?.last_cycle_at ?? 0) >= from,
    );
  const late = [];
  for (const m of marks) {
    if (!recoveredBy(m.t, m.t + (RECOVERY_SECS + RECOVERY_SLACK_SECS) * 1000)) late.push(`mark "${m.mark}"`);
  }
  for (let i = 0; i < samples.length; i += 1) {
    const s = samples[i];
    const prev = samples[i - 1];
    if (s.health.capture?.state === "recovering" && prev?.health.capture?.state !== "recovering") {
      if (!recoveredBy(s.t, s.t + (RECOVERY_SECS + RECOVERY_SLACK_SECS) * 1000)) late.push("a recovering episode");
    }
  }
  add(
    "Recovery",
    late.length === 0,
    late.length === 0
      ? `${marks.length} mark(s) checked; capture running again within ${RECOVERY_SECS} s each`
      : `not running within ${RECOVERY_SECS} s after: ${late.join(", ")}`,
  );

  // No new dead jobs.
  const firstDead = samples[0]?.health.dead_jobs ?? 0;
  const maxDead = samples.reduce((m, s) => Math.max(m, s.health.dead_jobs ?? 0), firstDead);
  add("No new dead jobs", maxDead <= firstDead, `dead jobs at start ${firstDead}, maximum ${maxDead}`);

  // Queue drains.
  const byKind = new Map();
  for (const s of samples) {
    for (const q of s.health.queue ?? []) {
      if (!byKind.has(q.kind)) byKind.set(q.kind, []);
      byKind.get(q.kind).push([s.t, q.pending ?? 0]);
    }
  }
  const growing = [];
  const slopes = [];
  for (const [kind, pts] of byKind) {
    const slope = leastSquaresPerHour(pts);
    const first = pts[0][1];
    const last = pts[pts.length - 1][1];
    slopes.push(`${kind} ${slope >= 0 ? "+" : ""}${slope.toFixed(1)}/h (${first}→${last})`);
    if (last > QUEUE_FAIL_MIN_PENDING && last > QUEUE_FAIL_GROWTH_FACTOR * Math.max(first, 1) && slope > QUEUE_FAIL_SLOPE_PER_HOUR) {
      growing.push(kind);
    }
  }
  add("Queue drains", growing.length === 0, growing.length ? `growing: ${growing.join(", ")}; ${slopes.join("; ")}` : slopes.join("; ") || "no queue data");

  // Disk.
  const free = samples.map((s) => s.health.disk?.data_free_bytes).filter((v) => typeof v === "number");
  const gb = (b) => (b / 1024 ** 3).toFixed(1);
  if (free.length === 0) {
    add("Disk", false, "no data_free_bytes in any sample");
  } else {
    const min = Math.min(...free);
    add("Disk", min >= minFreeBytes, `free ${gb(free[0])} GB at start, minimum ${gb(min)} GB, end ${gb(free[free.length - 1])} GB`);
  }

  // Log heartbeat inside observed, capturing spans.
  const beats = logs.lines.filter((l) => l.message === heartbeatMessage).map((l) => l.t);
  let beatGaps = 0;
  for (const [a, b, ra, rb] of spans) {
    if (!(ra.health?.capturing && rb.health?.capturing)) continue;
    const inside = beats.filter((t) => t >= a - HEARTBEAT_MAX_GAP_SECS * 1000 && t <= b);
    const before = inside.filter((t) => t <= a).pop();
    let cursor = before ?? null;
    for (const t of inside.filter((x) => x > a)) {
      if (cursor !== null && t - cursor > HEARTBEAT_MAX_GAP_SECS * 1000) beatGaps += 1;
      cursor = t;
    }
    if (cursor === null || b - cursor > HEARTBEAT_MAX_GAP_SECS * 1000) beatGaps += 1;
  }
  add("Log heartbeat", beatGaps === 0, `${beatGaps} gap(s) over ${HEARTBEAT_MAX_GAP_SECS} s; ${beats.length} heartbeat line(s) found`);

  // No crash.
  const start = timeline[0]?.t ?? 0;
  const end = timeline[timeline.length - 1]?.t ?? 0;
  const unclean = logs.lines.filter((l) => l.t >= start && l.t <= end && UNCLEAN_SAME_BOOT.test(`${l.message} ${l.raw}`)).length;
  const panics = logs.panics.filter((t) => t >= start && t <= end).length;
  add("No crash", unclean === 0 && panics === 0, `${unclean} unclean same-boot restart(s), ${panics} panic record(s) during the run`);

  // Errors.
  const errors = new Map();
  for (const l of logs.lines) {
    if (l.level !== "ERROR" || l.t < start || l.t > end) continue;
    errors.set(l.message, (errors.get(l.message) ?? 0) + 1);
  }
  add(
    "Errors",
    errors.size === 0,
    errors.size === 0 ? "no ERROR lines" : [...errors].map(([m, n]) => `${n}× ${m}`).join("; "),
  );

  return results;
}

export function formatReport(results) {
  const width = Math.max(...results.map((r) => r.name.length));
  const rows = results.map((r) => `${r.pass ? "PASS" : "FAIL"}  ${r.name.padEnd(width)}  ${r.detail}`);
  const ok = results.every((r) => r.pass);
  rows.push("", ok ? "SOAK PASSED" : `SOAK FAILED (${results.filter((r) => !r.pass).length} check(s))`);
  return rows.join("\n");
}

// ---------------------------------------------------------------- CLI

function parseArgs(argv) {
  const out = { _: [] };
  for (let i = 0; i < argv.length; i += 1) {
    const a = argv[i];
    if (a.startsWith("--")) {
      const next = argv[i + 1];
      if (next === undefined || next.startsWith("--")) {
        out[a.slice(2)] = true;
      } else {
        out[a.slice(2)] = next;
        i += 1;
      }
    } else {
      out._.push(a);
    }
  }
  return out;
}

export async function sampleOnce(url, token, fetchImpl = fetch) {
  try {
    const res = await fetchImpl(`${url.replace(/\/$/, "")}/v1/health`, {
      headers: token ? { Authorization: `Bearer ${token}` } : {},
      redirect: "error",
      signal: AbortSignal.timeout(FETCH_TIMEOUT_MS),
    });
    if (!res.ok) return { t: Date.now(), error: `http ${res.status}` };
    return { t: Date.now(), health: await res.json() };
  } catch (e) {
    const kind = e?.name === "TimeoutError" ? "timeout" : "fetch failed";
    return { t: Date.now(), error: kind };
  }
}

async function watch(args) {
  if (!args.url) throw new Error("--url is required (the address of the app under test)");
  if (!args.out) throw new Error("--out is required");
  const token = process.env.SCREENSEARCH_API_TOKEN;
  if (!token) console.warn("[soak] SCREENSEARCH_API_TOKEN is not set; requests will be unauthenticated");
  const once = args.once === true;
  for (;;) {
    const rec = await sampleOnce(args.url, token);
    appendFileSync(args.out, `${JSON.stringify(rec)}\n`);
    console.log(`[soak] ${new Date(rec.t).toISOString()} ${rec.error ? `error: ${rec.error}` : `state=${rec.health?.capture?.state ?? "?"}`}`);
    if (once) return;
    await new Promise((r) => setTimeout(r, SAMPLE_INTERVAL_SECS * 1000));
  }
}

function mark(args) {
  if (!args.out) throw new Error("--out is required");
  const label = args._.slice(1).join(" ").trim();
  if (!label) throw new Error("a label is required: mark --out <file> \"<label>\"");
  appendFileSync(args.out, `${JSON.stringify({ t: Date.now(), mark: label })}\n`);
  console.log(`[soak] marked "${label}"`);
}

function report(args) {
  if (!args.out) throw new Error("--out is required");
  const records = parseLines(readFileSync(args.out, "utf8"));
  const logs = readLogDir(args.logs);
  const results = analyze(records, logs, {
    minHours: args["min-hours"] !== undefined ? Number(args["min-hours"]) : 72,
    minFreeGb: args["min-free-gb"] !== undefined ? Number(args["min-free-gb"]) : DEFAULT_MIN_FREE_GB,
    heartbeat: args.heartbeat ?? DEFAULT_HEARTBEAT_MESSAGE,
  });
  console.log(formatReport(results));
  return results.every((r) => r.pass) ? 0 : 1;
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  switch (args._[0]) {
    case "watch":
      await watch(args);
      return 0;
    case "mark":
      mark(args);
      return 0;
    case "report":
      return report(args);
    default:
      console.error("usage: soak-check.mjs watch|mark|report (see the header of this file)");
      return 2;
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().then(
    (code) => process.exit(code),
    (e) => {
      console.error(`[soak] ${e.message}`);
      process.exit(2);
    },
  );
}
