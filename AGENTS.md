# Repository Guidelines

## Project Structure & Module Organization
- A Cargo workspace. The root crate `la-commu-discord-bot` (`src/`) is the Cloudflare Worker: `src/lib.rs` declares
  the `fetch`, `queue` and `start` entrypoints and re-exports the `Store` Durable Object; `src/glue/` adapts workers-rs
  types to the ports of the core (`http.rs` routing and body caps, `interactions.rs` signature check, `admin.rs`,
  `consumer.rs`, `store_do.rs`, `store_client.rs`, `page_client.rs` with `page_body.js` (the JS helper that reads a
  page body into one buffer with a BYOB reader's `readAtLeast`), `openai_http.rs`, `discord_http.rs` with the
  DEV_MODE dry run, `queues.rs`, `timer.rs`, `env.rs` config cache, `log.rs`, `crypto.rs` WebCrypto, `outbound.rs`).
  No business rule lives in the glue.
- `core/` (crate `la-commu-core`, **no `worker` dependency**) holds all behaviour: config, interaction parsing,
  admission, page fetch rules and SSRF checks, the HTML extractor (CPython 3.13.2 `html.parser` + bs4 4.13.5
  semantics), prompts and OpenAI handling, job post-processing, duplicate keys, embeds, the Discord REST client
  (discord.py 2.6.3 retry rules and error texts), the Store logic over a `Sql` trait, and the queue flows
  (`core/src/flow/`). `core/src/io.rs` defines the ports the glue implements.
- `core/tests/` are the integration tests (fakes, a queue simulator, rusqlite for the Store); `core/tests/fixtures/`
  holds the golden vectors, synthetic fixtures, and the Store databases and queue messages written by deployed
  versions (`store-01b8dfe*.sql`, `store-b85eb3d.sql`, `wire-*.json`, for `compat_*.rs`). `bench/` is the extraction benchmark, `scripts/` the operator and
  local-dev scripts (`commands.json` is the registered `/jobbot` payload), `tools/` the table generators and the
  parity check, `docs/operations.md` the runbook.
- `wrangler.jsonc` declares the Worker, the `Store` class (`exports`, SQLite), the queues `lacommu-sources`,
  `lacommu-dispatch`, `lacommu-timers` and `lacommu-dlq`, and the vars. `package.json` pins wrangler 4.156.0.

## Operational Workflow
- Production is the Cloudflare Worker `la-commu-discord-bot` (`https://la-commu-discord-bot.aleqsd.workers.dev`):
  Discord delivers `/jobbot` interactions to `POST /interactions`. Deploys are local with `npm run deploy` (there is
  no deploy workflow); first deploy, cutover from the old OVH VPS, monitoring and rollback are in
  `docs/operations.md`.
- `/jobbot post` and `/jobbot preview` are admitted by the Store DO (rate limit, daily guard, persistence), then run
  through the queues: page fetch and extraction, OpenAI, dispatch to the team channels, summary by `PATCH @original`.
  `/jobbot status` answers directly. `GET /health` serves UptimeRobot.
- `/admin/*` (Bearer `ADMIN_TOKEN`, 404 otherwise) handles history import/export/delete, counts and the probes.
- The Python bot is preserved under the tag `python-final`; regenerate golden vectors or run
  `tools/compare_extract.py` from a worktree of that tag.

## Build, Test, and Development Commands
- `npm ci` installs the pinned wrangler; Rust 1.91.0 comes from `rust-toolchain.toml` (with `wasm32-unknown-unknown`).
- `npm test` (`cargo test --workspace`), `cargo fmt --all --check`,
  `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo clippy -p la-commu-discord-bot --target wasm32-unknown-unknown -- -D warnings`.
- `npm run dry-run` builds the Worker with worker-build, checks the bundle without uploading, then checks that no wasm
  function body exceeds 120 KB (`bench/wasm-functions.mjs`: V8 compiles a function whole on its first call, so the
  queue flows are boxed apart in `core::flow::consume`).
- `npm run dev` runs `wrangler dev` locally (DO and queues local). Use `.dev.vars` (from `.dev.vars.example`), the key
  from `node scripts/dev-interaction.mjs keygen`, `node scripts/openai-stub.mjs`, `DEV_MODE=1` and
  `DISCORD_DRY_RUN=1`, then `node scripts/dev-interaction.mjs send status|preview|post …`.
- `npm run bench` is the extraction benchmark gate; run it on a quiet machine.

## Coding Style & Naming Conventions
- Rust 2021, edition-default rustfmt. Non-test code never uses `unwrap`, `expect`, `panic!`, `todo!`,
  `unimplemented!` or unchecked indexing (denied by clippy lints in `core/src/lib.rs` and `src/lib.rs`); model output
  and network input go through total functions.
- Keep logging consistent with emoji-prefixed messages (`🎯`, `📥`, `🌐`, `🤖`, `📤`, `📚`, `⚠️`, `🚫`, `🛑`, …) and
  never log tokens, keys or interaction tokens.
- **Python semantics rule:** user-visible behaviour reproduces the old Python bot byte for byte where the spec says so:
  `str.strip`/`splitlines`/`casefold`, `urllib.parse` for history keys (never WHATWG `url` there), `html.parser` + bs4
  for extraction, Python float and `repr` formatting in texts. Use the helpers in `core::pystr` and `core::pyurl`, and
  check changes against the golden vectors.
- New behaviour goes in `core` behind the ports in `core::io`; the glue only adapts. snake_case for modules and
  functions, PascalCase for types.

## Testing Guidelines
- Tests are native (`cargo test --workspace`, Windows included) and never call Discord, OpenAI or Cloudflare: flows use
  the fakes in `core/tests/common/`, the Store runs over rusqlite.
- Add a test for every behaviour change; golden-vector groups must all stay consumed (`golden_vectors.rs` checks it).
- `core/tests/chaos.rs` sweeps seeded fault-injection runs (racing requests, handovers of 30-49 jobs, admissions
  beside the queue work, some across midnight UTC, Store/Queue/Discord faults incl. SQL errors mid-route, Store
  outages, lost step and DLQ answers, kills (also right after a post or a plan), lost acks, 429 storms, persistent
  and intermittent long 429s with more finalizes of the request, busy copies' sends reporting an error after they
  went out, a ladder of rising faults up to most deliveries failing, a Queues backlog delivering every message minutes
  late, dead letters with new or mixed ids, lost
  sources, crashing timers, dying finalizes) and must find no anomaly (it checks leases at each post, commits, nonces,
  reservations released after a post, the DLQ's give-ups, leases on the finalizes sent in reply to a finalize, stale
  rate-limit give-ups, STR-N13 counted in rate-limit windows since the last post (no livelock, no early give-up),
  the close time of persistently rate-limited requests, busy copies of a request (at most 24 at once, 32 and 48 under
  the 2- and 5-minute backlogs: the highest counts seen are 17, 20 and 37), finalize
  deliveries of a request (at most 1,000 within 10 minutes), summaries,
  rate stamps, the budget of each UTC day, orphan rows, continuation leases no message carries, requests without
  progress and runs that do not end); run the long sweep (`cargo test --release
  -p la-commu-core --test chaos -- --ignored`, more seeds with `CHAOS_SEEDS` and `CHAOS_FROM`, some profiles with
  `CHAOS_ONLY`) after any change to the flows or the Store. The root manifest is a package, so `--test chaos` needs
  `-p la-commu-core` from the repository root.
- Validate glue changes with `wrangler dev` and the dev scripts in dry-run mode.

## Commit & Pull Request Guidelines
- Write imperative commit subjects.
- For PRs include a summary, testing notes, and log excerpts for Discord-facing changes.
- Call out var, secret and `wrangler.jsonc` changes explicitly.

## Security & Configuration Tips
- Never commit secrets: real values are Worker secrets (`npx wrangler secret put`), local ones live in the gitignored
  `.dev.vars`, `.dev-keys/` and `.admin-token`.
- Keep `JOB_TEAM_CHANNEL_IDS` in sync with the live channel ids and `JOBBOT_GUILD_IDS` with the server
  (`node scripts/check-channels.mjs`).
- The Message Content intent is not needed by the Worker; keep it on only while the VPS bot may still run.
- Rotate the Discord, OpenAI and admin tokens as needed (`wrangler secret put`, then no redeploy is required).
