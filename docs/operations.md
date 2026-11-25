# Operations runbook

This is how la-commu-discord-bot is deployed, migrated, cut over, watched and rolled back on Cloudflare Workers
(Free plan). Every command runs from the repository root. Secrets are read from the environment or from stdin and
never printed; nothing in this repository holds a real value.

## What runs where

| Piece | What it is |
|---|---|
| Worker `la-commu-discord-bot` | Rust (workers-rs 0.9.0). `fetch` serves `POST /interactions`, `GET`/`HEAD` `/`, `/health`, `/healthz` and `/admin/*`. `queue` consumes the four queues below. `start` installs the panic hook and warms the extractor up |
| Durable Object `Store` | One SQLite instance (`STORE.get_by_name("main")`): duplicate history, rate-limit stamps, requests and their sources, page records, channel cache, daily budget. Storage only: no fetch, timers or alarms |
| Queue `lacommu-sources` | Page fetch and extraction (`fetch`), then the OpenAI call and post-processing (`parse`); CPU probes |
| Queue `lacommu-dispatch` | `finalize`: posting jobs to the team channels and the summary (post), the preview embed (preview) |
| Queue `lacommu-timers` | The 13-minute interim message and the 2-hour collection hard stop |
| Queue `lacommu-dlq` | Dead letters of the three queues above, consumed: a dead source ends with an "internal error" note, a dead finalize gets one more try and the next one closes the request without a summary (`🪦 Gave up`), unless the dispatch moved on in between (a job recorded starts the count again). A dead finalize is counted only when it held the request's lease, or when nobody holds a live one, so the DLQ never closes a request under a live lease. One that handed the request over to a continuation that has not started frees the continuation's lease, and the continuation or the retry, whichever comes first, resumes the request; one that did not hold the lease while another finalize holds a live one gets one more try that waits behind that lease (a running holder finishes the request; if the holder is dead, the retry resumes the request once its lease expires). Neither is counted. Each retry, like the copy a busy finalize sends of itself, carries a lease of its own (`retry-{n}`, `copy-{n}`), so its own dead letter is recognised whatever message id Queues gives it. A dead letter delivered again gets the same answer. A dead timer still runs its stage (a dead 13-minute timer schedules the 2-hour hard stop without the interim message; a dead hard stop abandons the unfinished sources) |
| Public URL | `https://la-commu-discord-bot.aleqsd.workers.dev` (`workers_dev: true`, no routes; `preview_urls: false`, so versions get no preview URL) |

### Secrets and vars

| Name | Kind | Notes |
|---|---|---|
| `DISCORD_BOT_TOKEN` | secret, required | Bot REST calls (channel lookups and posts) |
| `OPENAI_API_KEY` | secret, required | |
| `DISCORD_PUBLIC_KEY` | secret, required | The application's hex `verify_key`. Missing or invalid: every interaction gets 401 and `/health` answers 503 |
| `JOB_TEAM_CHANNEL_IDS` | secret, required | `art:…,game_design:…,dev:…,others:…`, same syntax and errors as the Python bot |
| `JOBBOT_TRUSTED_USER_IDS` | secret, optional | Members who skip the rate limit and may send 50 URLs |
| `JOBBOT_GUILD_IDS` | secret, optional | Guilds allowed to run `post`/`preview`. Unset means every guild |
| `ADMIN_TOKEN` | secret, optional | At least 32 characters; enables `/admin/*` |
| `LOG_LEVEL`, `OPENAI_MODEL`, `OPENAI_IMAGE_MODEL`, `MAX_SCRAPE_BYTES`, `REQUEST_TIMEOUT`, `RESPONSE_TIMEOUT`, `JOBBOT_MAX_REQUESTS_PER_HOUR`, `JOBBOT_MAX_REQUESTS_PER_DAY` | vars (`wrangler.jsonc`) | As in the Python bot |
| `SOURCE_LANES` (2), `MAX_JOBS_PER_SOURCE` (50), `MAX_JOBS_PER_REQUEST` (100), `DAILY_SOURCES_MAX` (400), `DAILY_ROWS_MAX` (20000) | vars | Concurrency per request, job caps, daily account guard |
| `EXTRACT_MAX_TAGS` (25000), `EXTRACT_MAX_SCANNED_TAGS` (60000), `EXTRACT_MAX_LINKS` (500), `EXTRACT_MAX_HREFS` (1500), `FETCH_ACCEPT_ENCODING` (`default`) | vars | CPU tuning without a code change (edge gate, below) |
| `OPENAI_TEMPERATURE`, `OPENAI_REASONING_EFFORT` | optional vars, unset | Sent only when set |
| `DEV_MODE`, `OPENAI_BASE_URL`, `DISCORD_DRY_RUN` | `.dev.vars` only | Honoured only with `DEV_MODE=1`; elsewhere ignored with `⚠️ Ignoring {name} outside DEV_MODE` |

A var changes with an edit of `wrangler.jsonc` and `npm run deploy`; a secret with `npx wrangler secret put NAME`
(stdin). The configuration is parsed once per isolate: an error is logged as `🛑 Invalid configuration: …`, every
command then answers "The bot is misconfigured", and `/health` answers 503. Queue messages in flight wait for a
fix: they are retried after 2, 10, 30 and 60 minutes, then after 30 and 60 more minutes in `lacommu-dlq`, and are
dropped about 3 hours after the first refusal. Fix a broken secret within that time.

