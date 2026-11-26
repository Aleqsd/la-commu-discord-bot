# la-commu-discord-bot

`la-commu-discord-bot` is a Discord bot for the la-commu community. Members give it job links or job posters with
`/jobbot`; it reads each page (or sends each poster to the model), extracts every job offer with the OpenAI API, and
posts one formatted embed per job in the matching team channel (`art`, `game_design`, `dev`, `others`), skipping
offers that were already shared.

It runs on **Cloudflare Workers** (Free plan) as one Rust Worker (workers-rs) with a SQLite Durable Object and four
Queues, receiving Discord interactions over HTTP. It used to be a Python gateway bot on an OVH VPS; that code is
preserved under the git tag `python-final`, and [docs/operations.md](docs/operations.md) describes the cutover.

## Slash commands

All `/jobbot` commands are open to every member of the server; answers are ephemeral (only the caller sees them) and
never ping anyone.

- `/jobbot post reference:<text>`: parses the job URLs (and `image: https://…` poster URLs) in the text and posts
  every job found to its team channel. The caller sees "thinking…", then a summary of what was posted and why
  anything was not. If the work takes more than 13 minutes, the caller gets an interim message and the jobs are still
  posted when they are ready.
- `/jobbot preview reference:<text>`: the same parsing, but only shows where each job would be posted.
- `/jobbot status`: the configured team channels, whether each exists in this server, and how many verified routes
  are cached.

`post` and `preview` are rate-limited per member (20 per hour and 100 per day by default, sliding windows that
survive deploys) and read at most 20 URLs per request. Members with Manage Server or Administrator, and users listed
in `JOBBOT_TRUSTED_USER_IDS`, skip the rate limit and may send 50 URLs. `JOBBOT_GUILD_IDS` restricts `post` and
`preview` to the community's server.

## What it does with a reference

- URLs are taken from the reference in order: pages first, then posters (`image: https://…`), each at most once.
- Each page is fetched with the bot's User-Agent (redirects followed hop by hop, private and local addresses
  refused), decoded with the charset of its `Content-Type`, and turned into text plus its links with the same rules
  as Python's `html.parser` + BeautifulSoup (scripts, styles, navigation and page headers and footers dropped). On
  LinkedIn post pages only the post itself is read: the "More Relevant Posts" block of other people's offers is
  dropped.
- The model (`gpt-6.1-terra` by default, Responses API, JSON output) gets the page text and its links with their
  labels, or the poster URL, and returns every job it finds.
- Each job links to its own posting when the page links to it; when several offers from one page would get the same
  link, they link to the page itself.
- A job is classified into a team from the model's answer, posted in that team's channel, and recorded in the
  duplicate history (normalized job URL, or URL + company + title when offers share a link). A job already in the
  history is skipped and reported.
- Up to 50 jobs per source and 100 per request are processed; a daily guard protects the account's free quotas.

## Architecture

```
Discord ──POST /interactions (Ed25519)──▶ Worker fetch ──▶ Store DO /v1/admit (rate limit, budget, persist)
                                              ├──▶ lacommu-timers   13-minute interim message, 2-hour hard stop
                                              ├──▶ lacommu-sources  page fetch + extraction, then OpenAI + post-processing
                                              └──▶ "thinking…" (deferred, ephemeral)
lacommu-sources ──▶ Store (page records, results) ──▶ lacommu-dispatch: post the jobs, then the summary (PATCH @original)
lacommu-dlq: dead letters end their source with a note, retry a finalize once, or run a timer's stage
UptimeRobot ──▶ GET /health          Operator ──▶ /admin/* (Bearer ADMIN_TOKEN): history, probes
```

- **Two invocations per page:** phase 1 fetches and extracts (the CPU-heavy part), phase 2 calls OpenAI. Each queue
  message has its own CPU and subrequest budget, so a slow page never blocks the others, and each request processes
  at most two sources at a time (never two pages of the same host).
