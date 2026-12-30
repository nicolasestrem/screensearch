// Labelled report bodies (`03 §8b`/`§8c`, `06` A167): the uncited mark, the computed
// table and the PARTIAL wording of a saved run. Same SSR harness as the other panels:
// there is no DOM, so layout itself is not proven here, only the markup and classes.
import assert from "node:assert/strict";
import { register } from "node:module";
import test from "node:test";
import React from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { MemoryRouter } from "react-router-dom";

register("./ui-loader.mjs", import.meta.url);
const { ReportView } = await import("../src/components/domain/ReportView.tsx");
const { MemoryPanel } = await import("../src/components/domain/MemoryPanel.tsx");
const { memoryKeys } = await import("../src/lib/ipc/memory.ts");
const { promotionKeys } = await import("../src/lib/ipc/promotion.ts");

const LONG_TITLE =
  "C:/projects/example/a-very-long-folder-name/another-long-folder-name/main.rs";

const BODY = `## Estimated time on screen

This table is an estimate from the time between captures.

| App | Window | Estimated time | First seen | Last seen |
|---|---|---|---|---|
| Code | ${LONG_TITLE} | 1 h 05 min | 09:12 | 11:40 |

## Activity

- 09:12: Fixed the parser in main.rs [frame 101]
`;

const REPORT = {
  markdown: BODY,
  cited_frame_ids: [],
  range_label: "today",
  periods_total: 1,
  periods_covered: 1,
  frames_sampled: 4,
  frames_summarized: 4,
  passes: 2,
  truncated: false,
  model: "example.gguf",
  uncited: false,
};

const UNCITED_NOTICE =
  "The written part does not point to any capture, so it could not be checked.";

function render(element, prime = () => {}) {
  const client = new QueryClient({
    defaultOptions: {
      queries: { retry: false, retryOnMount: false, refetchOnMount: false, staleTime: Infinity },
    },
  });
  prime(client);
  const html = renderToStaticMarkup(
    React.createElement(
      QueryClientProvider,
      { client },
      React.createElement(MemoryRouter, null, element),
    ),
  );
  client.clear();
  return html;
}

const renderReport = (overrides = {}) =>
  render(
    React.createElement(ReportView, {
      report: { ...REPORT, ...overrides },
      request: null,
      onOpenFrame: () => {},
    }),
  );

test("an uncited report says so above its body; a cited or older one does not", () => {
  const html = renderReport({ uncited: true });
  assert.ok(html.includes(UNCITED_NOTICE), html);
  assert.ok(html.indexOf(UNCITED_NOTICE) < html.indexOf("Estimated time on screen"));
  assert.match(html, /<p role="status"[^>]*>The written part does not point/);

  assert.ok(!renderReport().includes(UNCITED_NOTICE));
  // The field is absent in payloads written before it existed.
  assert.ok(!renderReport({ uncited: undefined }).includes(UNCITED_NOTICE));
});

test("the table never scrolls sideways; long cells wrap, short ones stay whole", () => {
  const html = renderReport();
  assert.match(html, /<table /);
  assert.doesNotMatch(html, /overflow-x-auto/);
  const cell = (text) => {
    const at = html.indexOf(`>${text}</td>`);
    assert.ok(at > 0, `${text} is a table cell`);
    return html.slice(html.lastIndexOf("<td", at), at);
  };
  assert.match(cell(LONG_TITLE), /overflow-wrap:anywhere/);
  assert.match(cell("1 h 05 min"), /whitespace-nowrap/);
  assert.match(cell("09:12"), /whitespace-nowrap/);
});

const SETTINGS = {
  enabled: false,
  local_time: "08:00",
  timezone: "Europe/Paris",
  output_folder: "C:/Notes",
  telegram_enabled: false,
  telegram_chat_id: null,
  weekly_enabled: false,
  weekly_local_time: "08:00",
  weekly_timezone: "Europe/Paris",
  weekly_telegram_enabled: false,
};

function renderRun(result) {
  const run = {
    requested_range: null,
    run_id: "run-1",
    source_id: "source-1",
    kind: "daily",
    schedule_id: null,
    revision_of: null,
    window_start: Date.UTC(2026, 9, 16, 22),
    window_end: Date.UTC(2026, 9, 17, 22),
    timezone: "Europe/Paris",
    local_date: "2026-10-17",
    phase: "finished",
    outcome: "PARTIAL",
    error: null,
    result: {
      ...REPORT,
      uncited: undefined,
      frame_ids: [],
      session_ids: [],
      daily_run_ids: [],
      ...result,
    },
    config_snapshot: "{}",
    created_at: 0,
    updated_at: 0,
  };
  return render(React.createElement(MemoryPanel, { initialSettings: SETTINGS }), (client) => {
    client.setQueryData(memoryKeys.status, {
      settings: SETTINGS,
      source_id: "source-1",
      latest_run: run,
      missed_windows: [],
      worker_running: false,
      worker_error: null,
      telegram_credential_available: false,
      weekly_latest_run: null,
      weekly_missed_windows: [],
    });
    client.setQueryData(memoryKeys.runs, [run]);
    client.setQueryData(memoryKeys.run(run.run_id), run);
    client.setQueryData(memoryKeys.deliveries(run.run_id), []);
    client.setQueryData(promotionKeys.noteStatus, { path: null, exists: false, count: 0 });
  });
}

test("a PARTIAL run that lost nothing is not described as lost or bounded", () => {
  const banner =
    "**Partial coverage:** the written part does not name any activity that can be traced to a capture.\n\n";
  const html = renderRun({ markdown: banner + BODY });
  assert.match(html, /Marked PARTIAL\. The saved report gives the reason\./);
  assert.doesNotMatch(html, /bounded or truncated/);
  // The words "Partial coverage" come from the saved banner only, never from the panel.
  assert.equal(html.match(/Partial coverage/g)?.length, 1);
  // The saved banner states the problem, so the on-demand notice is not repeated.
  assert.ok(!html.includes(UNCITED_NOTICE));
});

test("a truncated PARTIAL run still says its output was bounded", () => {
  const html = renderRun({ truncated: true });
  assert.match(html, /Output was bounded or truncated\./);
});