## 1. Local checks before any deploy

```sh
npm ci                                   # wrangler 4.156.0, pinned
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p la-commu-discord-bot --target wasm32-unknown-unknown -- -D warnings
cargo test --workspace
npm run bench                            # gate 5.7.1 (quiet machine)
npm run dry-run                          # wrangler deploy --dry-run --outdir dist, then no wasm function over 120 KB
```

The real-page parity check (gate 5.7.3) runs `tools/compare_extract.py` from a worktree of the `python-final` tag.
A host that refuses the bot's User-Agent is downloaded with `--user-agent` (both extractors still read the same
bytes; the report flags the page). Last run, 2026-11-24: 27 real pages identical with no cap hit, covering LinkedIn
posts, Lever, Greenhouse, SmartRecruiters, Workable, Recruitee, studio sites, Welcome to the Jungle (browser
User-Agent) and a Workday career site (httpx's default User-Agent; the Workday URL of `posted_jobs.log` refuses
every client tried, section 4).

### Deliberate differences from the Python bot

The parity check and the golden vectors expect these differences (design 8.4); anything else is a bug:

- Sources of one request run two at a time, never two pages of one host at once (`SOURCE_LANES=1` restores
  Python's strict order). After 13 minutes the user gets an interim message; collection stops at 2 hours, and the
  jobs found are posted even when the 15-minute token no longer allows the summary.
- Job caps (50 per source, 100 per request), the daily account guard and the optional guild allowlist, each with
  its own note or notice; extraction caps that cut a page are reported in the summary.
- The model's answer: `_extract_jobs` stops after 200 candidates, and NaN, Infinity and lone surrogates are
  rejected (serde_json).
- A character reference to a lone surrogate in page text (`&#xD800;` to `&#xDFFF;`) becomes U+FFFD, where
  `html.parser` + bs4 keep the lone surrogate (`chr(0xD800)`): a Rust string cannot hold one. Attribute values
  already give U+FFFD in both (`html.unescape`).
- Unknown marked sections (`<![foo[…`) are skipped instead of aborting the command (Q27).
- No DNS or peer-address checks before a fetch; the own-hostname deny-list and `global_fetch_strictly_public`
  replace them.
- OpenAI: `post` gets 3 tries per source and `preview` one, and `store: false` is sent. Discord: 10 s per attempt,
  breakers after a 401 or a Cloudflare-level 429, and a 401 with code 50027 on the summary edit counts as expired.
- Charsets decoded through `encoding_rs` can differ from Python's codecs on undefined bytes (UTF-8, Latin-1, ASCII
  and cp1252 are exact); `str.lower()` uses Unicode 16 where Python 3.13 uses 15.1; Python's `re.I` folding
  oddities are not reproduced.
- The final URL is serialized the WHATWG way; the status footer counts persisted routes; a cached channel is
  re-verified every 24 h (a renamed channel can keep its old name for a day); an empty reference gets its error
  card without "thinking…" first.

### Known residuals

What the bot accepts under faults (Store answers lost, invocations killed). `core/tests/chaos.rs` counts the first,
the dropped dead letters, the failed admission undos and the DLQ give-ups below, and flags anything else:

- **A job posted but never committed can be posted again after 15 minutes.** A delivery that posted a job and
  died before recording it (a kill, or a Store call that failed before it applied) leaves the job's reservation;
  its redelivery posts it again under the same nonce (Discord keeps one message) and records it. If two deliveries
  in a row die at that job, the third skips it as poison (`🧨 Skipped job {seq} of request {id} after 2 crashed
  deliveries`, "Couldn't post a job from …" in the summary) and keeps the reservation, which stops other requests
  for 15 minutes only. A request finalized later (typically at its 2-hour hard stop, after a lost source) can then
  post the job a second time. The same happens when the DLQ gives the request up before that job was recorded.
  The `safety-nets` chaos profile (lost source messages, crashing timers, 2 % Store faults, kills) sees it in 2 runs
  of 3,000, and the profiles with heavy faults and dead letters under new ids in 2 (`heavy-lost+new-ids`) and 2
  (`everything-max`) of 3,000; other profiles never did. Not fixed, because each remedy costs more than it saves:
  keeping such a reservation fresh longer (24 h, or while its request is open)
  gives false "already posted" notes for jobs that were not posted, beyond the 15 minutes the design accepts;
  counting a crash only when the dead delivery had reserved the job makes a deterministic crash before the first
  reservation of a chunk loop until the DLQ closes the request without a summary, instead of skipping one job; and
  recording a failed delivery as clean (so that it never counts) keeps re-posting the job under its nonce for as
  long as the Store fails, past Discord's few-minute nonce window.
- **Lost Store answers count as crashed chunks.** The Store cannot tell a delivery that died from one that lost
  the `/plan` or `/step` answer; two such at one job make it poison although it was never posted (it is reported
  as "Couldn't post a job from …" and can be re-posted with `/jobbot post`), and one such at the job where a
  rate-limited dispatch gives up keeps that job's reservation (below).
- **An admission whose five undo attempts all fail** (the Store unreachable for about 7.5 s) holds its rate slot
  and shows in `/admin/requests` until the 48 h GC (`🚫 Could not release the admission of interaction {id}`). The
  chaos harness counts such a request apart instead of flagging it as left open; its profiles have not met one yet
  (the round-3 chaos verifier saw it with Store outages and new dead-letter ids).