- **The `Store` Durable Object** is the only state: duplicate history, rate-limit stamps, requests, page records,
  channel cache and daily budget, in one SQLite instance. Posting is reserve → post → commit, so a redelivered
  message cannot post a job twice (Discord's `nonce` + `enforce_nonce` covers the last gap).
- **Discord REST** follows discord.py's retry rules and error texts, with breakers that stop calling Discord after a
  401 or a Cloudflare-level 429.
- **Code layout:** all behaviour is in the `core/` crate (`la-commu-core`, no Workers dependency, tested natively);
  `src/glue/` only adapts it to workers-rs.

```
Cargo.toml / Cargo.lock      workspace + the Worker crate (cdylib)
wrangler.jsonc               Worker, Durable Object, queues, vars (wrangler 4.156.0 pinned in package.json)
src/lib.rs, src/glue/        entrypoints, Store DO, transports (fetch, OpenAI, Discord, queues, DO stub), config, logs
core/src/                    the bot: config, interactions, admission, fetch, extractor, OpenAI, jobs, history,
                             embeds, Discord client, Store logic, flows; core/tests/ (fakes + SQLite)
bench/                       extraction benchmark (gate 5.7.1)
scripts/                     commands.json and the operator / local-dev scripts
tools/                       generators of the Unicode, entity and charset tables, golden vectors, parity check
docs/operations.md           deploy, migration, cutover, monitoring and rollback runbook
```

## Configuration

Secrets (`npx wrangler secret put NAME`): `DISCORD_BOT_TOKEN`, `OPENAI_API_KEY`, `DISCORD_PUBLIC_KEY` (the
application's verify key), `JOB_TEAM_CHANNEL_IDS`, and optionally `JOBBOT_TRUSTED_USER_IDS`, `JOBBOT_GUILD_IDS` and
`ADMIN_TOKEN`. Vars live in `wrangler.jsonc`:

| Var | Default | Meaning |
|---|---|---|
| `LOG_LEVEL` | `INFO` | `DEBUG`, `INFO`, `WARNING`, `ERROR` |
| `OPENAI_MODEL` / `OPENAI_IMAGE_MODEL` | `gpt-6.1-terra` | Text pages / posters |
| `OPENAI_TEMPERATURE`, `OPENAI_REASONING_EFFORT` | unset | Sent only when set |
| `MAX_SCRAPE_BYTES` | `3000000` | Bytes read from a page |
| `REQUEST_TIMEOUT` / `RESPONSE_TIMEOUT` | `30` / `120` | Page fetch / OpenAI attempt timeout, in seconds |
| `JOBBOT_MAX_REQUESTS_PER_HOUR` / `_PER_DAY` | `20` / `100` | Per member, `post` + `preview` (`0` disables) |
| `SOURCE_LANES` | `2` | Sources of one request processed at once (1 = strictly sequential) |
| `MAX_JOBS_PER_SOURCE` / `MAX_JOBS_PER_REQUEST` | `50` / `100` | Job caps |
| `DAILY_SOURCES_MAX` / `DAILY_ROWS_MAX` | `400` / `20000` | Daily account guard |
| `EXTRACT_MAX_TAGS`, `EXTRACT_MAX_SCANNED_TAGS`, `EXTRACT_MAX_LINKS`, `EXTRACT_MAX_HREFS` | `25000`, `60000`, `500`, `1500` | Extraction CPU caps |
| `FETCH_ACCEPT_ENCODING` | `default` | `identity` disables compressed page downloads |

`JOB_TEAM_CHANNEL_IDS` maps teams to channel ids of the server, for example
`art:111111111111111111,game_design:222222222222222222,dev:333333333333333333,others:444444444444444444`; all four
teams are required. An invalid configuration makes every command answer "The bot is misconfigured" and `/health`
answer 503; the reason is in the logs (`🛑 Invalid configuration: …`).

## Local development

Prerequisites: Rust 1.91.0 (`rust-toolchain.toml` installs it with the `wasm32-unknown-unknown` target), Node 22 or
newer, then `npm ci`, which installs the pinned wrangler.

```sh
cp .dev.vars.example .dev.vars                 # gitignored
node scripts/dev-interaction.mjs keygen        # prints the public key: put it in DISCORD_PUBLIC_KEY in .dev.vars
# in .dev.vars: dummy DISCORD_BOT_TOKEN / OPENAI_API_KEY, and OPENAI_BASE_URL=http://127.0.0.1:8788/v1
node scripts/openai-stub.mjs                   # terminal 1: offline stand-in for the Responses API
npm run dev                                    # terminal 2: wrangler dev on :8787; the DO and queues run locally
node scripts/dev-interaction.mjs send ping
node scripts/dev-interaction.mjs send status
node scripts/dev-interaction.mjs send preview "https://jobs.lever.co/…"
node scripts/dev-interaction.mjs send post "https://jobs.lever.co/…"
node scripts/dev-interaction.mjs send ping --tamper            # 401
```

With `DEV_MODE=1` and `DISCORD_DRY_RUN=1` (the example's defaults) nothing reaches Discord: every call is logged as
`🧪 Dry run: {method} {route} {payload}` (webhook tokens redacted) and answered like Discord would, with the
configured team channels present in the server. Watch the logs for `📥`, `🌐`, `🤖`, `📤`, `📚`. Wrangler lets the
process environment override `.dev.vars`, so start it from a shell without real keys in the environment.

## Tests and checks

```sh
npm test                    # cargo test --workspace (native, Windows included)
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p la-commu-discord-bot --target wasm32-unknown-unknown -- -D warnings
npm run bench               # extraction benchmark gate (run on a quiet machine)
npm run dry-run             # wrangler deploy --dry-run --outdir dist, then no wasm function over 120 KB
```

The tests cover every Python test of the old bot plus the new behaviour (Store state machine over real SQLite, the
queue flows through a simulator, the Discord retry policies, the fetch rules) and the golden vectors generated with
CPython 3.13.2 + BeautifulSoup 4.13.5. `core/tests/chaos.rs` replays seeded runs of two racing requests (up to 49 jobs,
handed over to continuations) under Store, Queue and Discord faults (Store outages, 429 storms, persistent and
intermittent long 429s with more finalizes of the request arriving), killed invocations, lost acks, lost messages and
dead letters, sends reporting an error after they went out, up to a ladder of faults where most deliveries fail, and
a Queues backlog delivering every message minutes late, with admissions running beside the queue work, some across
midnight UTC (`cargo test --release -p
la-commu-core --test chaos -- --ignored` for the long sweep). `core/tests/compat_*.rs` carry the databases and queue
messages that the deployed versions wrote through the Store upgrade. CI (`.github/workflows/ci.yml`) runs the
same checks on every push and pull request, without any secret.

## Deploy

Deploys are local: `npm run deploy` builds the Worker (`worker-build --release`) and uploads it with your
`CLOUDFLARE_API_TOKEN`. Queue messages and the Store's data survive deploys. The first deploy (queues, secrets,
history import) and the cutover from the VPS are described step by step in [docs/operations.md](docs/operations.md),
with monitoring and rollback.

## Admin and duplicate history

`/admin/*` routes need `Authorization: Bearer $ADMIN_TOKEN` and answer 404 otherwise:

- `node scripts/import-history.mjs <posted_jobs.log> [--dry-run]` imports a history file (idempotent);
- `node scripts/export-history.mjs [out]` exports the posted keys;
- `DELETE /admin/history?key=…` removes one key so a job can be posted again;
- `GET /admin/history/count`, `GET /admin/requests` give counts;
- `node scripts/probe.mjs …` runs the CPU and page probes used to tune the extraction caps.

The scripts read `ADMIN_TOKEN` and `LACOMMU_URL` from the environment and never print them. Discord-side scripts
(`register-commands.mjs`, `set-interactions-endpoint.mjs`, `check-channels.mjs`) read `DISCORD_BOT_TOKEN`.

## Monitoring

- `GET /health` (also `/` and `/healthz`) answers `{"status": "ok"}`, or 503 `{"status": "misconfigured"}` when the
  configuration or the public key does not parse. UptimeRobot watches it
  (https://stats.uptimerobot.com/Q2aJxylmN9/801513961).
- Workers Logs keep every log line (emoji-prefixed, as before); `npm run tail` follows them live. Dead letters show
  as `🪦`, refused work because of the daily guard as `📊 Daily capacity reached`.
