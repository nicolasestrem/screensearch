// Tests for scripts/soak-check.mjs (reliability arc U12). Run: node --test scripts/soak-check.test.mjs
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, readFileSync } from "node:fs";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

import { analyze, parseLines, parseLogLine } from "./soak-check.mjs";

const MIN = 60_000;
const T0 = Date.parse("2026-12-07T08:00:00Z");
const EMPTY_LOGS = { lines: [], panics: [] };

/** A healthy sample at minute `m`; `over` patches nested fields. */
function sample(m, over = {}) {
  const t = T0 + m * MIN;
  const health = {
    version: "0.4.6",
    uptime_secs: 3600 + m * 60,
    capturing: true,
    observed_at: t,
    snapshot_at: t - 30_000,
    capture: {
      state: "running",
      last_frame_at: t - 5_000,
      last_cycle_at: t - 2_000,
      window: { window_secs: 60, grabbed: 10, stored: 4, skipped: [{ reason: "locked", count: 0 }] },
      rebuilds_total: 0,
    },
    queue: [{ kind: "embed_text", pending: 3, running: 0, dead: 0 }],
    dead_jobs: 0,
    last_report: null,
    disk: { data_free_bytes: 50 * 1024 ** 3, db_bytes: 1, frames_bytes: null, frames_measured_at: null },
  };
  const h = structuredClone(health);
  if (over.capture) Object.assign(h.capture, over.capture);
  for (const [k, v] of Object.entries(over)) if (k !== "capture") h[k] = v;
  return { t, health: h };
}

function check(results, name) {
  const r = results.find((x) => x.name === name);
  assert.ok(r, `no check named ${name}`);
  return r;
}

function run(minutes, mutate = (s) => s) {
  const recs = [];
  for (let m = 0; m <= minutes; m += 1) recs.push(mutate(sample(m), m));
  return recs;
}

/** Heartbeat log lines once a minute over the same minutes as `run`. */
function beats(minutes) {
  const lines = [];
  for (let m = 0; m <= minutes; m += 1) {
    lines.push(parseLogLine(`${new Date(T0 + m * MIN).toISOString()}  INFO kernel::capture_health: capture heartbeat state=running grabbed=10`));
  }
  return { lines, panics: [] };
}

test("gap_across_sleep_is_not_a_failure_and_not_coverage", () => {
  const recs = [...run(30), ...run(30).map((s) => ({ ...s, t: s.t + 8 * 60 * MIN, health: { ...s.health, observed_at: s.health.observed_at + 8 * 60 * MIN, snapshot_at: s.health.snapshot_at + 8 * 60 * MIN, capture: { ...s.health.capture, last_cycle_at: s.health.capture.last_cycle_at + 8 * 60 * MIN } } }))];
  const results = analyze(recs, EMPTY_LOGS, { minHours: 0.9 });
  assert.equal(check(results, "Capture alive").pass, true);
  assert.equal(check(results, "Health reachable").pass, true);
  const dur = check(results, "Duration");
  assert.equal(dur.pass, true);
  assert.match(dur.detail, /^1\.00 h observed/, "eight hours of sleep must not count as coverage");
});

test("stale_snapshot_while_observed_fails", () => {
  const recs = run(10, (s, m) => (m === 5 ? sample(5, { snapshot_at: s.t - 400_000 }) : s));
  assert.equal(check(analyze(recs, EMPTY_LOGS, { minHours: 0 }), "Snapshot fresh").pass, false);
  assert.equal(check(analyze(run(10), EMPTY_LOGS, { minHours: 0 }), "Snapshot fresh").pass, true);
});

test("last_cycle_stalled_while_capturing_fails", () => {
  const frozen = T0 - 2_000;
  const recs = run(10, (s) => sample((s.t - T0) / MIN, { capture: { last_cycle_at: frozen } }));
  assert.equal(check(analyze(recs, EMPTY_LOGS, { minHours: 0 }), "Capture alive").pass, false);
});

test("only_locked_skips_do_not_fail_capture_alive", () => {
  const frozen = T0 - 2_000;
  const recs = run(10, (s) =>
    sample((s.t - T0) / MIN, {
      capture: { last_cycle_at: frozen, window: { window_secs: 60, grabbed: 0, stored: 0, skipped: [{ reason: "locked", count: 60 }] } },
    }),
  );
  assert.equal(check(analyze(recs, EMPTY_LOGS, { minHours: 0 }), "Capture alive").pass, true);
});