- **A job whose re-post fails after a crash** is reported failed although the first post may be in the channel;
  its reservation stops other requests for 15 minutes. The same when a delivery died at that job (whether it had
  planned there or reached it after committing earlier jobs) and the re-posts are rate-limited until the dispatch
  gives up (5 rate-limited continuations at that job, whichever finalize of the request met them): the summary says
  ``Failed to post `{title}` to #{channel}: Discord kept rate-limiting the bot`` and the job keeps its reservation.
- **A dead letter whose three DLQ deliveries all fail is dropped by Queues** (`max_retries` 2 on `lacommu-dlq`): if
  it carried a request's retry, the request stays dispatching until its 13-minute timer sends a finalize, or until
  the 48 h GC when that timer has already run; if it carried the give-up, `🪦 Gave up` is never logged. A sender
  whose handover answer was lost and whose dead letter is dropped also leaves its continuation's lease holding the
  request for up to 3 minutes. The chaos profiles see it in up to 2 runs of 100 with heavy Store faults
  (`handover+heavy` 5, `heavy-lost+new-ids` 15, `everything-max` 47 of 3,000), and with Store outages of 30-150 s,
  in which every delivery of a dead letter can fail (`outage` 11, `outage-lost` 33, `r3-outage+new-ids` 4 of 3,000).
- **A dead letter with a new message id can hold a request back for up to 3 minutes.** A finalize sent without a
  lease (when the request became ready, or by a timer) is recognised by its message id: when it held the lease, or
  handed the request over and died before sending its continuation, its dead letter frees the lease at once. With a
  new id the Store cannot tell it from another finalize, so its retry, not counted, waits for that lease to expire
  (180 s). Busy copies, continuations and retries carry a lease of their own and are recognised either way. With
  kept ids the chaos profiles never see a request held that way for more than 49 s outside a Store outage (during
  one, nothing can take the lease back until the Store answers again).
- **The DLQ closes a dispatch whose finalizes keep dying at one job, without a summary.** A dead finalize gets one
  more try; a second one with no job recorded in between closes the request (`🪦 Gave up`): the jobs not posted yet
  are dropped and the user gets no summary. A job recorded (posted or reported) starts the count again, so a
  dispatch that keeps moving on, however slowly, is never given up; since the dispatch moves on at most once per
  job, finalizes that keep dying still end it. Only heavy faults get there: per 1,000 chaos runs, `rl-storm+new-ids`
  2 (28 jobs left unposted), `new-ids+deaths` 120 (1,954), `everything-max` 10 (201), `heavy-lost+new-ids` 133
  (1,941) and `handover+heavy` 81 (1,491), against 440, 495, 416, 595 and 682 (5,511, 8,538, 5,727, 14,904 and
  19,487 jobs) when progress did not count. Those faults (a fifth of the queue sends reporting an error after they
  went out, a tenth of the Store calls failing) also make busy copies multiply: each send that reports an error is
  retried, so a busy finalize can leave two copies, and the copies end only when the request closes. A request that
  stays open longer under them costs more deliveries: 1,031 per run at the 99th percentile in `heavy-lost+new-ids`
  (152 when the DLQ gave such requests up early), at most 3,988.
- **A death that the previous Store version saw is not remembered after a deploy.** This version remembers where each
  delivery that died with its chunk open stood (`died_cursor`), so a rate-limited give-up keeps the reservation of a
  job such a delivery may have posted. `8815634` (and `01b8dfe`) record only the deaths at the cursor a delivery
  planned at: if their `/plan` saw a delivery that had moved the cursor, posted the job there and died, this version
  does not know it, and a rate-limited give-up of that request after the deploy deletes the job's reservation (and
  counts the job as not posted), so another request can post it again. The round-3 compatibility verifier's
  mixed-version simulation, deploying with requests in flight, met it in 46 of 15,000 runs. Deploying, rolling back
  and rolling forward only while no request is collecting, ready or dispatching (section 9) leaves no request that
  could meet it; marking the open requests once at the upgrade instead would not cover a roll-forward after a
  rollback.

## 2. Resources, secrets and the first deploy

Run with `CLOUDFLARE_API_TOKEN` already in the environment.

```sh
npm ci
npx wrangler queues create lacommu-sources  --message-retention-period-secs 86400
npx wrangler queues create lacommu-dispatch --message-retention-period-secs 86400
npx wrangler queues create lacommu-timers   --message-retention-period-secs 86400
npx wrangler queues create lacommu-dlq      --message-retention-period-secs 86400
```

Secrets go through stdin so their values are never shown. The current values live in the VPS env file; run this
block in Git Bash and the values go straight from the VPS into wrangler (double quotes are stripped as systemd does,
empty values are skipped):

```sh
ENV_FILE='~/GitHub/la-commu-discord-bot/la-commu-discord-bot.env'      # "~" expands on the VPS
get() { ssh ovh "sed -n 's/^$1=//p' $ENV_FILE | head -n1 | tr -d '\"'"; }
for k in DISCORD_BOT_TOKEN OPENAI_API_KEY JOB_TEAM_CHANNEL_IDS JOBBOT_TRUSTED_USER_IDS; do
  v="$(get "$k")"
  if [ -n "$v" ]; then printf '%s' "$v" | npx wrangler secret put "$k"; else echo "skipped $k (empty)"; fi
done; unset v
DISCORD_BOT_TOKEN="$(get DISCORD_BOT_TOKEN)" node scripts/set-interactions-endpoint.mjs --verify-key \
  | npx wrangler secret put DISCORD_PUBLIC_KEY
node -e "process.stdout.write(require('crypto').randomBytes(32).toString('hex'))" > .admin-token   # gitignored
npx wrangler secret put ADMIN_TOKEN < .admin-token     # keep it in the password manager; delete the file after cutover
```

