//! `ssv2c-evalfixture` CLI - dev-only 0.4.5 evaluation fixture.
//!
//! ```text
//! ssv2c-evalfixture gen    --out <dir> [--seed <n>] [--start <YYYY-MM-DD>] [--weeks <n>]
//!                          [--frames-per-week <n>] [--no-embeddings | --embed-frames <n>]
//!                          [--persona <id> | --persona random]
//! ssv2c-evalfixture gen    --list-personas
//! ssv2c-evalfixture export --db <path> --out <file.json>
//! ssv2c-evalfixture serve  --db <path> --data <dir> [--port <n>] [--embed] [--no-answer]
//! ssv2c-evalfixture graph  --db <path>
//! ssv2c-evalfixture report --db <file> --scratch <dir> --models <dir> --binary <exe>
//!                          --from <YYYY-MM-DD> --to <YYYY-MM-DD> --tz <IANA zone>
//!                          --tier default|quality --out <dir> [--runs <n>]
//!                          [--kind memory|daily|weekly|custom] [--focus <text>]
//!                          [--session <id>]
//! ```
//!
//! Exit code 0 on success, 1 when generation, export, serving, the graph backfill or any
//! report run fails.

use std::process::ExitCode;

use anyhow::{bail, Result};
use evalfixture::{export, gen, graph, report, serve};

const USAGE: &str = "\
ssv2c-evalfixture - dev-only 0.4.5 evaluation fixture (never shipped)

USAGE:
  ssv2c-evalfixture gen    --out <dir> [--seed <n>] [--start <YYYY-MM-DD>] [--weeks <n>]
                           [--frames-per-week <n>] [--no-embeddings | --embed-frames <n>]
                           [--persona <id> | --persona random]
  ssv2c-evalfixture gen    --list-personas
  ssv2c-evalfixture export --db <path> --out <file.json>
  ssv2c-evalfixture serve  --db <path> --data <dir> [--port <n>] [--embed] [--no-answer]
  ssv2c-evalfixture graph  --db <path>
  ssv2c-evalfixture report --db <file> --scratch <dir> --models <dir> --binary <exe>
                           --from <YYYY-MM-DD> --to <YYYY-MM-DD> --tz <IANA zone>
                           --tier default|quality --out <dir> [--runs <n>]
                           [--kind memory|daily|weekly|custom] [--focus <text>]
                           [--session <id>]

COMMANDS:
  gen     Build the seeded synthetic v15 history (frames, sessions, text, embeddings,
          settings incl. api.token) in <dir>, printing its counts and content digest.
          The default is six weeks from Monday 2026-09-07; --start, --weeks and
          --frames-per-week scale it to a multi-year history (at most 2,000,000 frames),
          and --no-embeddings / --embed-frames bound the model work. Re-running with the
          same arguments and seed prints the same digest. --persona generates one catalog
          persona's life instead of the pinned default fixture; --list-personas prints the
          catalog (`id<TAB>description`, one line each).
  export  Read a fixture database and write one plain UTF-8 JSON file (persona, range,
          projects, sessions, days) any app can parse; same database, byte-identical file.
  serve   Run the product's local HTTP API (/v1/search, /v1/ask) over that database.
          --embed attaches the real text embedder (vector arm); --no-answer skips the
          answer sidecar so /v1/ask answers 503. Both default to off/on respectively:
          the model-free default is what tests use.
  graph   Run the production work-graph backfill, extraction and clustering to completion
          over the fixture database (read-write), printing the completion log line with the
          five table counts (P5 acceptance evidence). Run it twice over the same database:
          the second pass must print identical counts.
  report  Run the production report engine N times over a COPY of a database with the real
          local answer model, writing run-NNN.md and runs.jsonl. Refuses any path inside
          the installed app's data folder; never downloads. See `report --help`.
";

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("ssv2c-evalfixture: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("gen") => gen::run(&args[1..]),
        Some("export") => export::run(&args[1..]),
        Some("serve") => {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            runtime.block_on(serve::run(&args[1..]))
        }
        Some("graph") => graph::run(&args[1..]),
        Some("report") => {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            runtime.block_on(report::run(&args[1..]))
        }
        Some("-h" | "--help" | "help") | None => {
            print!("{USAGE}");
            Ok(())
        }
        Some(other) => bail!("unknown command `{other}`\n\n{USAGE}"),
    }
}