test("recovery_within_60s_after_a_mark_passes_and_later_fails", () => {
  // Mark at minute 5; capture is "recovering" until the given minute, then running with a fresh cycle.
  const build = (runningFrom) => {
    const recs = run(15, (s, m) =>
      m >= 5 && m < runningFrom ? sample(m, { capture: { state: "recovering", last_cycle_at: T0 + 4 * MIN } }) : s,
    );
    recs.push({ t: T0 + 5 * MIN + 1, mark: "resolution change" });
    return recs.sort((a, b) => a.t - b.t);
  };
  assert.equal(check(analyze(build(6), EMPTY_LOGS, { minHours: 0 }), "Recovery").pass, true);
  assert.equal(check(analyze(build(9), EMPTY_LOGS, { minHours: 0 }), "Recovery").pass, false);
});

test("a_new_dead_job_fails_and_a_preexisting_one_does_not", () => {
  const pre = run(10, (s) => sample((s.t - T0) / MIN, { dead_jobs: 7 }));
  assert.equal(check(analyze(pre, EMPTY_LOGS, { minHours: 0 }), "No new dead jobs").pass, true);
  const grew = run(10, (s, m) => sample(m, { dead_jobs: m >= 6 ? 8 : 7 }));
  assert.equal(check(analyze(grew, EMPTY_LOGS, { minHours: 0 }), "No new dead jobs").pass, false);
});

test("run_shorter_than_min_hours_fails_duration_only", () => {
  const results = analyze(run(60), beats(60), { minHours: 72 });
  const failed = results.filter((r) => !r.pass).map((r) => r.name);
  assert.deepEqual(failed, ["Duration"]);
});

test("heartbeat_gap_and_error_lines_fail", () => {
  const logs = beats(30);
  logs.lines = logs.lines.filter((l) => l.t < T0 + 10 * MIN || l.t > T0 + 20 * MIN);
  logs.lines.push(parseLogLine(`${new Date(T0 + 12 * MIN).toISOString()} ERROR kernel::worker_pool: job dead-lettered job_id=4 kind=vision_tag`));
  const results = analyze(run(30), logs, { minHours: 0 });
  assert.equal(check(results, "Log heartbeat").pass, false);
  const errors = check(results, "Errors");
  assert.equal(errors.pass, false);
  assert.match(errors.detail, /1× job dead-lettered$/, "only the fixed message is reported, never fields");
});

test("parse_lines_skips_a_truncated_line", () => {
  const recs = parseLines(`${JSON.stringify(sample(0))}\n{"t": 12, "hea\n`);
  assert.equal(recs.length, 1);
});

test("token_never_appears_in_output", async () => {
  const TOKEN = "tok_soak_test_8c1d2f";
  let seenAuth = null;
  const server = createServer((req, res) => {
    seenAuth = req.headers.authorization ?? null;
    res.setHeader("content-type", "application/json");
    res.end(JSON.stringify(sample(0).health));
  });
  await new Promise((r) => server.listen(0, "127.0.0.1", r));
  const { port } = server.address();
  const dir = mkdtempSync(join(tmpdir(), "soak-"));
  const out = join(dir, "soak.jsonl");
  const script = fileURLToPath(new URL("./soak-check.mjs", import.meta.url));
  try {
    const stdout = await new Promise((resolve, reject) => {
      import("node:child_process").then(({ execFile }) =>
        execFile(process.execPath, [script, "watch", "--url", `http://127.0.0.1:${port}`, "--out", out, "--once"], { env: { ...process.env, SCREENSEARCH_API_TOKEN: TOKEN } }, (err, so, se) =>
          err ? reject(err) : resolve(so + se),
        ),
      );
    });
    assert.equal(seenAuth, `Bearer ${TOKEN}`, "the token is sent as a bearer header");
    const written = readFileSync(out, "utf8");
    assert.ok(written.includes('"health"'));
    assert.ok(!written.includes(TOKEN), "the token is never written to the output file");
    assert.ok(!stdout.includes(TOKEN), "the token is never printed");
  } finally {
    server.close();
  }
});

test("url_is_required", () => {
  const script = fileURLToPath(new URL("./soak-check.mjs", import.meta.url));
  assert.throws(() => execFileSync(process.execPath, [script, "watch", "--out", "x.jsonl", "--once"], { stdio: "pipe" }));
});