In PowerShell, one value is `$env:OPENAI_API_KEY | npx wrangler secret put OPENAI_API_KEY` (wrangler trims the
trailing newline). The first `secret put` creates a draft Worker, which the deploy replaces.

```sh
npx wrangler secret list            # names only: 6 secrets (5 if JOBBOT_TRUSTED_USER_IDS was empty)
npm run deploy                      # worker-build + upload; creates the Store class (exports)
curl -fsS -A "la-commu-ops/2.0" https://la-commu-discord-bot.aleqsd.workers.dev/health    # {"status": "ok"}; 503 = misconfigured
```

Requests to `*.workers.dev` from scripts need a descriptive `User-Agent` (Browser Integrity Check answers library
defaults with error 1010); the scripts send `la-commu-ops/2.0 (+https://github.com/Aleqsd/la-commu-discord-bot)`.

## 3. Data migration

**`posted_jobs.log`** (1,124 lines on the VPS):

1. `scp ovh:/home/ubuntu/GitHub/la-commu-discord-bot/data/posted_jobs.log ./migration/` (`migration/` is gitignored).
2. `node scripts/import-history.mjs migration/posted_jobs.log --dry-run`: expect at most 1,124 unique non-blank lines.
3. The import, in chunks of 200 lines:
   `ADMIN_TOKEN="$(cat .admin-token)" LACOMMU_URL=https://la-commu-discord-bot.aleqsd.workers.dev node scripts/import-history.mjs migration/posted_jobs.log`.

Lines are stored verbatim. Legacy URL lines keep matching through the legacy key; legacy text lines are imported and
never match, which is harmless. The import is an upsert to "posted", so re-running it is safe. The final delta
import happens **after the VPS stops and before the endpoint switch** (cutover, below).

**`pending_requests.json`** is not migrated: its entries have no valid interaction token, and their retries were
silent. Check it before stopping the VPS: empty, or only entries with `attempts >= 3`, means nothing to do; entries
with `attempts < 3` mean restarting the VPS bot once before cutover so it retries them, or asking the requesters to
run the command again after cutover.

Rate-limit windows, the channel cache and the daily budget start empty, as after a restart today.

## 4. Edge gate (after the first deploy, before the endpoint switch)

The probes run the real consumer path with no Discord interaction and no rate limit (they count toward the daily
budget). Results are read in Workers Logs (`cpuTime`, `outcome`) and with `node scripts/probe.mjs --get <id>`.

```sh
export ADMIN_TOKEN="$(cat .admin-token)" LACOMMU_URL=https://la-commu-discord-bot.aleqsd.workers.dev
node scripts/probe.mjs --cpu <iterations> queue        # also: do, http (the control)
echo '{"pages":["https://fr.wikipedia.org/wiki/France"],"openai":"canned","accept_encoding":"identity"}' > probe.json
node scripts/probe.mjs probe.json                      # prints the probe id
node scripts/probe.mjs --get probe-0123456789abcdef    # sources, issues, jobs, page debug data
```

Synthetic pages: `{"pages":[{"synthetic":"adversarial"}]}` (also `dense`, `spa`). `"openai":"canned"` replaces the
OpenAI call with an embedded 3-job answer at no cost; `"real"` calls OpenAI.

| Step | What is measured | Decision |
|---|---|---|
| a. CPU ceiling | `--cpu` with iteration counts calibrated locally to about 15, 30 and 60 ms of desktop CPU, 10 runs each, in `queue` and `do` (`http` as the control). Keep the first run after a deploy (a fresh isolate) apart: compared with the next runs, it shows whether the start-up warm-up (about 4 ms desktop) is billed to the first invocation | Consumers survive 30 ms consistently: keep the defaults. Kills above about 10-15 ms: apply c-e |
| b. Decompression and body reading | Wikipedia France with `accept_encoding` `default` and `identity`. `--get` shows the page's `bytes` and `chunks` in its debug data: `chunks` counts the reads that `src/glue/page_body.js` made on the response stream, after which the body crosses into wasm in one copy. Its first buffer is the declared `Content-Length` + 1 (at least 64 KiB, at most the cap; for a compressed response that is the compressed size), or 256 KiB without one, and it doubles: 2 reads means one buffer, 4-7 means it grew | More than 1 ms of `cpuTime` per MB for decompression: set `FETCH_ACCEPT_ENCODING=identity`. The identity probe's phase-1 `cpuTime` minus the warm extraction of the same page (gate c, or the local bench × 2) is what reading the body costs. Read through `ByteStream`, one crossing into wasm per stream chunk, it cost about 40 µs per chunk (1,425 chunks for this page on 2026-11-25), far over 1 ms per 3 MB: `src/glue/page_client.rs` now reads the body in one piece (`readAtLeast` into one buffer, one copy into wasm; design 5.1, M1). More than 1 ms per 3 MB again: profile that reader under `wrangler dev` (inspector `Profiler.start`/`stop` around a probe; the non-idle samples between the `🕸️` and `✅` lines × 0.53 ms, workerd's sampling tick, are the isolate's own CPU) |
| c. Phase-1 CPU | Wikipedia France, a Lever board, a LinkedIn post, `{synthetic:"adversarial"}`, `{synthetic:"spa"}`, canned OpenAI, cold (first probe after each of 3 deploys) and warm (10 each). A cold `fetch` compiles its own flow only (about 42 KB of wasm, 1 ms desktop; `core::flow::boxed`), not every flow (165 KB, 5-6 ms, before the flows were boxed) | Warm p99 ≤ 7 ms and no `exceededCpu`: keep the caps. Otherwise set `EXTRACT_MAX_TAGS` 15000, `EXTRACT_MAX_SCANNED_TAGS` 40000, `EXTRACT_MAX_HREFS` 1000, `EXTRACT_MAX_LINKS` 300, `MAX_SCRAPE_BYTES` 2000000 and re-measure. Cold `exceededCpu` on at most 1 of 5 pages is accepted (the crash-degraded redelivery recovers it); on more, halve those caps once more |
| d. Phase-2 and finalize CPU | Canned OpenAI, warm (10 runs), and cold: the `parse` and the `finalize` invocations of the first probe after each of the 3 deploys of c, read separately. The start-up warm-up (`warmup::run`) compiles only the extraction and the request bodies, so the first phase-2 or finalize run of an isolate also compiles its own flow (about 38 KB and 48 KB of wasm, 1 ms desktop each) and the response parsing, post-processing and embed code (about 3.6 ms desktop) | Warm p99 ≤ 5 ms; otherwise `MAX_JOBS_PER_SOURCE` 25. Cold without `exceededCpu`, or outcome A in a: keep. Cold `exceededCpu` with outcome B: if a shows that start-up CPU is not billed to the first invocation, switch `start()` in `src/glue/mod.rs` to `la_commu_core::warmup::run_full()` (all five steps of design 5.5, tested in `core`; `npm run bench` prints its cost as the five-step warm-up, about 8 ms desktop against about 4.5 ms for `warmup::run`) and redeploy; if it is billed, keep `warmup::run` and set `MAX_JOBS_PER_SOURCE` 25 (a killed parse before `/source_done` repeats one OpenAI call; after it, the redelivery re-sends the claims and the finalize) |
| e. Memory | Three probe requests at once (5 × 3 MB pages in flight) | No `exceededMemory` |
| f. Egress | Canned probes on the ~20 real URLs of gate 5.7.3 | A page that Python fetches locally must fetch from the Worker too. Hosts that fail only from Cloudflare are recorded below; the cutover proceeds |

Hosts that fail only from Cloudflare egress: none (2026-11-25, 36 URLs: the 25 that Python fetches locally fetch
from the Worker, with byte counts within a few % of the local copies; the 11 that fail locally with 404, 403, 410,
429 or 500 fail from the Worker too).

Hosts that already refuse the bot locally (not a Cloudflare effect: the Python bot sends the same User-Agent, so
gate f leaves them out): Welcome to the Jungle answers 403 to the bot's User-Agent and 200 to a browser's; Workday
career sites (`*.myworkdayjobs.com`) answer the bot's User-Agent with 406 (empty body) or a Cloudflare JavaScript
challenge (429); the one in `posted_jobs.log` refuses every client tried, a browser User-Agent included, and a
Workday page that does load has no text (re-checked 2026-11-25). Links to them end with "Couldn't fetch content
from …" in both bots; posters (`image:`) of those offers work.

### Results (2026-11-25)

Version `0e0a109d` (code `01b8dfe`). A sequential runner drove the probe API (one probe at a time, canned OpenAI)
and read `cpuTime` from Workers Logs, warm unless stated: 87 steps, 103 sources, every invocation `ok`, no
`exceededCpu` and no `exceededMemory`.

| Gate | Measured | Decision |
|---|---|---|
| a | Busy loop calibrated on the edge (1 M iterations ≈ 2.5 ms). Queue: 15 / 29 / 59 ms medians at 6 M / 12 M / 24 M iterations, 10/10 ok each; DO: 13 / 25 / 50 ms, 10/10 ok; HTTP control 16 / 25 ms ok. The first queue run after the deploy took 27 ms against 15 ms warm: start-up CPU is billed to the first invocation | Outcome A: keep the defaults |
| b | Wikipedia France (2,915,967 bytes, about 1,425 chunks): phase 1 median 76 ms with `default`, 79 ms with `identity` | Decompression is free: keep `default`. Reading the stream cost about 40 µs per chunk: replaced by the single-read reader (below) |
| c | Wikipedia 75-121 ms; Lever board (720 KB, 352 chunks) median 19.5 ms, max 33; LinkedIn post (159 KB) median 9, max 26; synthetic adversarial median 15, spa 9; 36 real job pages median 4, p90 13, max 27. Cold: first probe after the deploy 75 ms (Wikipedia) | Warm p99 is above 7 ms, but a showed no kill up to 120 ms: keep the caps (lowering them would cut the extraction of large pages for no measured benefit). The two extra cold deploys were skipped: under outcome A no cold result changes a decision |
| d | Phase 2 (3 canned jobs): medians 2-6 ms, p90 ≤ 10, max 15 (cold isolate). Finalize: medians 1-3 ms, max 25 (cold) | Outcome A: keep `warmup::run` and `MAX_JOBS_PER_SOURCE` 50 |
| e | 3 probes at once × 5 pages of 1.4-2.9 MB (15 sources): all done, phase 1 43-122 ms | No `exceededMemory` |
| f | 36 URLs of gate 5.7.3 (see above) | No host fails only from Cloudflare |

Version `284b84da` (code `8815634`, single-read page bodies), same 87 steps: phase 1 medians Wikipedia 76 → 25 ms
(`identity` 79 → 28; cold, first probe after the deploy, 75 → 61), Lever 19.5 → 8, LinkedIn 9 → 6.5, gate e 62 → 19 (max 122 → 26), real job pages p90 12.5 → 8
(max 27 → 19); a page takes 2-6 reads instead of 78-1,472 chunks. The synthetic pages (no stream) and phase 2 are
unchanged within the run-to-run spread (about ±3 ms). Egress results identical for all 36 URLs; every invocation
`ok`.

## 5. Cutover

1. **Local gates pass** (section 1) and the real-page parity of gate 5.7.3.
2. **Deploy** (section 2). `/health` answers 200. Run the first history import and check that
   `GET /admin/history/count` matches the dry-run count.
3. **Edge gate** (section 4). Apply its decisions (vars) and redeploy if anything changed.
4. **Register the commands:** `node scripts/register-commands.mjs` (the same command the VPS registers at start;
   idempotent). Run `node scripts/set-interactions-endpoint.mjs --show`; if `bot_public` is true, turn "Public Bot"
   off in the Developer Portal.
5. **Restrict to the guild:** `node scripts/check-channels.mjs`, then
   `printf '%s' '<guild id>' | npx wrangler secret put JOBBOT_GUILD_IDS`.
6. **Stop the VPS.** Wait until its logs show no request in flight, handle `pending_requests.json` (section 3), then
   `sudo systemctl stop la-commu-discord-bot && sudo systemctl disable la-commu-discord-bot` (disabling prevents its
   `tree.sync()` on reboot). **Downtime starts here**: commands answer "The application did not respond".
7. **Delta import:** copy `posted_jobs.log` again and re-run the import (an idempotent upsert).
8. **Switch the endpoint:**
   `node scripts/set-interactions-endpoint.mjs https://la-commu-discord-bot.aleqsd.workers.dev/interactions`.
   Discord now delivers interactions over HTTP. **Downtime ends** (typically 2-5 minutes). The VPS is stopped and the
   history is complete, so nothing can be posted twice.
9. **If Discord refuses the URL** because Browser Integrity Check blocks its probe: add
   `"routes": [{"pattern": "la-commu-bot.zqsdev.com", "custom_domain": true}]` (keeping `"workers_dev": true`),
   deploy, and repeat step 8 with that hostname.
10. **Canary in Discord:** `/jobbot status`, then `/jobbot preview` on a known Lever URL and on a poster, then one
    real `/jobbot post`. Check Workers Logs for errors and compare `cpuTime` with the design's budgets (admission
    ≤ 0.5 ms, phase 1 typical 1.5 ms, phase 2 ≤ 1.5 ms, dispatch ≤ 2 ms per chunk, desktop figures; edge ≈ ×2).
11. **UptimeRobot:** change the monitor URL to `https://la-commu-discord-bot.aleqsd.workers.dev/health` (keyword `ok`).
12. **Keep the VPS checkout, env file and data for 30 days**, and keep the Message Content intent on until then (the
    gateway bot cannot log in without it).

Cutover record (2026-11-25, UTC): commands registered 12:29 (global, `contexts [0]`, `integration_types [0]`); VPS
unit stopped and disabled 12:29:40; delta import 0 new (the final `posted_jobs.log` was identical, 1,124 lines);
endpoint accepted 12:29:52. First interactions: `/jobbot status` 13:02:10 (31 ms CPU, cold isolate); four real
`/jobbot post` 14:00-14:03, each posted with no issue.

## 6. Health and monitoring

- **Liveness:** UptimeRobot watches `/health`, which answers 503 when the configuration or `DISCORD_PUBLIC_KEY` does
  not parse (the details are in the logs).
- **Interactions and consumers:** Workers Logs (observability is on, head sampling 1) with its error view
  (`exceededCpu`, `exceededMemory`, exceptions), and `npm run tail` for a live view.
- **Dead letters:** search Workers Logs for `🪦`. `npx wrangler queues info lacommu-dlq` shows the backlog, which
  stays at zero because the DLQ consumer drains it.
- **Daily capacity:** `📊 Daily capacity reached` means the account guard refused work (the quotas are shared with
  the other Workers of the account); the user saw a "try again tomorrow" notice.
- **Requests in flight:** `GET /admin/requests` gives the counts by state.

## 7. Logging

- Levels: `LOG_LEVEL` = `DEBUG`, `INFO`, `WARNING` (`WARN`), `ERROR` (`CRITICAL`/`FATAL` count as ERROR). An unknown
  value falls back to INFO with `⚠️ Invalid LOG_LEVEL '{value}'; using INFO`. Lines go to `console.debug/log/warn/
  error`, so Workers Logs and `wrangler tail` show the level.
- The Python bot's lines are kept wherever the event still exists: `🎯`, `📝`, `📚`, `🔁`, `🏷️`, `🚫`, `📤`, `⚠️`,
  `📌`, `⏳`, `🌐`, `📦`, `🖼️`, `↪️`, `✂️`, `🕸️`, `✅`, `🤖`, `📭`, `🔗`. Gone with their events: `🚀 Logged in`,
  `🔁 Session resumed`, `🗂️ Caching…`, the health server and retry-store lines, the PORT warnings.
- New lines worth searching for:

  | Level | Line |
  |---|---|
  | INFO | `📥 Queued {n} source(s) for interaction {id}` (the sources started at once, at most `SOURCE_LANES`; the others start as these end) |
  | ERROR | `🚫 Could not release the admission of interaction {id}: {e}`: the user saw "The request could not be started" (a failed send, a lost Store answer, or the 2.3 s deadline) and five attempts in about 7.5 s could not undo the admission; it holds the user's rate slot and shows in `/admin/requests` until the 48 h GC |
  | WARNING | `⚠️ Interaction {id} started dispatching before it could be undone; it runs to its summary` (an admission is undone while it is collecting or ready, when nothing was dispatched: its queued finalize and timers then find no request and do nothing) |
  | WARNING | `⏳ Retrying {url} in {s}s (attempt {n}/3): {type}` |
  | WARNING | `⏰ Stopped waiting for {url}: request {id} passed its deadline` |
  | WARNING | `⏰ Request {id} still collecting at 13 min: {k}/{n} source(s) done` |
  | WARNING | `⏰ Request {id}: {k} source(s) did not finish by the {stage} deadline` |
  | INFO | `🧾 Summary for interaction {id} not delivered: posted={n} issues={m}` |
  | INFO | `🗄️ History import: {received} line(s), {upserted} upserted` |
  | WARNING | `✂️ Stopped parsing {url} after {n} tags at byte {b} of {len}`, `✂️ Kept {max} of {n} jobs from {url}`, `🔗 Kept {n} links from {url}` |
  | WARNING | `📊 Daily capacity reached ({meter})` |
  | WARNING | `⚠️ Transient error in {what} for request {rid}: {e}; retrying in 15s` |
  | WARNING | `⚠️ Cannot process message {id} on {queue} while the configuration is invalid; retrying in {s}s` |
  | DEBUG | `⏳ Request {id} is being finalized elsewhere; checking again in {s}s` (a second finalize waits in a new message, so it never uses up its retries) |
  | DEBUG | `📨 Re-sending {n} claimed source(s) and the finalize of request {id}` (a redelivery after a failed hand-off) |
  | ERROR | `🔌 Discord refused the bot ({status}); no more calls in this dispatch` |
  | ERROR | `🧨 Skipped job {seq} of request {id} after 2 crashed deliveries` |
  | ERROR | `🪦 Dead-lettered {t} for request {id} after {n} deliveries` (once per delivery of the dead letter), `🪦 Gave up on request {id}` (never while another finalize holds a live lease, and only at the second dead finalize counted with no job recorded since the first). A dead letter delivered again (a lost Store answer or a failed send) gets the same answer from the Store: its retry is not counted a second time, and a give-up is answered and logged again |
  | ERROR | `🛑 Invalid configuration: {error}`, `🛑 panic: {info}`, `🛑 Unreadable message on {queue}: {e}` |
  | ERROR | `🛑 Store transaction failed on {route}: {e}` (the Store could not open or commit a route's transaction; the caller gets a 500 and retries) |
  | WARNING | `⚠️ Ignoring {name} outside DEV_MODE`, `⚠️ Store schema v{n} is newer than this code (v{m})` |
  | DEBUG | `🔐 Rejected interaction: {reason}` (a bad or missing signature, or `created {s} s ago` for a body older than 15 minutes), `🗃️ DO {route}: rows_written={n}` (`… (rolled back)` when the route failed part-way: each Store route is one transaction, so it keeps all of its writes or none), `🧪 Dry run: {method} {route} {payload}` |

- Never logged: tokens, keys, interaction tokens (redacted as `[redacted]` in dry-run paths) and full references (only
  the first line, at most 200 characters).

## 8. Routine operations

- **Deploy a change:** `npm run deploy` (local; there is no deploy workflow, so no account-wide token sits in CI).
  Queue messages and DO data survive deploys; the Store schema only ever grows (additive changes). A deploy that
  changes the Store (its schema, routes or answers: anything under `core/src/store.rs` or `core/src/store_api.rs`,
  such as the step from `8815634` to schema v2) goes ahead only while no request is in flight: see "Requests in flight
  across Store versions" (section 9), which also covers rollbacks and roll-forwards.
- **Live logs:** `npm run tail`.
- **Allow a re-post of one job** (the old "remove a line from posted_jobs.log"):
  `curl -X DELETE -A "la-commu-ops/2.0" -H "Authorization: Bearer $ADMIN_TOKEN" "$LACOMMU_URL/admin/history?key=<url-encoded key>"`.
  The keys are what `node scripts/export-history.mjs` prints.
- **History size:** `GET /admin/history/count` → `{"posted": n, "reserved": m}`.
- **Tune CPU caps or job caps:** edit the vars in `wrangler.jsonc`, then `npm run deploy`.
- **Admin routes** answer 404 to anything without the right bearer (also for unknown paths), so a typo in the token
  looks like a missing route.

## 9. Rollback

**Back to the VPS** (minutes):

1. `node scripts/set-interactions-endpoint.mjs --unset`. If Discord refuses an empty value, clear the field in the
   Developer Portal.
2. Wait until `GET /admin/requests` shows no `collecting`, `ready` or `dispatching` request.
3. `node scripts/export-history.mjs worker-history.log`, then append it to the VPS `data/posted_jobs.log` (set
   semantics; duplicates are harmless).
4. `sudo systemctl enable --now la-commu-discord-bot`. Its start re-registers the commands with `tree.sync()`.

**Worker code:** `npx wrangler rollback <version-id> --message "…"`. It is allowed because the DO class lifecycle
never changes after the first deploy; DO data is unaffected and the additive-schema rule keeps old code working (a
newer stored schema only logs `⚠️ Store schema v{n} is newer than this code`). A roll-forward (back to the newer
version after a rollback) is `npx wrangler rollback <newer version-id>`, or `npm run deploy` from its commit.

**Requests in flight across Store versions.** A deploy, a rollback or a roll-forward between versions whose Store
differs (`8815634` and schema v2, for instance) goes ahead only while `GET /admin/requests` shows `collecting`,
`ready` and `dispatching` at 0 (`closed_24h` does not matter). The two Store versions do not record the same things
(a death past the plan cursor, for one: "Known residuals"), so a request carried across can be finished on facts the
other version never recorded.

1. `curl -A "la-commu-ops/2.0" -H "Authorization: Bearer $ADMIN_TOKEN" "$LACOMMU_URL/admin/requests"`.
2. A request collecting or ready moves on by itself (its sources end, at the latest at its 2-hour hard stop, then it
   dispatches): wait and check again.
3. A request that stays dispatching is either still working or has lost its last message. Search Workers Logs (or
   `npm run tail`) for its interaction id (`🎯 jobbot post by … (interaction {id})` gives it). A dispatch that
   posts (`📤`), waits out a rate limit (`⏳ … is being finalized elsewhere`, or a continuation that comes back after
   Discord's `retry_after`) or retries a dead letter (`🪦 Dead-lettered`) ends with its summary (`📚`) or
   `🪦 Gave up`; under persistent 429s it gives up after 5 rate-limited continuations at one job, about 5 times
   Discord's `retry_after`. Wait for it.
4. A dispatching request whose last line in the logs is more than 30 minutes old lost its message (a dead letter
   dropped by Queues, "Known residuals"): nothing runs it again before the 48 h GC, except its 2-hour hard stop when
   its collection outlasted 13 minutes. Go ahead once it is 2 hours old.

Schema v2 adds six columns to `requests`: `lease_prev`, `dlq_last`, `died_cursor`, then `stalls` and `stall_cursor`
(the rate-limited handovers of a dispatch, counted at the cursor for every finalize of the request: the handover
step of a chunk that posted nothing says `stall: true`, and `/v1/plan` answers the count as `stalls`; a Worker of
`8815634` sends no such step, so its stalls stay in its messages) and `admitted_ms` (when the admission charged the
daily budget, so that an undone admission gives it back to that day). The first start of the Store after the deploy adds any that are missing with `ALTER TABLE … ADD COLUMN`
(checked on every start, so a half-done upgrade completes and nothing is added twice, also on a database that an
earlier build of schema v2 made); no row is rewritten, and the history is untouched. Code of schema v1 (`01b8dfe`,
and `8815634`, which runs now) names its columns and ignores the new ones: after a rollback to it, each start of the
Store logs `⚠️ Store schema v2 is newer than this code (v1)` and everything else works as before. Requests it
admits leave `admitted_ms` empty (an undo then falls back to the rate stamp's time), and its commits move the cursor
past any stall count this version kept, which then reads 0.

**Queued messages** keep their format (`v: 1`) across versions. A `finalize` may carry a lease minted by the Store
(`cont-{n}` for a continuation, `copy-{n}` for a busy finalize's copy, `retry-{n}` for a dead letter's retry); the
first deployed version reads any of them as it reads a continuation's. Its `stalls` is the stall count of a
continuation when the Store does not count the stalls: this version's continuations carry 0 when it does
(`/v1/plan` answers `stalls`), and a dispatch gives up at the larger of the message's count and the Store's, so a
continuation sent by `8815634` keeps its count at its own delivery (the next continuation goes on from the Store's
count). After a rollback, `8815634` counts in its messages again, from 0 for a continuation this version sent.

## 10. Local development

See the README ("Local development"). In short: `cp .dev.vars.example .dev.vars`, put the key printed by
`node scripts/dev-interaction.mjs keygen` in `DISCORD_PUBLIC_KEY`, run `node scripts/openai-stub.mjs` and
`npm run dev`, then `node scripts/dev-interaction.mjs send …`. With `DEV_MODE=1` and `DISCORD_DRY_RUN=1` no call
reaches Discord: every call is logged as `🧪 Dry run: …` and answered like Discord would. In that mode the configured
team channels are reported in the guild of `JOBBOT_GUILD_IDS` (its smallest id), or in `100000000000000001`, the
default guild of `dev-interaction.mjs`, when it is unset.

Wrangler lets the process environment override `.dev.vars`: start `npm run dev` from a shell without real
`OPENAI_API_KEY`, `DISCORD_BOT_TOKEN` or Cloudflare variables (for example
`env -u OPENAI_API_KEY -u CLOUDFLARE_API_TOKEN npm run dev`).
