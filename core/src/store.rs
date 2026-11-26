//! The Store Durable Object's logic (design 2) over the synchronous `Sql` port: the schema,
//! admission with the daily budget and the rate limit, source lanes and claims, the request
//! state machine with its leases and timers, dedupe reservations, garbage collection, history
//! import/export and the channel cache. Every route is one synchronous block of SQL, which the DO
//! glue runs inside one transaction (rolled back when [`StoreReply::rollback`] is set); the glue
//! only turns `Request` into [`StoreHttpRequest`] and calls [`Store::handle`].

use std::cell::Cell;

use serde::Serialize;
use serde_json::value::RawValue;

use crate::discord_http::{ATTEMPT_TIMEOUT_MS, MAX_SLEEP_MS};
use crate::flow::finalize_post::MAX_BUSY_RETRY_S;
use crate::flow::timers::INTERIM_BUDGET;
use crate::io::{HttpMethod, Sql, SqlError, SqlValue, StoreHttpRequest};
use crate::queue_msg::{SourceKind, TimerStage};
use crate::store_api::*;
use crate::{budget, history, limits, messages, snowflake};

/// The schema version this code writes. Version 2 added the first six `requests` columns of
/// [`ADDED_REQUEST_COLUMNS`], version 3 the others.
pub const SCHEMA_VERSION: i64 = 3;
/// Lease length taken by `/plan` and renewed by `/step`.
pub const LEASE_MS: i64 = 180_000;
/// Lease taken by the interim timer. Design F9 serializes the interim and final PATCHes with
/// the lease so that the interim can never overwrite a summary, so it outlasts the slowest
/// interim delivery: each of its `INTERIM_BUDGET` attempts can wait for its rate-limit bucket,
/// time out, then sleep before the next one (design 4.2). A margin covers the Store calls.
pub const INTERIM_LEASE_MS: i64 = INTERIM_DELIVERY_MAX_MS + 30_000;
/// The longest the interim delivery (PATCH, then the STR-03 fallback) can take.
pub const INTERIM_DELIVERY_MAX_MS: i64 =
    INTERIM_BUDGET as i64 * (ATTEMPT_TIMEOUT_MS as i64 + 2 * MAX_SLEEP_MS as i64);
/// A foreign reservation younger than this blocks a job.
pub const RESERVATION_FRESH_MS: i64 = 15 * 60_000;
/// Requests older than this are garbage-collected.
pub const REQUEST_TTL_MS: i64 = 48 * 3_600_000;
/// Rate stamps older than this are garbage-collected.
pub const STAMP_TTL_MS: i64 = 24 * 3_600_000;
/// Crashed reservations older than this are removed by the daily sweep.
pub const RESERVATION_TTL_MS: i64 = 24 * 3_600_000;
/// Budget rows are kept this many days.
pub const BUDGET_KEEP_DAYS: i64 = 7;
/// History import lines per call (m7).
pub const MAX_IMPORT_LINES: usize = 200;
/// Rows per multi-row history upsert (2 bound parameters each, 100 per statement).
const IMPORT_BATCH: usize = 50;
/// Sources per multi-row insert (5 bound parameters each).
const SOURCE_BATCH: usize = 20;
/// Jobs a preview plan returns.
pub const PREVIEW_JOBS: u32 = 100;
/// Prefix of the lease ids minted for continuations (`/step {handover}`). The other leases are
/// minted for busy copies and dead-letter retries (below), or are a Queues message id (a
/// finalize sent without a lease) or `timer:{id}` (the interim message).
pub const LEASE_PREFIX: &str = "cont-";
/// Prefix of the lease ids minted for the copy a busy finalize sends of itself (`/plan`
/// answers `busy`).
pub const COPY_LEASE_PREFIX: &str = "copy-";
/// Prefix of the lease ids minted for the retry of a dead finalize (`/dlq` answers
/// `finalize`).
pub const RETRY_LEASE_PREFIX: &str = "retry-";
/// How late the waiting copy of a request (`copy_lease`) may come back before another busy
/// finalize replaces it: four retries of its delivery (15 s each).
pub const COPY_GRACE_MS: i64 = 60_000;
/// Uncounted answers to dead letters (`spared`, `released`) that `dlq_last` keeps (the latest
/// ones); the counted answers are all kept.
pub const DLQ_LETTERS_KEPT: usize = 8;

/// The posted outcomes of a request: the `"p":1` lines of `outcomes` (an outcome line is a JSON
/// object without spaces, and a string value cannot hold an unescaped `"`). Every version since
/// the first writes the lines this way, so a post by any of them changes the count.
const POSTED_SQL: &str = "(LENGTH(outcomes) - LENGTH(REPLACE(outcomes, '\"p\":1', ''))) / 5";

/// A lease the Store minted for one message, which the message carries (a continuation's, a
/// busy copy's or a dead letter's retry): its dead letter names it, whatever message id Queues
/// gives the letter. A finalize sent without one dispatches under its message id.
fn minted_lease(lease: &str) -> bool {
    lease.starts_with(LEASE_PREFIX)
        || lease.starts_with(COPY_LEASE_PREFIX)
        || lease.starts_with(RETRY_LEASE_PREFIX)
}

/// A lease that is a finalize's own message id: the finalize was sent without a lease (when its
/// request became ready, by a timer, by a dead timer's DLQ consumer, or by an older version),
/// and its dead letter names the lease only if Queues kept the id. The other leases are minted,
/// or the interim message's `timer:{id}`.
fn message_id_lease(lease: &str) -> bool {
    !minted_lease(lease) && !lease.starts_with("timer:")
}

/// The answers recorded per dead letter in `dlq_last`, one line `{answer} {message id}` each.
const LETTER_RETRY: &str = "retry";
const LETTER_GAVE_UP: &str = "gave_up";
const LETTER_SPARED: &str = "spared";
const LETTER_RELEASED: &str = "released";

/// The answer `dlq_last` recorded for the dead letter `own` (the latest line naming it).
fn recorded_letter<'a>(last: Option<&'a str>, own: &str) -> Option<&'a str> {
    last?
        .lines()
        .rev()
        .filter_map(|line| line.split_once(' '))
        .find(|(_, id)| *id == own)
        .map(|(answer, _)| answer)
}

/// A counted answer (the request's retry, its give-up): its letter must get it again for as
/// long as it can come back, or a lost answer would turn the promised retry into a give-up.
fn counted_letter(line: &str) -> bool {
    line.split_once(' ')
        .is_some_and(|(answer, _)| answer == LETTER_RETRY || answer == LETTER_GAVE_UP)
}

/// `dlq_last` with the answer to the dead letter `own` added. Every counted answer (the
/// request's retries, its give-up) is kept: its letter can come back (its answer lost, its
/// retry's send failed, a late DLQ delivery), and judged again it could be counted again and
/// close a request that has progressed since. They stay few: a request gets one counted retry
/// per cursor position its dispatch reached, one more, and one give-up (at most
/// `MAX_JOBS_PER_REQUEST` + 2 lines). Of the uncounted answers (`spared`, `released`), the
/// latest [`DLQ_LETTERS_KEPT`] are kept: a letter whose uncounted answer was dropped (8 newer
/// ones came first, which takes a flood of dead letters within the DLQ's retries of it) is
/// judged again if it comes back.
fn record_letter(last: Option<&str>, answer: &str, own: &str) -> String {
    let mut lines: Vec<String> = last
        .unwrap_or("")
        .lines()
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();
    lines.push(format!("{answer} {own}"));
    let uncounted = lines.iter().filter(|line| !counted_letter(line)).count();
    let mut excess = uncounted.saturating_sub(DLQ_LETTERS_KEPT);
    lines.retain(|line| {
        if excess > 0 && !counted_letter(line) {
            excess -= 1;
            false
        } else {
            true
        }
    });
    lines.join("\n")
}

const SCHEMA: [&str; 10] = [
    "CREATE TABLE IF NOT EXISTS meta (k TEXT PRIMARY KEY, v TEXT NOT NULL) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS history (key TEXT PRIMARY KEY, state INTEGER NOT NULL, owner TEXT, created_ms INTEGER NOT NULL) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS rate_stamps (id INTEGER PRIMARY KEY, user_id TEXT NOT NULL, stamp_ms INTEGER NOT NULL)",
    "CREATE INDEX IF NOT EXISTS rate_stamps_user ON rate_stamps(user_id, stamp_ms)",
    "CREATE TABLE IF NOT EXISTS requests (id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK (kind IN ('post','preview','probe')), guild_id TEXT NOT NULL, user_id TEXT NOT NULL, app_id TEXT NOT NULL, token TEXT NOT NULL, created_ms INTEGER NOT NULL, stamp_id INTEGER, pre_issues TEXT NOT NULL, sources_total INTEGER NOT NULL, sources_ended INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL, jobs_found INTEGER NOT NULL DEFAULT 0, jobs_total INTEGER NOT NULL DEFAULT 0, cursor INTEGER NOT NULL DEFAULT 0, outcomes TEXT NOT NULL DEFAULT '', lease_id TEXT, lease_until INTEGER NOT NULL DEFAULT 0, plan_open INTEGER NOT NULL DEFAULT 0, plan_cursor INTEGER NOT NULL DEFAULT -1, cursor_crashes INTEGER NOT NULL DEFAULT 0, interim_sent INTEGER NOT NULL DEFAULT 0, dlq_finalizes INTEGER NOT NULL DEFAULT 0, closed_ms INTEGER, lease_prev TEXT, dlq_last TEXT, died_cursor INTEGER NOT NULL DEFAULT -1, stalls INTEGER NOT NULL DEFAULT 0, stall_cursor INTEGER NOT NULL DEFAULT -1, admitted_ms INTEGER, req_stalls INTEGER NOT NULL DEFAULT 0, stall_posts INTEGER NOT NULL DEFAULT -1, stall_until INTEGER NOT NULL DEFAULT 0, copy_lease TEXT, copy_prev TEXT, copy_due INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID",
    "CREATE INDEX IF NOT EXISTS requests_created ON requests(created_ms)",
    "CREATE TABLE IF NOT EXISTS sources (request_id TEXT NOT NULL, idx INTEGER NOT NULL, url TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('page','image')), host_key TEXT NOT NULL, status TEXT NOT NULL, claimed_by INTEGER, fetch_starts INTEGER NOT NULL DEFAULT 0, parse_starts INTEGER NOT NULL DEFAULT 0, issues TEXT NOT NULL DEFAULT '[]', retryable INTEGER NOT NULL DEFAULT 0, job_count INTEGER NOT NULL DEFAULT 0, jobs TEXT, PRIMARY KEY (request_id, idx)) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS pages (request_id TEXT NOT NULL, idx INTEGER NOT NULL, body BLOB NOT NULL, PRIMARY KEY (request_id, idx)) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS channels (guild_id TEXT NOT NULL, team TEXT NOT NULL, channel_id TEXT NOT NULL, name TEXT NOT NULL, verified_ms INTEGER NOT NULL, PRIMARY KEY (guild_id, team)) WITHOUT ROWID",
    "CREATE TABLE IF NOT EXISTS budget (day TEXT PRIMARY KEY, sources INTEGER NOT NULL DEFAULT 0, rows_est INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID",
];

/// The `requests` columns added after version 1 (they end the `CREATE TABLE` above). A database
/// created by an older version gets each missing one with `ALTER TABLE … ADD COLUMN`, so the
/// upgrade is additive and idempotent: no row is rewritten, and older code, which names its
/// columns, ignores them (design 2.1, a rollback keeps working).
///
/// - `lease_prev`: the holder that handed the request over to the current (minted) lease; it may
///   take the lease back while that continuation has not started.
/// - `dlq_last`: the answers to the latest dead finalize letters, one line `{answer} {id}` each
///   (`retry`, `gave_up`, `spared`, `released`), repeated when the same dead letter comes again.
/// - `died_cursor`: the cursor at which the last delivery that died with its chunk open stood
///   (-1: none), whatever cursor it planned at: that delivery may have posted the job there
///   before its commit. The cursor only moves forward, so a value left at an earlier position
///   (or by code that does not know the column) never matches the cursor again.
/// - `stalls`, `stall_cursor`: the rate-limited handovers of the dispatch (F6 step 4, STR-N13)
///   while the cursor stood at `stall_cursor`, shared by every finalize of the request (its
///   continuations, busy copies, dead-letter retries and timers' finalizes). A count kept with
///   another cursor reads 0: a commit that moved the cursor ended the stall, whichever code made
///   it, and nothing has to reset the count. Version 2 gives up on this count; this version
///   keeps it for a rollback to it, and gives up on `req_stalls`.
/// - `admitted_ms`: when `/admit` charged the daily budget (NULL for a request admitted by code
///   that does not know the column); an undone admission gives the budget back to that day.
///
/// Version 3:
///
/// - `req_stalls`, `stall_posts`: the rate-limited handovers of the dispatch since the request's
///   last post (STR-N13: 5 continuations without a post), shared by every finalize of the
///   request like `stalls`, kept with the number of posted outcomes at the time. A job that
///   moves the cursor without a post (a poison skip, a duplicate, a missing channel) does not
///   end the stall; a post by any code changes the number, and a count kept with another number
///   reads 0.
/// - `stall_until`: the end of the rate-limit window of the last stall counted (its handover
///   time plus the wait of its continuation, Discord's `retry_after`). A stall inside it is the
///   same 429 met again (by the sender's redelivery after a lost step answer or a failed send,
///   which takes the lease back at once, or by another finalize that took over) and is not
///   counted again, so STR-N13 counts rate-limit windows, not attempts.
/// - `copy_lease`, `copy_prev`, `copy_due`: the request's waiting copy (F6 step 1): the lease
///   minted for the last copy a busy finalize was told to send of itself, the finalize that
///   sent it, and when it is due back. While it is due, another busy finalize that carries a
///   lease the Store minted (a busy copy, a continuation whose handover was taken back or taken
///   over, a dead letter's retry) ends without sending one (`covered`), and a dead letter
///   spared under a live lease gets no retry, so one chain of copies looks at a busy request
///   again however often its finalizes are delivered again (lost acks, sends that reported an
///   error after they went out, kills after the send, dead letters delivered again, each of
///   which got a retry): they used to multiply while the request stayed open. The waiting copy
///   and its sender (delivered again, its send may have failed) keep the chain; a copy late by
///   more than [`COPY_GRACE_MS`] is replaced. The copy or its sender planning (the sender took
///   the request over, maybe without ever having sent the copy), or a dead letter of either,
///   gives the record up: the next busy finalize sends a copy again. A retry is covered (and a
///   spared letter gets none) only when the sender carried a minted lease: that sender's own
///   dead letter names it whatever message id Queues gives the letter, and gives the record
///   up, so a waiting copy that was never sent is not waited for. A sender without a lease (a
///   timer's or a duplicate finalize, or one of an older version) is not recognised by a dead
///   letter with a new id: then the retries are not covered, and the first one sends the next
///   waiting copy. A busy finalize without a lease always sends one: those come from events
///   that do not multiply. A dead letter without a lease while such a finalize holds the
///   request (under its message id) may be that holder's own under a new id, and its death
///   would leave the request to that letter alone if the sender's dead letter was dropped: at
///   its first delivery it gives the record up too, and keeps its retry.
pub const ADDED_REQUEST_COLUMNS: [(&str, &str); 12] = [
    ("lease_prev", "TEXT"),
    ("dlq_last", "TEXT"),
    ("died_cursor", "INTEGER NOT NULL DEFAULT -1"),
    ("stalls", "INTEGER NOT NULL DEFAULT 0"),
    ("stall_cursor", "INTEGER NOT NULL DEFAULT -1"),
    ("admitted_ms", "INTEGER"),
    ("req_stalls", "INTEGER NOT NULL DEFAULT 0"),
    ("stall_posts", "INTEGER NOT NULL DEFAULT -1"),
    ("stall_until", "INTEGER NOT NULL DEFAULT 0"),
    ("copy_lease", "TEXT"),
    ("copy_prev", "TEXT"),
    ("copy_due", "INTEGER NOT NULL DEFAULT 0"),
];

/// The DO's answer to one route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreReply {
    pub status: u16,
    pub content_type: &'static str,
    pub body: Vec<u8>,
    /// Rows written by the route (logged at DEBUG as `🗃️ DO {route}: rows_written={n}`).
    pub rows_written: u64,
    /// The route failed part-way (an SQL error, a refused request): none of its writes may
    /// stay. The DO runs every route inside one transaction (`transactionSync`) and rolls it
    /// back when this is set; the native test harness does the same with SQLite's own
    /// `BEGIN`/`ROLLBACK`.
    pub rollback: bool,
}

impl StoreReply {
    fn json<T: Serialize>(value: &T) -> StoreReply {
        match serde_json::to_vec(value) {
            Ok(body) => StoreReply {
                status: 200,
                content_type: "application/json",
                body,
                rows_written: 0,
                rollback: false,
            },
            Err(e) => StoreReply::error(500, &e.to_string()),
        }
    }

    fn error(status: u16, message: &str) -> StoreReply {
        StoreReply {
            status,
            content_type: "application/json",
            body: serde_json::to_vec(&serde_json::json!({ "error": message })).unwrap_or_default(),
            rows_written: 0,
            rollback: false,
        }
    }

    fn raw(content_type: &'static str, body: Vec<u8>) -> StoreReply {
        StoreReply {
            status: 200,
            content_type,
            body,
            rows_written: 0,
            rollback: false,
        }
    }
}

/// A route failure: an HTTP status and a message.
#[derive(Debug)]
enum Fail {
    Bad(String),
    Conflict(String),
    Sql(SqlError),
}

impl From<SqlError> for Fail {
    fn from(e: SqlError) -> Self {
        Fail::Sql(e)
    }
}

type R<T> = Result<T, Fail>;

fn int(v: Option<&SqlValue>) -> i64 {
    v.and_then(SqlValue::as_i64).unwrap_or(0)
}

fn text(v: Option<&SqlValue>) -> String {
    v.and_then(SqlValue::as_str).unwrap_or("").to_string()
}

fn opt_text(v: Option<&SqlValue>) -> Option<String> {
    v.and_then(SqlValue::as_str).map(str::to_string)
}

fn raw_json(text: &str, fallback: &str) -> Box<RawValue> {
    RawValue::from_string(text.to_string())
        .or_else(|_| RawValue::from_string(fallback.to_string()))
        .unwrap_or_else(|_| empty_array())
}

fn empty_array() -> Box<RawValue> {
    // "[]" is valid JSON, so this cannot fail; the `null` fallback keeps the function total.
    RawValue::from_string("[]".to_string()).unwrap_or_default()
}

fn kind_of(s: &str) -> RequestKind {
    RequestKind::parse(s).unwrap_or(RequestKind::Post)
}

fn source_kind(s: &str) -> SourceKind {
    SourceKind::parse(s).unwrap_or(SourceKind::Page)
}

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(",")
}

/// The light columns of a request row.
#[derive(Debug, Clone)]
struct RequestRow {
    kind: RequestKind,
    guild_id: String,
    app_id: String,
    token: String,
    created_ms: i64,
    sources_total: i64,
    sources_ended: i64,
    state: String,
    jobs_found: i64,
    jobs_total: i64,
    cursor: i64,
    lease_id: Option<String>,
    lease_until: i64,
    /// The holder that handed the request over to the current lease (`/step {handover}`).
    lease_prev: Option<String>,
    plan_open: bool,
    plan_cursor: i64,
    cursor_crashes: i64,
    interim_sent: bool,
    dlq_finalizes: i64,
    /// The answers to the latest dead letters (see [`record_letter`]).
    dlq_last: Option<String>,
    /// The cursor at which the last delivery that died with its chunk open stood (-1: none).
    died_cursor: i64,
    /// The rate-limited handovers counted while the cursor stood at `stall_cursor`.
    stalls: i64,
    stall_cursor: i64,
    /// When the admission charged the daily budget (`None`: admitted by older code).
    admitted_ms: Option<i64>,
    /// The rate-limited handovers counted since the request's last post, while it had
    /// `stall_posts` posted outcomes, and the end of the last one's rate-limit window.
    req_stalls: i64,
    stall_posts: i64,
    stall_until: i64,
    /// The waiting copy of a busy request: its lease, the finalize that sent it, when it is
    /// due back.
    copy_lease: Option<String>,
    copy_prev: Option<String>,
    copy_due: i64,
}

impl RequestRow {
    fn hard_at(&self) -> i64 {
        self.created_ms + i64::try_from(snowflake::HARD_AFTER_MS).unwrap_or(0)
    }

    fn closed(&self) -> bool {
        self.state == "closed"
    }

    /// A lease held by someone other than `holder` and not expired.
    fn live_lease_by_other(&self, holder: &str, now: i64) -> bool {
        match &self.lease_id {
            Some(id) => id != holder && self.lease_until > now,
            None => false,
        }
    }

    fn live_lease(&self, now: i64) -> bool {
        self.lease_id.is_some() && self.lease_until > now
    }

    /// The last chunk ended with a handover (`/step {handover}`) and no continuation has
    /// planned since: nobody dispatches. A continuation's `/plan` opens a chunk again, and the
    /// final flush, after which the summary is still being sent, leaves the cursor at
    /// `jobs_total`.
    fn between_chunks(&self) -> bool {
        !self.plan_open && self.cursor < self.jobs_total
    }

    /// `holder` handed the request over to the current lease, and that continuation has not
    /// started: `holder` may take the lease back (its continuation may never have been sent),
    /// since nobody else dispatches. A redelivered sender carries the same lease id, so it
    /// resumes at once instead of waiting for the minted lease to expire.
    fn may_take_back(&self, holder: &str) -> bool {
        self.lease_prev.as_deref() == Some(holder) && self.between_chunks()
    }

    /// A delivery died while the cursor was at its job, whether it planned there or moved the
    /// cursor there first: it may have posted that job before its commit. `cursor_crashes` also
    /// counts the deaths that the first deployed version recorded.
    fn died_at_cursor(&self) -> bool {
        self.cursor_crashes > 0 || self.died_cursor == self.cursor
    }

    /// `planner` is a busy copy, a continuation (which finds the request busy only once its
    /// handover was taken back or taken over), or a dead letter's retry while the waiting copy's
    /// sender carried a minted lease; the request's waiting copy is due back soon (late by
    /// [`COPY_GRACE_MS`] at most), and `planner` is neither that copy nor the finalize that sent
    /// it (whose send may have failed): `planner` can end without a copy of its own.
    ///
    /// A retry waits for the copy only when the sender's dead letter would be recognised: one
    /// that carried a minted lease names it, whatever message id Queues gives the letter, and
    /// gives the record up (`/v1/dlq`), so a copy that was never sent (its sender died between
    /// its `/plan` and the send) is not waited for. A sender without a lease dispatched under its
    /// message id, which its letter may not keep: the first retry then sends a copy, which
    /// becomes the waiting one, and the next retries wait for it (its sender, a retry, carried a
    /// minted lease).
    fn copy_covers(&self, planner: &str, now: i64) -> bool {
        let Some(copy) = self.copy_lease.as_deref() else {
            return false;
        };
        let sender = self.copy_prev.as_deref();
        let waits = planner.starts_with(COPY_LEASE_PREFIX)
            || planner.starts_with(LEASE_PREFIX)
            || (planner.starts_with(RETRY_LEASE_PREFIX) && sender.is_some_and(minted_lease));
        waits
            && copy != planner
            && sender != Some(planner)
            && now <= self.copy_due.saturating_add(COPY_GRACE_MS)
    }

    /// A retry of a dead letter sent now would find the request busy and end without a copy
    /// (`copy_covers`): the waiting copy is due back soon, and its sender carried a minted
    /// lease (a retry is neither that copy nor its sender, since its lease is minted anew).
    fn copy_covers_a_retry(&self, now: i64) -> bool {
        self.copy_lease.is_some()
            && self.copy_prev.as_deref().is_some_and(minted_lease)
            && now <= self.copy_due.saturating_add(COPY_GRACE_MS)
    }

    /// The rate-limited handovers since the cursor last moved (version 2's count).
    fn stalls_at_cursor(&self) -> i64 {
        if self.stall_cursor == self.cursor {
            self.stalls.max(0)
        } else {
            0
        }
    }

    /// The rate-limited handovers since the request's last post, `posted` being its posted
    /// outcomes now (STR-N13 after 5). A dispatch that a version-2 Worker or Store counted
    /// alone (a rollback, then a roll-forward) keeps that count too.
    fn stalls_since_post(&self, posted: i64) -> i64 {
        let since = if self.stall_posts == posted {
            self.req_stalls.max(0)
        } else {
            0
        };
        since.max(self.stalls_at_cursor())
    }
}

/// The light columns of a source row.
#[derive(Debug, Clone)]
struct SourceRow {
    idx: i64,
    url: String,
    kind: SourceKind,
    host_key: String,
    status: String,
    fetch_starts: i64,
}

impl SourceRow {
    fn ended(&self) -> bool {
        self.status == "done" || self.status == "abandoned"
    }
}

/// The Store over an `Sql` implementation.
pub struct Store<S: Sql> {
    sql: S,
    written: Cell<u64>,
}

impl<S: Sql> Store<S> {
    /// Creates or migrates the schema (additive only). Returns the WARNING lines (a newer stored
    /// schema version, m16).
    ///
    /// The added columns are looked up on every start rather than trusted to the stored
    /// version, so an upgrade that stopped half-way resumes, and a database that a newer version
    /// already upgraded is left alone.
    pub fn open(sql: S) -> Result<(Store<S>, Vec<String>), SqlError> {
        let store = Store {
            sql,
            written: Cell::new(0),
        };
        let mut warnings = Vec::new();
        for statement in SCHEMA {
            store.sql.exec(statement, &[])?;
        }
        let present: Vec<String> = store
            .sql
            .exec("PRAGMA table_info(requests)", &[])?
            .rows
            .iter()
            .filter_map(|r| r.get(1).and_then(SqlValue::as_str).map(str::to_string))
            .collect();
        for (name, declaration) in ADDED_REQUEST_COLUMNS {
            if !present.iter().any(|c| c == name) {
                store.sql.exec(
                    &format!("ALTER TABLE requests ADD COLUMN {name} {declaration}"),
                    &[],
                )?;
            }
        }
        let rows = store
            .sql
            .exec("SELECT v FROM meta WHERE k = 'schema_version'", &[])?
            .rows;
        let stored = rows
            .first()
            .and_then(|r| r.first())
            .and_then(SqlValue::as_str)
            .and_then(|v| v.parse::<i64>().ok());
        match stored {
            None => {
                store.sql.exec(
                    "INSERT OR REPLACE INTO meta(k, v) VALUES ('schema_version', ?)",
                    &[SCHEMA_VERSION.to_string().into()],
                )?;
            }
            Some(v) if v > SCHEMA_VERSION => warnings.push(format!(
                "⚠️ Store schema v{v} is newer than this code (v{SCHEMA_VERSION})"
            )),
            Some(v) if v < SCHEMA_VERSION => {
                store.sql.exec(
                    "UPDATE meta SET v = ? WHERE k = 'schema_version'",
                    &[SCHEMA_VERSION.to_string().into()],
                )?;
            }
            Some(_) => {}
        }
        Ok((store, warnings))
    }

    /// The SQL handle (tests inspect tables through it).
    pub fn sql(&self) -> &S {
        &self.sql
    }

    fn exec(&self, sql: &str, params: &[SqlValue]) -> Result<Vec<Vec<SqlValue>>, SqlError> {
        let out = self.sql.exec(sql, params)?;
        self.written.set(self.written.get() + out.rows_written);
        Ok(out.rows)
    }

    fn one(&self, sql: &str, params: &[SqlValue]) -> Result<Option<Vec<SqlValue>>, SqlError> {
        Ok(self.exec(sql, params)?.into_iter().next())
    }

    /// Runs one route at `now_ms` (the DO's `Date.now()`). The caller runs it inside one
    /// transaction and rolls it back when the reply says so (`StoreReply::rollback`): a route
    /// that fails part-way, for instance on an SQL error, keeps none of its writes.
    pub fn handle(&self, req: &StoreHttpRequest, now_ms: i64) -> StoreReply {
        self.written.set(0);
        let mut reply = match self.route(req, now_ms) {
            Ok(r) => r,
            Err(fail) => {
                let mut reply = match fail {
                    Fail::Bad(m) => StoreReply::error(400, &m),
                    Fail::Conflict(m) => StoreReply::error(409, &m),
                    Fail::Sql(e) => StoreReply::error(500, &e.0),
                };
                reply.rollback = true;
                reply
            }
        };
        reply.rows_written = self.written.get();
        reply
    }

    fn body<T: serde::de::DeserializeOwned>(req: &StoreHttpRequest) -> R<T> {
        serde_json::from_slice(&req.body).map_err(|e| Fail::Bad(format!("invalid body: {e}")))
    }

    fn query<'q>(req: &'q StoreHttpRequest, name: &str) -> Option<&'q str> {
        req.query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn route(&self, req: &StoreHttpRequest, now: i64) -> R<StoreReply> {
        use HttpMethod::*;
        match (req.method, req.route.as_str()) {
            (Post, "admit") => Ok(StoreReply::json(&self.admit(
                &Self::body(req)?,
                now,
                false,
            )?)),
            (Post, "probe_admit") => Ok(StoreReply::json(&self.admit(
                &Self::body(req)?,
                now,
                true,
            )?)),
            (Post, "abort_admission") => {
                Ok(StoreReply::json(&self.abort_admission(&Self::body(req)?)?))
            }
            (Post, "source_start") => Ok(StoreReply::json(
                &self.source_start(&Self::body(req)?, now)?,
            )),
            (Put, "page") => {
                let (rid, idx) = Self::page_key(req)?;
                Ok(StoreReply::json(&self.put_page(rid, idx, &req.body)?))
            }
            (Get, "page") => {
                let (rid, idx) = Self::page_key(req)?;
                Ok(match self.get_page(rid, idx)? {
                    Some(body) => StoreReply::raw("application/json", body),
                    None => StoreReply::error(404, "no page"),
                })
            }
            (Post, "source_done") => {
                Ok(StoreReply::json(&self.source_done(&Self::body(req)?, now)?))
            }
            (Post, "timer") => Ok(StoreReply::json(&self.timer(&Self::body(req)?, now)?)),
            (Post, "interim_done") => Ok(StoreReply::json(&self.interim_done(&Self::body(req)?)?)),
            (Post, "plan") => Ok(StoreReply::json(&self.plan(&Self::body(req)?, now)?)),
            (Post, "step") => Ok(StoreReply::json(&self.step(&Self::body(req)?, now)?)),
            (Post, "close") => Ok(StoreReply::json(&OkResponse {
                ok: self.close_as(&Self::body(req)?, now)?,
            })),
            (Post, "dlq") => Ok(StoreReply::json(&self.dlq(&Self::body(req)?, now)?)),
            (Post, "channel_put") => {
                self.channel_put(&Self::body(req)?, now)?;
                Ok(StoreReply::json(&OkResponse { ok: true }))
            }
            (Post, "channel_delete") => {
                let d: ChannelDelete = Self::body(req)?;
                self.exec(
                    "DELETE FROM channels WHERE guild_id = ? AND team = ?",
                    &[d.guild_id.into(), d.team.into()],
                )?;
                Ok(StoreReply::json(&OkResponse { ok: true }))
            }
            (Get, "channels") => {
                let guild = Self::query(req, "guild_id").unwrap_or("");
                Ok(StoreReply::json(&self.channels(guild)?))
            }
            (Post, "history_import") => {
                let text = String::from_utf8_lossy(&req.body).into_owned();
                Ok(StoreReply::json(&self.history_import(&text, now)?))
            }
            (Get, "history_export") => Ok(StoreReply::raw(
                "text/plain; charset=utf-8",
                self.history_export()?.into_bytes(),
            )),
            (Get, "history_count") => Ok(StoreReply::json(&self.history_count()?)),
            (Post, "history_delete") => {
                let d: HistoryDelete = Self::body(req)?;
                Ok(StoreReply::json(&self.history_delete(&d.key)?))
            }
            (Get, "requests") => Ok(StoreReply::json(&self.request_counts(now)?)),
            (Get, "probe") => {
                let rid = Self::query(req, "rid").unwrap_or("");
                Ok(match self.probe(rid)? {
                    Some(body) => StoreReply::raw("application/json", body.into_bytes()),
                    None => StoreReply::error(404, "no probe"),
                })
            }
            (Post, "cpu_probe") => {
                let p: CpuProbe = Self::body(req)?;
                crate::http::cpu_burn(p.iterations);
                Ok(StoreReply::json(&OkResponse { ok: true }))
            }
            _ => Ok(StoreReply::error(404, "unknown route")),
        }
    }

    fn page_key(req: &StoreHttpRequest) -> R<(&str, u32)> {
        let rid = Self::query(req, "rid").ok_or_else(|| Fail::Bad("missing rid".into()))?;
        let idx = Self::query(req, "idx")
            .and_then(|v| v.parse::<u32>().ok())
            .ok_or_else(|| Fail::Bad("missing idx".into()))?;
        Ok((rid, idx))
    }

    // -----------------------------------------------------------------------------------------
    // Rows
    // -----------------------------------------------------------------------------------------

    fn request(&self, rid: &str) -> R<Option<RequestRow>> {
        let row = self.one(
            "SELECT kind, guild_id, app_id, token, created_ms, sources_total, sources_ended, state, jobs_found, jobs_total, cursor, lease_id, lease_until, plan_open, plan_cursor, cursor_crashes, interim_sent, dlq_finalizes, lease_prev, dlq_last, died_cursor, stalls, stall_cursor, admitted_ms, req_stalls, stall_posts, stall_until, copy_lease, copy_prev, copy_due FROM requests WHERE id = ?",
            &[rid.into()],
        )?;
        Ok(row.map(|r| RequestRow {
            kind: kind_of(&text(r.first())),
            guild_id: text(r.get(1)),
            app_id: text(r.get(2)),
            token: text(r.get(3)),
            created_ms: int(r.get(4)),
            sources_total: int(r.get(5)),
            sources_ended: int(r.get(6)),
            state: text(r.get(7)),
            jobs_found: int(r.get(8)),
            jobs_total: int(r.get(9)),
            cursor: int(r.get(10)),
            lease_id: opt_text(r.get(11)),
            lease_until: int(r.get(12)),
            plan_open: int(r.get(13)) != 0,
            plan_cursor: int(r.get(14)),
            cursor_crashes: int(r.get(15)),
            interim_sent: int(r.get(16)) != 0,
            dlq_finalizes: int(r.get(17)),
            lease_prev: opt_text(r.get(18)),
            dlq_last: opt_text(r.get(19)),
            died_cursor: r.get(20).and_then(SqlValue::as_i64).unwrap_or(-1),
            stalls: int(r.get(21)),
            stall_cursor: r.get(22).and_then(SqlValue::as_i64).unwrap_or(-1),
            admitted_ms: r.get(23).and_then(SqlValue::as_i64),
            req_stalls: int(r.get(24)),
            stall_posts: r.get(25).and_then(SqlValue::as_i64).unwrap_or(-1),
            stall_until: int(r.get(26)),
            copy_lease: opt_text(r.get(27)),
            copy_prev: opt_text(r.get(28)),
            copy_due: int(r.get(29)),
        }))
    }

    /// The posted outcomes of a request so far.
    fn posted_count(&self, rid: &str) -> R<i64> {
        Ok(self
            .one(
                &format!("SELECT {POSTED_SQL} FROM requests WHERE id = ?"),
                &[rid.into()],
            )?
            .map(|r| int(r.first()))
            .unwrap_or(0))
    }

    fn sources(&self, rid: &str) -> R<Vec<SourceRow>> {
        let rows = self.exec(
            "SELECT idx, url, kind, host_key, status, fetch_starts FROM sources WHERE request_id = ? ORDER BY idx",
            &[rid.into()],
        )?;
        Ok(rows
            .into_iter()
            .map(|r| SourceRow {
                idx: int(r.first()),
                url: text(r.get(1)),
                kind: source_kind(&text(r.get(2))),
                host_key: text(r.get(3)),
                status: text(r.get(4)),
                fetch_starts: int(r.get(5)),
            })
            .collect())
    }

    fn source(&self, rid: &str, idx: u32) -> R<Option<SourceRow>> {
        let row = self.one(
            "SELECT idx, url, kind, host_key, status, fetch_starts FROM sources WHERE request_id = ? AND idx = ?",
            &[rid.into(), i64::from(idx).into()],
        )?;
        Ok(row.map(|r| SourceRow {
            idx: int(r.first()),
            url: text(r.get(1)),
            kind: source_kind(&text(r.get(2))),
            host_key: text(r.get(3)),
            status: text(r.get(4)),
            fetch_starts: int(r.get(5)),
        }))
    }

    /// Adds (or, negative, takes back) a share of the budget of the UTC day of `at`. Neither
    /// meter goes below 0, on a day that has a row or on one that gets its first row here.
    fn add_budget(&self, at: i64, sources: i64, rows: i64) -> R<()> {
        let day = budget::day_key(u64::try_from(at).unwrap_or(0));
        self.exec(
            "INSERT INTO budget(day, sources, rows_est) VALUES (?, MAX(0, ?), MAX(0, ?)) ON CONFLICT(day) DO UPDATE SET sources = MAX(0, sources + ?), rows_est = MAX(0, rows_est + ?)",
            &[
                day.into(),
                sources.into(),
                rows.into(),
                sources.into(),
                rows.into(),
            ],
        )?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Claims, abandons, readiness (design 2.4, 2.6)
    // -----------------------------------------------------------------------------------------

    /// Claims pending sources into free lanes, never two in-flight pages of one host.
    fn claim(&self, rid: &str, completing_idx: i64, lanes: u32) -> R<Vec<Claimed>> {
        let rows = self.sources(rid)?;
        let in_flight: Vec<&SourceRow> = rows
            .iter()
            .filter(|s| s.status == "queued" || s.status == "active")
            .collect();
        let mut free = i64::from(lanes) - i64::try_from(in_flight.len()).unwrap_or(0);
        let mut busy_hosts: Vec<&str> = in_flight
            .iter()
            .filter(|s| s.kind == SourceKind::Page)
            .map(|s| s.host_key.as_str())
            .collect();
        let mut claimed = Vec::new();
        for s in rows.iter().filter(|s| s.status == "pending") {
            if free <= 0 {
                break;
            }
            if s.kind == SourceKind::Page && busy_hosts.contains(&s.host_key.as_str()) {
                continue;
            }
            if s.kind == SourceKind::Page {
                busy_hosts.push(&s.host_key);
            }
            free -= 1;
            claimed.push(s);
        }
        if !claimed.is_empty() {
            let mut params: Vec<SqlValue> = vec![completing_idx.into(), rid.into()];
            params.extend(claimed.iter().map(|s| SqlValue::Integer(s.idx)));
            self.exec(
                &format!(
                    "UPDATE sources SET status = 'queued', claimed_by = ? WHERE request_id = ? AND idx IN ({})",
                    placeholders(claimed.len())
                ),
                &params,
            )?;
        }
        Ok(claimed
            .into_iter()
            .map(|s| Claimed {
                idx: u32::try_from(s.idx).unwrap_or(0),
                url: s.url.clone(),
                kind: s.kind,
            })
            .collect())
    }

    /// Sets `abandoned` with the issue line on each source and counts them as ended.
    fn abandon(&self, rid: &str, kind: RequestKind, sources: &[&SourceRow]) -> R<u32> {
        for s in sources {
            let line = match kind {
                RequestKind::Preview => messages::abandoned_preview(&s.url),
                _ => messages::abandoned_post(&s.url),
            };
            let row = self.one(
                "SELECT issues FROM sources WHERE request_id = ? AND idx = ?",
                &[rid.into(), s.idx.into()],
            )?;
            let mut issues: Vec<String> = row
                .and_then(|r| r.first().and_then(SqlValue::as_str).map(str::to_string))
                .and_then(|t| serde_json::from_str(&t).ok())
                .unwrap_or_default();
            issues.push(line);
            self.exec(
                "UPDATE sources SET status = 'abandoned', issues = ? WHERE request_id = ? AND idx = ?",
                &[
                    serde_json::to_string(&issues).unwrap_or_else(|_| "[]".into()).into(),
                    rid.into(),
                    s.idx.into(),
                ],
            )?;
        }
        let n = u32::try_from(sources.len()).unwrap_or(0);
        if n > 0 {
            self.exec(
                "UPDATE requests SET sources_ended = sources_ended + ? WHERE id = ?",
                &[i64::from(n).into(), rid.into()],
            )?;
        }
        Ok(n)
    }

    /// When every source ended and the request is collecting: fixes `jobs_found` and
    /// `jobs_total` and moves to `ready`. Returns whether it did.
    fn finish_collection(&self, rid: &str, jobs_max: u32) -> R<bool> {
        let Some(r) = self.request(rid)? else {
            return Ok(false);
        };
        if r.state != "collecting" || r.sources_ended < r.sources_total {
            return Ok(false);
        }
        let found = self
            .one(
                "SELECT COALESCE(SUM(job_count), 0) FROM sources WHERE request_id = ? AND status = 'done'",
                &[rid.into()],
            )?
            .map(|row| int(row.first()))
            .unwrap_or(0);
        let total = found.min(i64::from(jobs_max));
        self.exec(
            "UPDATE requests SET state = 'ready', jobs_found = ?, jobs_total = ? WHERE id = ?",
            &[found.into(), total.into(), rid.into()],
        )?;
        Ok(true)
    }

    // -----------------------------------------------------------------------------------------
    // Admission and GC (design 2.3, 2.7, 2.8)
    // -----------------------------------------------------------------------------------------

    fn gc(&self, now: i64) -> R<()> {
        let old = now - REQUEST_TTL_MS;
        let pick = "SELECT id FROM requests WHERE created_ms < ? ORDER BY created_ms, id LIMIT 50";
        self.exec(
            &format!("DELETE FROM sources WHERE request_id IN ({pick})"),
            &[old.into()],
        )?;
        self.exec(
            &format!("DELETE FROM pages WHERE request_id IN ({pick})"),
            &[old.into()],
        )?;
        self.exec(
            &format!("DELETE FROM requests WHERE id IN ({pick})"),
            &[old.into()],
        )?;
        self.exec(
            "DELETE FROM rate_stamps WHERE id IN (SELECT id FROM rate_stamps WHERE stamp_ms < ? LIMIT 200)",
            &[(now - STAMP_TTL_MS).into()],
        )?;
        let today = budget::day_key(u64::try_from(now).unwrap_or(0));
        let last = self
            .one("SELECT v FROM meta WHERE k = 'gc_day'", &[])?
            .map(|r| text(r.first()));
        if last.as_deref() != Some(today.as_str()) {
            self.exec(
                "DELETE FROM history WHERE state = 0 AND created_ms < ?",
                &[(now - RESERVATION_TTL_MS).into()],
            )?;
            let keep_from =
                budget::day_key(u64::try_from(now - BUDGET_KEEP_DAYS * 86_400_000).unwrap_or(0));
            self.exec("DELETE FROM budget WHERE day < ?", &[keep_from.into()])?;
            self.exec(
                "INSERT INTO meta(k, v) VALUES ('gc_day', ?) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
                &[today.into()],
            )?;
        }
        Ok(())
    }

    fn admit(&self, req: &AdmitRequest, now: i64, probe: bool) -> R<AdmitResponse> {
        self.gc(now)?;
        if self
            .one(
                "SELECT 1 FROM requests WHERE id = ?",
                &[req.id.as_str().into()],
            )?
            .is_some()
        {
            return Ok(AdmitResponse::Duplicate);
        }
        let day = budget::day_key(u64::try_from(now).unwrap_or(0));
        let (used_sources, used_rows) = self
            .one(
                "SELECT sources, rows_est FROM budget WHERE day = ?",
                &[day.into()],
            )?
            .map(|r| (int(r.first()), int(r.get(1))))
            .unwrap_or((0, 0));
        let n = i64::try_from(req.sources.len()).unwrap_or(i64::MAX);
        if let Some(meter) =
            budget::refusal(used_sources, used_rows, n, req.sources_max, req.rows_max)
        {
            return Ok(AdmitResponse::OverBudget {
                meter: meter.to_string(),
                reset_unix: budget::next_midnight_unix(u64::try_from(now).unwrap_or(0)),
            });
        }
        let mut stamp_id = None;
        if !req.trusted && !probe {
            let horizon = limits::horizon_ms(req.hour_limit, req.day_limit);
            if horizon > 0 {
                let stamps: Vec<i64> = self
                    .exec(
                        "SELECT stamp_ms FROM rate_stamps WHERE user_id = ? AND stamp_ms > ? ORDER BY stamp_ms",
                        &[req.user_id.as_str().into(), (now - horizon).into()],
                    )?
                    .iter()
                    .map(|r| int(r.first()))
                    .collect();
                if let Some(b) = limits::decide(&stamps, now, req.hour_limit, req.day_limit) {
                    return Ok(AdmitResponse::Blocked {
                        retry_after_s: b.retry_after_s,
                        window: b.window.to_string(),
                        limit: b.limit,
                    });
                }
                stamp_id = self
                    .one(
                        "INSERT INTO rate_stamps(user_id, stamp_ms) VALUES (?, ?) RETURNING id",
                        &[req.user_id.as_str().into(), now.into()],
                    )?
                    .map(|r| int(r.first()));
            }
        }
        let stamp_ms = stamp_id.map(|_| now);
        if req.sources.is_empty() {
            return Ok(AdmitResponse::AdmittedEmpty { stamp_id, stamp_ms });
        }
        let kind = if probe { RequestKind::Probe } else { req.kind };
        self.exec(
            "INSERT INTO requests(id, kind, guild_id, user_id, app_id, token, created_ms, stamp_id, pre_issues, sources_total, state, admitted_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 'collecting', ?)",
            &[
                req.id.as_str().into(),
                kind.as_str().into(),
                req.guild_id.as_str().into(),
                req.user_id.as_str().into(),
                req.app_id.as_str().into(),
                req.token.as_str().into(),
                req.created_ms.into(),
                stamp_id.into(),
                serde_json::to_string(&req.pre_issues).unwrap_or_else(|_| "[]".into()).into(),
                n.into(),
                now.into(),
            ],
        )?;
        for batch in req.sources.chunks(SOURCE_BATCH) {
            let mut params = Vec::with_capacity(batch.len() * 5);
            for s in batch {
                params.push(req.id.as_str().into());
                params.push(i64::from(s.idx).into());
                params.push(s.url.as_str().into());
                params.push(s.kind.as_str().into());
                params.push(s.host_key.as_str().into());
            }
            let values = vec!["(?, ?, ?, ?, ?, 'pending')"; batch.len()].join(", ");
            self.exec(
                &format!("INSERT INTO sources(request_id, idx, url, kind, host_key, status) VALUES {values}"),
                &params,
            )?;
        }
        let claimed = self.claim(&req.id, -1, req.lanes)?;
        self.add_budget(now, n, budget::admission_rows(n))?;
        Ok(AdmitResponse::Admitted {
            stamp_id,
            claimed,
            stamp_ms,
        })
    }

    /// Undoes an admission the user was told did not start (F3): the rate stamp, the request
    /// and its sources, and its budget share. A `ready` request is undone like a collecting
    /// one: nothing was dispatched (`/plan` moves it to `dispatching`), and its queued finalize
    /// and timers then find no request and do nothing. A request that started dispatching (or
    /// closed) is kept: its jobs may be on their way to the channels, and dropping its rows
    /// would lose their commits; it runs to its summary.
    ///
    /// The stamp released is the one recorded with the request, in the same transaction that
    /// deletes the request, so an undo retried after its answer was lost finds neither and
    /// touches nothing: SQLite gives a deleted stamp's id to the next stamp, which may be
    /// another user's. Without a request (an `admitted_empty` admission), the stamp named by
    /// `stamp_id` is deleted only with its user (and its time, when known).
    ///
    /// The budget share goes back to the day the admission charged it (`admitted_ms`, else the
    /// time of its rate stamp, else the interaction's creation for a request admitted by code
    /// that kept neither): an interaction created before midnight UTC can be admitted after it.
    fn abort_admission(&self, req: &AbortAdmission) -> R<AbortResponse> {
        let row = self.request(&req.id)?;
        if row
            .as_ref()
            .is_some_and(|r| r.state != "collecting" && r.state != "ready")
        {
            return Ok(AbortResponse {
                ok: true,
                kept: true,
            });
        }
        let Some(r) = row else {
            if let (Some(stamp), Some(user)) = (req.stamp_id, req.user_id.as_deref()) {
                let mut sql = String::from("DELETE FROM rate_stamps WHERE id = ? AND user_id = ?");
                let mut params: Vec<SqlValue> = vec![stamp.into(), user.into()];
                if let Some(ms) = req.stamp_ms {
                    sql.push_str(" AND stamp_ms = ?");
                    params.push(ms.into());
                }
                self.exec(&sql, &params)?;
            }
            return Ok(AbortResponse {
                ok: true,
                kept: false,
            });
        };
        let owner = self.one(
            "SELECT stamp_id, user_id FROM requests WHERE id = ?",
            &[req.id.as_str().into()],
        )?;
        let mut charged_ms = r.admitted_ms;
        if let Some(owner) = owner {
            if let Some(stamp) = owner.first().and_then(SqlValue::as_i64) {
                let params: [SqlValue; 2] = [stamp.into(), text(owner.get(1)).into()];
                if charged_ms.is_none() {
                    charged_ms = self
                        .one(
                            "SELECT stamp_ms FROM rate_stamps WHERE id = ? AND user_id = ?",
                            &params,
                        )?
                        .and_then(|row| row.first().and_then(SqlValue::as_i64));
                }
                self.exec(
                    "DELETE FROM rate_stamps WHERE id = ? AND user_id = ?",
                    &params,
                )?;
            }
        }
        let n = r.sources_total;
        self.exec(
            "DELETE FROM sources WHERE request_id = ?",
            &[req.id.as_str().into()],
        )?;
        self.exec(
            "DELETE FROM pages WHERE request_id = ?",
            &[req.id.as_str().into()],
        )?;
        self.exec(
            "DELETE FROM requests WHERE id = ?",
            &[req.id.as_str().into()],
        )?;
        self.add_budget(
            charged_ms.unwrap_or(r.created_ms),
            -n,
            -budget::admission_rows(n),
        )?;
        Ok(AbortResponse {
            ok: true,
            kept: false,
        })
    }

    // -----------------------------------------------------------------------------------------
    // Sources (F4, F5)
    // -----------------------------------------------------------------------------------------

    fn stop(reason: &str, finalize: bool, claimed: Vec<Claimed>) -> SourceStartResponse {
        SourceStartResponse {
            go: false,
            reason: Some(reason.to_string()),
            finalize,
            claimed,
            ..SourceStartResponse::default()
        }
    }

    fn source_start(&self, req: &SourceStart, now: i64) -> R<SourceStartResponse> {
        let Some(r) = self.request(&req.rid)?.filter(|r| !r.closed()) else {
            return Ok(Self::stop("gone", false, Vec::new()));
        };
        let Some(s) = self.source(&req.rid, req.idx)? else {
            return Ok(Self::stop("gone", false, Vec::new()));
        };
        if s.ended() {
            // Every redelivery comes through here first, so this is where it gets what the
            // ending call handed out and a failed send may have lost: the sources this one
            // claimed that are still queued, and the finalize while no finalize holds a live
            // lease (as a duplicate `/source_done` answers, design 2.4, m5, P10).
            let claimed = self.queued_claims_of(&req.rid, req.idx)?;
            let finalize = r.state == "ready" && !r.live_lease(now);
            return Ok(Self::stop("ended", finalize, claimed));
        }
        if now + req.max_phase_ms > r.hard_at() {
            self.abandon(&req.rid, r.kind, &[&s])?;
            let claimed = self.claim(&req.rid, s.idx, req.lanes)?;
            let finalize = self.finish_collection(&req.rid, req.jobs_max)?;
            return Ok(Self::stop("deadline", finalize, claimed));
        }
        let column = match req.phase {
            Phase::Fetch => "fetch_starts",
            Phase::Parse => "parse_starts",
        };
        self.exec(
            &format!("UPDATE sources SET {column} = {column} + 1, status = 'active' WHERE request_id = ? AND idx = ?"),
            &[req.rid.as_str().into(), i64::from(req.idx).into()],
        )?;
        let page_stored = self
            .one(
                "SELECT 1 FROM pages WHERE request_id = ? AND idx = ?",
                &[req.rid.as_str().into(), i64::from(req.idx).into()],
            )?
            .is_some();
        Ok(SourceStartResponse {
            go: true,
            degrade: u8::try_from(s.fetch_starts.clamp(0, 2)).unwrap_or(2),
            page_stored,
            url: s.url,
            hard_at: r.hard_at(),
            kind: Some(r.kind),
            reason: None,
            finalize: false,
            claimed: Vec::new(),
        })
    }

    fn put_page(&self, rid: &str, idx: u32, body: &[u8]) -> R<PutPageResponse> {
        let gone = |reason: &str| PutPageResponse {
            ok: false,
            reason: Some(reason.to_string()),
        };
        if self.request(rid)?.filter(|r| !r.closed()).is_none() {
            return Ok(gone("gone"));
        }
        let Some(s) = self.source(rid, idx)? else {
            return Ok(gone("gone"));
        };
        if s.status != "active" || s.kind != SourceKind::Page {
            return Ok(gone("ended"));
        }
        self.exec(
            "INSERT OR REPLACE INTO pages(request_id, idx, body) VALUES (?, ?, ?)",
            &[rid.into(), i64::from(idx).into(), body.to_vec().into()],
        )?;
        Ok(PutPageResponse {
            ok: true,
            reason: None,
        })
    }

    fn get_page(&self, rid: &str, idx: u32) -> R<Option<Vec<u8>>> {
        Ok(self
            .one(
                "SELECT body FROM pages WHERE request_id = ? AND idx = ?",
                &[rid.into(), i64::from(idx).into()],
            )?
            .and_then(|r| r.into_iter().next())
            .and_then(SqlValue::into_bytes))
    }

    fn queued_claims_of(&self, rid: &str, idx: u32) -> R<Vec<Claimed>> {
        let rows = self.exec(
            "SELECT idx, url, kind FROM sources WHERE request_id = ? AND claimed_by = ? AND status = 'queued' ORDER BY idx",
            &[rid.into(), i64::from(idx).into()],
        )?;
        Ok(rows
            .into_iter()
            .map(|r| Claimed {
                idx: u32::try_from(int(r.first())).unwrap_or(0),
                url: text(r.get(1)),
                kind: source_kind(&text(r.get(2))),
            })
            .collect())
    }

    fn source_done(&self, req: &SourceDone, now: i64) -> R<SourceDoneResponse> {
        let Some(r) = self.request(&req.rid)?.filter(|r| !r.closed()) else {
            return Ok(SourceDoneResponse::Gone);
        };
        let Some(s) = self.source(&req.rid, req.idx)? else {
            return Ok(SourceDoneResponse::Gone);
        };
        match s.status.as_str() {
            "abandoned" => return Ok(SourceDoneResponse::Late),
            "done" => {
                return Ok(SourceDoneResponse::Duplicate {
                    finalize: r.state == "ready" && !r.live_lease(now),
                    claimed: self.queued_claims_of(&req.rid, req.idx)?,
                })
            }
            _ => {}
        }
        self.exec(
            "UPDATE sources SET status = 'done', issues = ?, retryable = ?, job_count = ?, jobs = ? WHERE request_id = ? AND idx = ?",
            &[
                serde_json::to_string(&req.issues).unwrap_or_else(|_| "[]".into()).into(),
                i64::from(req.retryable).into(),
                i64::from(req.job_count).into(),
                req.jobs.get().into(),
                req.rid.as_str().into(),
                i64::from(req.idx).into(),
            ],
        )?;
        if r.kind != RequestKind::Probe {
            self.exec(
                "DELETE FROM pages WHERE request_id = ? AND idx = ?",
                &[req.rid.as_str().into(), i64::from(req.idx).into()],
            )?;
        }
        self.exec(
            "UPDATE requests SET sources_ended = sources_ended + 1 WHERE id = ?",
            &[req.rid.as_str().into()],
        )?;
        self.add_budget(now, 0, budget::source_rows(i64::from(req.job_count)))?;
        let claimed = self.claim(&req.rid, i64::from(req.idx), req.lanes)?;
        let finalize = self.finish_collection(&req.rid, req.jobs_max)?;
        Ok(SourceDoneResponse::Recorded { finalize, claimed })
    }

    // -----------------------------------------------------------------------------------------
    // Timers (F9)
    // -----------------------------------------------------------------------------------------

    fn abandon_all(&self, rid: &str, kind: RequestKind, jobs_max: u32) -> R<u32> {
        let rows = self.sources(rid)?;
        let open: Vec<&SourceRow> = rows.iter().filter(|s| !s.ended()).collect();
        let n = self.abandon(rid, kind, &open)?;
        self.finish_collection(rid, jobs_max)?;
        Ok(n)
    }

    fn timer(&self, req: &TimerRequest, now: i64) -> R<TimerResponse> {
        let Some(r) = self.request(&req.rid)?.filter(|r| !r.closed()) else {
            return Ok(TimerResponse::None);
        };
        self.timer_stage(&req.rid, r, req.stage, Some(&req.holder), now, req.jobs_max)
    }

    /// The timer action table of design 2.6 for a request that is not closed. `holder` is the
    /// timer's lease holder (`timer:{message id}`); a dead timer has none (`None`), so the
    /// summary stage of a post only schedules the hard stop, without the interim message.
    fn timer_stage(
        &self,
        rid: &str,
        r: RequestRow,
        stage: TimerStage,
        holder: Option<&str>,
        now: i64,
        jobs_max: u32,
    ) -> R<TimerResponse> {
        match r.state.as_str() {
            "ready" => {
                // A summary timer delivered again after an earlier delivery took the interim
                // lease and died before `/interim_done`: the lease is its own, so it gives it
                // up, or the finalize would wait up to 330 s, past the interaction token.
                if holder.is_some() && r.lease_id.as_deref() == holder {
                    self.release_lease(rid)?;
                }
                return Ok(TimerResponse::Finalize { abandoned: 0 });
            }
            "dispatching" => {
                return Ok(if r.lease_until > now {
                    TimerResponse::None
                } else {
                    TimerResponse::Finalize { abandoned: 0 }
                })
            }
            _ => {}
        }
        // collecting
        match (stage, r.kind) {
            (TimerStage::Summary, RequestKind::Preview) | (TimerStage::Hard, _) => {
                let abandoned = self.abandon_all(rid, r.kind, jobs_max)?;
                Ok(TimerResponse::Finalize { abandoned })
            }
            (TimerStage::Summary, _) if r.interim_sent => Ok(TimerResponse::ScheduleHard {
                hard_at: r.hard_at(),
            }),
            (TimerStage::Summary, _) => {
                let Some(holder) = holder else {
                    return Ok(TimerResponse::ScheduleHard {
                        hard_at: r.hard_at(),
                    });
                };
                if r.live_lease_by_other(holder, now) {
                    return Ok(TimerResponse::None);
                }
                self.exec(
                    "UPDATE requests SET lease_id = ?, lease_until = ?, lease_prev = NULL WHERE id = ?",
                    &[holder.into(), (now + INTERIM_LEASE_MS).into(), rid.into()],
                )?;
                let hard_at = r.hard_at();
                Ok(TimerResponse::Interim {
                    kind: r.kind,
                    app_id: r.app_id,
                    token: r.token,
                    created_ms: r.created_ms,
                    sources_ended: u32::try_from(r.sources_ended).unwrap_or(0),
                    sources_total: u32::try_from(r.sources_total).unwrap_or(0),
                    hard_at,
                })
            }
        }
    }

    fn interim_done(&self, req: &InterimDone) -> R<InterimDoneResponse> {
        let Some(r) = self.request(&req.rid)? else {
            return Ok(InterimDoneResponse { finalize: false });
        };
        self.exec(
            "UPDATE requests SET interim_sent = 1 WHERE id = ?",
            &[req.rid.as_str().into()],
        )?;
        if r.lease_id.as_deref() == Some(req.holder.as_str()) {
            self.exec(
                "UPDATE requests SET lease_id = NULL, lease_until = 0, lease_prev = NULL WHERE id = ?",
                &[req.rid.as_str().into()],
            )?;
        }
        Ok(InterimDoneResponse {
            finalize: r.state == "ready",
        })
    }

    // -----------------------------------------------------------------------------------------
    // Dispatch (F6, F7)
    // -----------------------------------------------------------------------------------------

    fn channels(&self, guild_id: &str) -> R<Vec<ChannelRow>> {
        let rows = self.exec(
            "SELECT team, channel_id, name, verified_ms FROM channels WHERE guild_id = ? ORDER BY team",
            &[guild_id.into()],
        )?;
        Ok(rows
            .into_iter()
            .map(|r| ChannelRow {
                guild_id: guild_id.to_string(),
                team: text(r.first()),
                channel_id: text(r.get(1)),
                name: text(r.get(2)),
                verified_ms: int(r.get(3)),
            })
            .collect())
    }

    fn plan(&self, req: &PlanRequest, now: i64) -> R<PlanResponse> {
        let Some(r) = self.request(&req.rid)?.filter(|r| !r.closed()) else {
            return Ok(PlanResponse::Closed);
        };
        if r.live_lease_by_other(&req.lease_id, now) && !r.may_take_back(&req.lease_id) {
            let wait = ((r.lease_until - now + 999) / 1000).max(1);
            let retry_in_s = u32::try_from(wait).unwrap_or(1);
            // A busy copy (or continuation) while the request's waiting copy is due back soon:
            // it ends without a copy of its own (a Worker that knows the answer says so; an
            // older one always sends its copy).
            if req.one_copy && r.copy_covers(&req.lease_id, now) {
                return Ok(PlanResponse::Busy {
                    retry_in_s,
                    lease: None,
                    covered: true,
                });
            }
            // The finalize looks again in a copy of itself, which carries a lease of its own:
            // its dead letter then names the lease it dispatched under, whatever message id
            // Queues gives it, and a redelivery of the busy finalize gets another one. That
            // copy becomes the request's waiting one, due when the Worker sends it back.
            let lease = self.mint_lease(COPY_LEASE_PREFIX)?;
            let due = now.saturating_add(wait.min(i64::from(MAX_BUSY_RETRY_S)) * 1000);
            self.exec(
                "UPDATE requests SET copy_lease = ?, copy_prev = ?, copy_due = ? WHERE id = ?",
                &[
                    lease.as_str().into(),
                    req.lease_id.as_str().into(),
                    due.into(),
                    req.rid.as_str().into(),
                ],
            )?;
            return Ok(PlanResponse::Busy {
                retry_in_s,
                lease: Some(lease),
                covered: false,
            });
        }
        if r.state == "collecting" {
            return Ok(PlanResponse::NotReady);
        }
        // A chunk still open means its delivery died (or lost its lease) while the cursor was
        // at the job there. Poison counts only the deaths of deliveries that planned at that
        // job (M3); every death is remembered by its cursor, since the delivery may have moved
        // the cursor there and posted the job before its commit.
        let mut r = r;
        if r.plan_open {
            if r.plan_cursor == r.cursor {
                r.cursor_crashes += 1;
            }
            r.died_cursor = r.cursor;
        }
        let crashes = r.cursor_crashes;
        // The waiting copy that plans here no longer waits, and neither does the copy of a
        // sender that plans here: that sender came back (its delivery failed, maybe before it
        // sent the copy) and now holds the request. Either way the record goes, and the next
        // busy finalize sends a copy that waits for this holder; the copy, if it went out,
        // carries the chain on when it comes first, or ends.
        self.exec(
            "UPDATE requests SET lease_id = ?, lease_until = ?, lease_prev = NULL, state = CASE WHEN state = 'ready' THEN 'dispatching' ELSE state END, plan_open = 1, plan_cursor = cursor, cursor_crashes = ?, died_cursor = ?, copy_lease = CASE WHEN copy_lease = ? OR copy_prev = ? THEN NULL ELSE copy_lease END WHERE id = ?",
            &[
                req.lease_id.as_str().into(),
                (now + LEASE_MS).into(),
                crashes.into(),
                r.died_cursor.into(),
                req.lease_id.as_str().into(),
                req.lease_id.as_str().into(),
                req.rid.as_str().into(),
            ],
        )?;
        let heavy = self
            .one(
                &format!("SELECT pre_issues, outcomes, {POSTED_SQL} FROM requests WHERE id = ?"),
                &[req.rid.as_str().into()],
            )?
            .unwrap_or_default();
        let pre_issues = raw_json(&text(heavy.first()), "[]");
        let outcomes = text(heavy.get(1));
        let posted = int(heavy.get(2));
        let rows = self.exec(
            "SELECT idx, url, kind, status, issues, retryable, job_count FROM sources WHERE request_id = ? ORDER BY idx",
            &[req.rid.as_str().into()],
        )?;
        let sources: Vec<PlanSource> = rows
            .into_iter()
            .map(|row| PlanSource {
                idx: u32::try_from(int(row.first())).unwrap_or(0),
                url: text(row.get(1)),
                kind: source_kind(&text(row.get(2))),
                status: text(row.get(3)),
                issues: raw_json(&text(row.get(4)), "[]"),
                retryable: int(row.get(5)) != 0,
                job_count: u32::try_from(int(row.get(6))).unwrap_or(0),
            })
            .collect();
        let jobs_total = u32::try_from(r.jobs_total).unwrap_or(0);
        let cursor = u32::try_from(r.cursor).unwrap_or(0);
        let (lo, hi) = if r.kind == RequestKind::Preview {
            (0, PREVIEW_JOBS.min(jobs_total))
        } else {
            (cursor, cursor.saturating_add(req.max_jobs).min(jobs_total))
        };
        let mut wanted: Vec<(u32, u32)> = Vec::new();
        let mut first = 0u32;
        for s in sources.iter().filter(|s| s.status == "done") {
            let end = first.saturating_add(s.job_count);
            if s.job_count > 0 && first < hi && end > lo {
                wanted.push((s.idx, first));
            }
            first = end;
            if first >= hi {
                break;
            }
        }
        let mut chunk = Vec::with_capacity(wanted.len());
        for (idx, first_seq) in wanted {
            let jobs = self
                .one(
                    "SELECT jobs FROM sources WHERE request_id = ? AND idx = ?",
                    &[req.rid.as_str().into(), i64::from(idx).into()],
                )?
                .map(|row| text(row.first()))
                .unwrap_or_default();
            chunk.push(ChunkPart {
                source_idx: idx,
                first_seq,
                jobs: raw_json(&jobs, "[]"),
            });
        }
        let poison_seq = (crashes >= 2 && r.kind != RequestKind::Preview).then_some(cursor);
        let died_at_cursor = r.died_at_cursor();
        let stalls =
            u8::try_from(r.stalls_since_post(posted).min(i64::from(u8::MAX))).unwrap_or(u8::MAX);
        Ok(PlanResponse::Ok(Box::new(Plan {
            request: PlanInfo {
                kind: r.kind,
                guild_id: r.guild_id.clone(),
                app_id: r.app_id,
                token: r.token,
                created_ms: r.created_ms,
                pre_issues,
                interim_sent: r.interim_sent,
            },
            sources,
            jobs_found: u32::try_from(r.jobs_found).unwrap_or(0),
            jobs_total,
            cursor,
            chunk,
            outcomes,
            channels: self.channels(&r.guild_id)?,
            poison_seq,
            died_at_cursor,
            stalls: Some(stalls),
        })))
    }

    /// One line of `outcomes`: `{"s":seq,"p":1|0,"l":line}` and a newline.
    fn outcome_line(seq: u32, posted: bool, line: &str) -> R<String> {
        let outcome = Outcome {
            s: seq,
            p: u8::from(posted),
            l: line.to_string(),
        };
        let mut json = serde_json::to_string(&outcome).map_err(|e| Fail::Bad(e.to_string()))?;
        json.push('\n');
        Ok(json)
    }

    fn owner(rid: &str, seq: i64) -> String {
        format!("{rid}:{seq}")
    }

    /// A lease id no message has carried yet: for a continuation (`/step {handover}`), the
    /// copy of a busy finalize (`/plan`) or the retry of a dead one (`/dlq`). The counter is one
    /// `meta` row shared by the three prefixes, so an id never comes back, whatever happened to
    /// earlier leases (design 2.6: each lease id belongs to one message).
    fn mint_lease(&self, prefix: &str) -> R<String> {
        let n = self
            .one(
                "INSERT INTO meta(k, v) VALUES ('lease_seq', '1') ON CONFLICT(k) DO UPDATE SET v = CAST(v AS INTEGER) + 1 RETURNING v",
                &[],
            )?
            .and_then(|row| row.into_iter().next())
            .and_then(|v| match v {
                SqlValue::Integer(n) => Some(n),
                SqlValue::Text(t) => t.parse::<i64>().ok(),
                _ => None,
            })
            .ok_or_else(|| Fail::Sql(SqlError("the lease counter did not answer".into())))?;
        Ok(format!("{prefix}{n}"))
    }

    /// `/v1/step`. The request row is written once, at the end (lease, outcome, cursor, flush),
    /// so a posted job costs 3 rows with its commit and the next job's reservation (design 2.5,
    /// B1). Both seq checks run before any write.
    ///
    /// `handover` replaces the lease with a fresh id for a continuation and `lease_to` gives it
    /// to a named id (both only for the holder: the compare-and-set below), so a lease id is
    /// always carried by one message. `outcomes` answers with every outcome line recorded.
    ///
    /// `lease_to` (a sender of the first deployed version taking its lease back from a
    /// continuation it could not send; this code's senders do it at `/plan`) is accepted only
    /// from the holder that handed over, while that continuation has not started
    /// (`may_take_back`): once started it may be posting, or sending the summary after its
    /// final flush, and a second dispatcher would post its jobs again.
    ///
    /// `stall` (a handover after a chunk that posted nothing: a long 429, the call budget) adds
    /// one to the stalls counted since the request's last post (and to version 2's count at the
    /// cursor); every finalize of the request reads that count at `/plan`. One stall is counted
    /// per rate-limit window: the step's `wait_s` (its continuation's wait) opens one, and a
    /// stall inside it adds nothing. A post ends the stall (the count kept with the old number
    /// of posts reads 0). A step that moves the cursor starts the count of dead finalizes and
    /// crashed chunks afresh.
    fn step(&self, req: &StepRequest, now: i64) -> R<StepResponse> {
        let Some(r) = self.request(&req.rid)?.filter(|r| !r.closed()) else {
            return Ok(StepResponse::LeaseLost);
        };
        if r.lease_id.as_deref() != Some(req.lease_id.as_str()) {
            return Ok(StepResponse::LeaseLost);
        }
        if let Some(to) = &req.lease_to {
            if !r.may_take_back(to) {
                return Ok(StepResponse::LeaseLost);
            }
        }
        let done_applies = match &req.done {
            Some(done) => {
                let seq = i64::from(done.seq);
                if seq > r.cursor {
                    return Err(Fail::Conflict(format!(
                        "done seq {seq} is past the cursor {}",
                        r.cursor
                    )));
                }
                seq == r.cursor
            }
            None => false,
        };
        let mut cursor = if done_applies { r.cursor + 1 } else { r.cursor };
        if let Some(reserve) = &req.reserve {
            let seq = i64::from(reserve.seq);
            if seq > cursor {
                return Err(Fail::Conflict(format!(
                    "reserve seq {seq} is past the cursor {cursor}"
                )));
            }
        }
        let mut appended = String::new();
        let mut cursor_moved = false;
        let posted_now = req
            .done
            .as_ref()
            .is_some_and(|done| done_applies && done.kind == DoneKind::Posted);
        if let Some(done) = req.done.as_ref().filter(|_| done_applies) {
            let seq = i64::from(done.seq);
            let key = done.key.as_deref().unwrap_or("");
            match done.kind {
                DoneKind::Posted => {
                    if !key.is_empty() {
                        self.exec(
                            "INSERT INTO history(key, state, owner, created_ms) VALUES (?, 1, NULL, ?) ON CONFLICT(key) DO UPDATE SET state = 1, owner = NULL",
                            &[key.into(), now.into()],
                        )?;
                    }
                }
                DoneKind::Abort => {
                    if !key.is_empty() {
                        self.exec(
                            "DELETE FROM history WHERE key = ? AND state = 0 AND owner = ?",
                            &[key.into(), Self::owner(&req.rid, seq).into()],
                        )?;
                    }
                }
                DoneKind::Issue => {}
            }
            appended.push_str(&Self::outcome_line(
                done.seq,
                done.kind == DoneKind::Posted,
                &done.line,
            )?);
            cursor_moved = true;
        }
        let mut reserve_result = None;
        if let Some(reserve) = &req.reserve {
            let seq = i64::from(reserve.seq);
            if seq < cursor {
                reserve_result = Some(ReserveResult {
                    already: true,
                    ..ReserveResult::default()
                });
            } else {
                let own = Self::owner(&req.rid, seq);
                let keys: Vec<&str> = reserve
                    .keys
                    .iter()
                    .map(String::as_str)
                    .filter(|k| !k.is_empty())
                    .collect();
                let mut duplicate = false;
                let mut own_found = false;
                if !keys.is_empty() {
                    let params: Vec<SqlValue> = keys.iter().map(|k| (*k).into()).collect();
                    let rows = self.exec(
                        &format!(
                            "SELECT state, owner, created_ms FROM history WHERE key IN ({})",
                            placeholders(keys.len())
                        ),
                        &params,
                    )?;
                    for row in rows {
                        let state = int(row.first());
                        let owner = opt_text(row.get(1));
                        let created = int(row.get(2));
                        let mine = owner.as_deref() == Some(own.as_str());
                        if state == 1 || (!mine && created > now - RESERVATION_FRESH_MS) {
                            duplicate = true;
                        }
                        own_found |= state == 0 && mine;
                    }
                }
                if !duplicate {
                    if let Some(new_key) = keys.first() {
                        self.exec(
                            "INSERT OR REPLACE INTO history(key, state, owner, created_ms) VALUES (?, 0, ?, ?)",
                            &[(*new_key).into(), own.into(), now.into()],
                        )?;
                    }
                }
                reserve_result = Some(ReserveResult {
                    duplicate,
                    already: false,
                    own: own_found,
                });
            }
        }
        if let Some(give_up) = &req.give_up {
            // The job at the cursor keeps its reservation when a delivery died there: it may
            // have posted the job before its commit (as after a failed re-post, 2.5), and
            // another request must not post it again while the reservation is fresh. A Worker
            // of this version names that job in `done` first, which moves the cursor past it.
            let died_here = r.died_at_cursor() && cursor == r.cursor;
            if !died_here {
                self.exec(
                    "DELETE FROM history WHERE state = 0 AND owner = ?",
                    &[Self::owner(&req.rid, cursor).into()],
                )?;
            }
            if cursor < r.jobs_total {
                appended.push_str(&Self::outcome_line(
                    u32::try_from(cursor).unwrap_or(0),
                    false,
                    &give_up.line,
                )?);
                cursor = r.jobs_total;
                cursor_moved = true;
            }
        }
        let new_lease = match req.lease_to.as_deref().filter(|id| !id.is_empty()) {
            Some(id) => Some(id.to_string()),
            None if req.handover => Some(self.mint_lease(LEASE_PREFIX)?),
            None => None,
        };
        // The request row, once: the lease renewal (compare-and-set above), then what changed.
        let mut sets = vec!["lease_until = ?"];
        let mut params: Vec<SqlValue> = vec![(now + LEASE_MS).into()];
        if let Some(lease) = &new_lease {
            // A handover records who handed over (it may take the lease back while the
            // continuation has not started); a take-back clears it.
            sets.push("lease_id = ?, lease_prev = ?");
            params.push(lease.as_str().into());
            params.push(if req.lease_to.is_some() {
                SqlValue::Null
            } else {
                req.lease_id.as_str().into()
            });
        }
        if !appended.is_empty() {
            sets.push("outcomes = outcomes || ?");
            params.push(appended.into());
        }
        if cursor_moved {
            // The dispatch moved on: only dead finalizes and crashes at the new cursor count
            // toward the DLQ's give-up and the poison skip. Each reset needs the cursor to move,
            // which it does at most `jobs_total` times, so dead finalizes still end a request
            // that stops progressing.
            sets.push("cursor = ?, cursor_crashes = 0, dlq_finalizes = 0");
            params.push(cursor.into());
        }
        // The stalls counted since the last post once this step applied, for the answer.
        let mut stalls_after = None;
        if req.stall {
            // The posted outcomes once this step applies; the count kept with another number
            // (a post since) starts again.
            let posted = self.posted_count(&req.rid)? + i64::from(posted_now);
            let same = r.stall_posts == posted;
            let at_cursor = if r.stall_cursor == cursor {
                r.stalls.max(0)
            } else {
                0
            };
            // Inside the window of the last stall counted, this is the 429 that stall met, met
            // again: the sender's redelivery took the lease back (its step's answer was lost, or
            // its continuation could not be sent) or another finalize took over before
            // `retry_after` passed. Counting it would spend the give-up's budget in one window.
            if same && now < r.stall_until {
                stalls_after = Some(r.req_stalls.max(0).max(at_cursor));
            } else {
                let since = if same { r.req_stalls.max(0) + 1 } else { 1 };
                let wait_ms = i64::from(req.wait_s).saturating_mul(1000);
                sets.push(
                    "stalls = CASE WHEN stall_cursor = ? THEN MAX(stalls, 0) + 1 ELSE 1 END, stall_cursor = ?, req_stalls = ?, stall_posts = ?, stall_until = ?",
                );
                params.push(cursor.into());
                params.push(cursor.into());
                params.push(since.into());
                params.push(posted.into());
                params.push(now.saturating_add(wait_ms).into());
                stalls_after = Some(since.max(at_cursor + 1));
            }
        }
        if req.flush {
            sets.push("plan_open = 0");
        }
        params.push(req.rid.as_str().into());
        let returning = if req.outcomes {
            " RETURNING outcomes"
        } else {
            ""
        };
        let row = self.one(
            &format!(
                "UPDATE requests SET {} WHERE id = ?{returning}",
                sets.join(", ")
            ),
            &params,
        )?;
        let outcomes = req
            .outcomes
            .then(|| row.map(|r| text(r.first())).unwrap_or_default());
        Ok(StepResponse::Ok {
            reserve: reserve_result,
            lease: new_lease,
            outcomes,
            stalls: stalls_after
                .map(|n| u8::try_from(n.min(i64::from(u8::MAX))).unwrap_or(u8::MAX)),
        })
    }

    /// `/v1/close` from a finalize: refused (`false`) while another id holds a live lease,
    /// whose finalize then closes the request itself. A closed or missing request is `true`.
    fn close_as(&self, req: &CloseRequest, now: i64) -> R<bool> {
        let Some(r) = self.request(&req.rid)?.filter(|r| !r.closed()) else {
            return Ok(true);
        };
        if r.live_lease_by_other(&req.lease_id, now) {
            return Ok(false);
        }
        self.close(&req.rid, now)?;
        Ok(true)
    }

    fn close(&self, rid: &str, now: i64) -> R<()> {
        let Some(r) = self.request(rid)? else {
            return Ok(());
        };
        self.exec(
            "UPDATE requests SET state = 'closed', closed_ms = ?, token = '', lease_id = NULL, lease_until = 0, lease_prev = NULL, plan_open = 0 WHERE id = ?",
            &[now.into(), rid.into()],
        )?;
        if r.kind != RequestKind::Probe {
            self.exec(
                "UPDATE sources SET jobs = NULL WHERE request_id = ?",
                &[rid.into()],
            )?;
            self.exec("DELETE FROM pages WHERE request_id = ?", &[rid.into()])?;
        }
        Ok(())
    }

    fn release_lease(&self, rid: &str) -> R<()> {
        self.exec(
            "UPDATE requests SET lease_id = NULL, lease_until = 0, lease_prev = NULL WHERE id = ?",
            &[rid.into()],
        )?;
        Ok(())
    }

    /// A `finalize` answer to a dead finalize letter: the retry carries a lease minted for it,
    /// so that its own dead letter, if any, names the lease it dispatched under.
    fn retry_letter(&self) -> R<DlqResponse> {
        Ok(DlqResponse {
            action: "finalize".to_string(),
            lease: Some(self.mint_lease(RETRY_LEASE_PREFIX)?),
            ..DlqResponse::default()
        })
    }

    /// A dead `finalize` (F10). Each answer is recorded with the dead letter's own message id
    /// (`dlq_last`), and the same letter delivered again (its answer lost, or its retry's send
    /// failed) gets the same answer. Otherwise, by what the dead letter was (the lease it
    /// dispatched under: the one it carried, or its message id when it carried none and Queues
    /// kept that id):
    ///
    /// - It handed the request over to a continuation that has not started: the minted lease
    ///   is released and the letter gets one more try, not counted.
    /// - It holds the lease: the lease is released, and the letter is counted.
    /// - Another id holds a live lease: the letter gets one more try, not counted. That holder
    ///   may be running (the retry waits behind it, and the request is never closed under it),
    ///   or it may be dead: a holder whose dead letter could not be matched (it carried no lease
    ///   and Queues gave it a new id), whose request this retry then resumes once the lease
    ///   expires. While the request's waiting copy covers a retry (`copy_covers_a_retry`), that
    ///   try is the waiting copy's: it looks at the request again and takes it over once the
    ///   lease expires, and a retry would end at its `/plan` without a copy, so none is sent.
    ///   Not so for a letter without a lease while the live lease is a message id: it may be
    ///   that holder's own letter under a new id, and when the waiting copy was never sent and
    ///   its sender's dead letter was dropped, it is the request's last message. At its first
    ///   delivery it gives the record up and keeps its retry, as a letter of the copy or its
    ///   sender does; delivered again, it is judged as any spared letter (a copy recorded since
    ///   then covers the retry it would send). A minted lease's holder is recognised by its
    ///   letter, and the letters that multiplied (busy copies', retries') all carry minted
    ///   leases.
    /// - Nobody holds a live lease: the letter is counted.
    ///
    /// The first counted letter of a request gets one more try; the next one closes the
    /// request without a summary (`gave_up`, logged by the DLQ consumer). The count starts
    /// afresh whenever the dispatch moves its cursor (`/step`), so only dead letters without
    /// progress in between close a request; the cursor moves at most `jobs_total` times, so a
    /// request whose finalizes keep dying still ends. Every retry, counted
    /// or not, carries a lease minted for it, as busy copies and continuations do, so a holder
    /// that keeps dying is matched and counted. Only a finalize sent without a lease (when the
    /// request became ready, by a timer, or by an older version) can die unmatched, and none is
    /// sent in reply to a finalize, so they are few. No letter of an open request is left
    /// without a finalize to look at it again (its retry, or the waiting copy a retry would wait
    /// for): the one it was may have been its last finalize.
    fn dlq(&self, req: &DlqRequest, now: i64) -> R<DlqResponse> {
        let none = DlqResponse {
            action: "none".to_string(),
            ..DlqResponse::default()
        };
        if req.t == "timer" {
            return self.dlq_timer(req, now);
        }
        if req.t != "finalize" {
            return Ok(none);
        }
        let gave_up = DlqResponse {
            action: "none".to_string(),
            gave_up: true,
            ..DlqResponse::default()
        };
        let Some(r) = self.request(&req.rid)? else {
            return Ok(none);
        };
        let own = req.own_id.as_deref();
        // The lease the dead letter dispatched under: the one it carried, or (a finalize sent
        // without one) its message id. Only an exact match counts: a dead letter whose id
        // changed matches nothing.
        let letter = req.lease.as_deref().or(own);
        // The letter of the request's waiting copy or of the finalize that sent it.
        let names_copy = letter.is_some()
            && (r.copy_lease.as_deref() == letter || r.copy_prev.as_deref() == letter);
        // A spared letter's one more try is the waiting copy's while it covers a retry, unless
        // the letter gives that copy up.
        let spared_try = |r: &RequestRow, gives_copy_up: bool| -> R<DlqResponse> {
            if !gives_copy_up && r.copy_covers_a_retry(now) {
                Ok(DlqResponse {
                    action: "none".to_string(),
                    ..DlqResponse::default()
                })
            } else {
                self.retry_letter()
            }
        };
        // The same dead letter again: the DLQ delivers it again when the answer was lost, or
        // when sending the retry failed. It gets the same answer (each answer is recorded with
        // the letter's own id), so a lost answer neither turns the promised retry into a
        // give-up nor drops the give-up's ERROR line, and a spared letter does not spend the
        // bound twice (its try, again, is the waiting copy's while that covers a retry).
        if let Some(own) = own {
            match recorded_letter(r.dlq_last.as_deref(), own) {
                Some(answer) if answer == LETTER_GAVE_UP => return Ok(gave_up),
                Some(answer) if answer == LETTER_SPARED && !r.closed() && r.live_lease(now) => {
                    return spared_try(&r, names_copy)
                }
                Some(_) if !r.closed() => return self.retry_letter(),
                _ => {}
            }
        }
        if r.closed() {
            return Ok(none);
        }
        let record = |answer: &str| -> SqlValue {
            match own {
                Some(own) => record_letter(r.dlq_last.as_deref(), answer, own).into(),
                None => SqlValue::Null,
            }
        };
        let held = letter.is_some() && r.lease_id.as_deref() == letter;
        // A letter without a lease that does not hold the live lease of a finalize sent
        // without one (a message id): it may be that holder's own, under a new id.
        let maybe_holder = req.lease.is_none()
            && !held
            && r.live_lease(now)
            && r.lease_id.as_deref().is_some_and(message_id_lease);
        let gives_copy_up = names_copy || maybe_holder;
        // The request's waiting copy died, or the finalize that sent it (its send may have
        // failed), or maybe the holder: that copy may never come back, so the record goes, and
        // the next busy finalize (this letter's retry, for one) sends a copy again.
        if gives_copy_up {
            self.exec(
                "UPDATE requests SET copy_lease = NULL WHERE id = ?",
                &[req.rid.as_str().into()],
            )?;
        }
        // It handed the request over to a continuation that has not started: nobody
        // dispatches, and that continuation may be queued with the minted lease (closing the
        // request would drop it) or may never have been sent. The minted lease is released and
        // the letter gets one more try, not counted: the retry or the continuation, whichever
        // plans first, resumes the request. A handover needs a posted job or a stall, so this
        // comes back a bounded number of times.
        if !held && letter.is_some_and(|id| r.may_take_back(id)) {
            self.exec(
                "UPDATE requests SET lease_id = NULL, lease_until = 0, lease_prev = NULL, dlq_last = COALESCE(?, dlq_last) WHERE id = ?",
                &[record(LETTER_RELEASED), req.rid.as_str().into()],
            )?;
            return self.retry_letter();
        }
        if held {
            // Released at once: the retry plans without waiting for the lease to expire.
            self.release_lease(&req.rid)?;
        } else if r.live_lease(now) {
            // Another id holds a live lease. A running holder finishes the request: closing it
            // would refuse that finalize's commits and lose its summary. A dead one (its letter
            // unmatched) leaves the request to this retry, which waits behind the lease and
            // takes over once it expires, or to the waiting copy, which does the same when it
            // covers a retry. Either way the letter is not counted.
            self.exec(
                "UPDATE requests SET dlq_last = COALESCE(?, dlq_last) WHERE id = ?",
                &[record(LETTER_SPARED), req.rid.as_str().into()],
            )?;
            return spared_try(&r, gives_copy_up);
        }
        if r.dlq_finalizes == 0 {
            self.exec(
                "UPDATE requests SET dlq_finalizes = dlq_finalizes + 1, dlq_last = COALESCE(?, dlq_last) WHERE id = ?",
                &[record(LETTER_RETRY), req.rid.as_str().into()],
            )?;
            return self.retry_letter();
        }
        self.close(&req.rid, now)?;
        self.exec(
            "UPDATE requests SET dlq_last = COALESCE(?, dlq_last) WHERE id = ?",
            &[record(LETTER_GAVE_UP), req.rid.as_str().into()],
        )?;
        Ok(gave_up)
    }

    /// A dead timer (F10). Its stage still has to happen: a dead summary timer schedules no
    /// hard stop, and a dead hard stop abandons nothing, so a request whose source message got
    /// lost would collect until the 48 h GC. The timer's interim lease (`timer:{own_id}`, when
    /// the dead letter kept its message id) is released, then the stage runs without the
    /// interim message: `schedule_hard` for a post still collecting at the summary stage, else
    /// the timer's own action (abandon at the hard stop, finalize).
    fn dlq_timer(&self, req: &DlqRequest, now: i64) -> R<DlqResponse> {
        let none = DlqResponse {
            action: "none".to_string(),
            ..DlqResponse::default()
        };
        let Some(stage) = req.stage else {
            return Ok(none);
        };
        let Some(mut r) = self.request(&req.rid)?.filter(|r| !r.closed()) else {
            return Ok(none);
        };
        if let Some(own) = &req.own_id {
            if r.lease_id.as_deref() == Some(format!("timer:{own}").as_str()) {
                self.release_lease(&req.rid)?;
                r.lease_id = None;
                r.lease_until = 0;
            }
        }
        Ok(
            match self.timer_stage(&req.rid, r, stage, None, now, req.jobs_max)? {
                TimerResponse::Finalize { abandoned } => DlqResponse {
                    action: "finalize".to_string(),
                    abandoned,
                    ..DlqResponse::default()
                },
                TimerResponse::ScheduleHard { hard_at } => DlqResponse {
                    action: "schedule_hard".to_string(),
                    hard_at: Some(hard_at),
                    ..DlqResponse::default()
                },
                TimerResponse::None | TimerResponse::Interim { .. } => none,
            },
        )
    }

    fn channel_put(&self, req: &ChannelPut, now: i64) -> R<()> {
        self.exec(
            "INSERT INTO channels(guild_id, team, channel_id, name, verified_ms) VALUES (?, ?, ?, ?, ?) ON CONFLICT(guild_id, team) DO UPDATE SET channel_id = excluded.channel_id, name = excluded.name, verified_ms = excluded.verified_ms",
            &[
                req.guild_id.as_str().into(),
                req.team.as_str().into(),
                req.channel_id.as_str().into(),
                req.name.as_str().into(),
                now.into(),
            ],
        )?;
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // History (design 9.4)
    // -----------------------------------------------------------------------------------------

    fn history_import(&self, text_in: &str, now: i64) -> R<ImportResult> {
        let lines: Vec<&str> = history::history_lines(text_in).collect();
        if lines.len() > MAX_IMPORT_LINES {
            return Err(Fail::Bad(format!(
                "at most {MAX_IMPORT_LINES} lines per call"
            )));
        }
        let mut unique: Vec<&str> = Vec::with_capacity(lines.len());
        for l in &lines {
            if !unique.contains(l) {
                unique.push(l);
            }
        }
        let mut to_write: Vec<&str> = Vec::with_capacity(unique.len());
        for batch in unique.chunks(IMPORT_BATCH * 2) {
            let params: Vec<SqlValue> = batch.iter().map(|k| (*k).into()).collect();
            let posted: Vec<String> = self
                .exec(
                    &format!(
                        "SELECT key FROM history WHERE state = 1 AND key IN ({})",
                        placeholders(batch.len())
                    ),
                    &params,
                )?
                .iter()
                .map(|r| text(r.first()))
                .collect();
            to_write.extend(batch.iter().filter(|k| !posted.iter().any(|p| p == *k)));
        }
        for batch in to_write.chunks(IMPORT_BATCH) {
            let mut params = Vec::with_capacity(batch.len() * 2);
            for k in batch {
                params.push((*k).into());
                params.push(now.into());
            }
            let values = vec!["(?, 1, NULL, ?)"; batch.len()].join(", ");
            self.exec(
                &format!("INSERT INTO history(key, state, owner, created_ms) VALUES {values} ON CONFLICT(key) DO UPDATE SET state = 1, owner = NULL"),
                &params,
            )?;
        }
        Ok(ImportResult {
            received: u32::try_from(lines.len()).unwrap_or(u32::MAX),
            unique: u32::try_from(unique.len()).unwrap_or(u32::MAX),
            upserted: u32::try_from(to_write.len()).unwrap_or(u32::MAX),
        })
    }

    fn history_export(&self) -> R<String> {
        let rows = self.exec(
            "SELECT key FROM history WHERE state = 1 ORDER BY created_ms, key",
            &[],
        )?;
        let mut out = String::new();
        for r in rows {
            out.push_str(&text(r.first()));
            out.push('\n');
        }
        Ok(out)
    }

    fn history_count(&self) -> R<HistoryCount> {
        let mut count = HistoryCount::default();
        for r in self.exec("SELECT state, COUNT(*) FROM history GROUP BY state", &[])? {
            let n = u64::try_from(int(r.get(1))).unwrap_or(0);
            match int(r.first()) {
                1 => count.posted = n,
                _ => count.reserved += n,
            }
        }
        Ok(count)
    }

    fn history_delete(&self, key: &str) -> R<Deleted> {
        let existed = self
            .one("SELECT 1 FROM history WHERE key = ?", &[key.into()])?
            .is_some();
        if existed {
            self.exec("DELETE FROM history WHERE key = ?", &[key.into()])?;
        }
        Ok(Deleted { deleted: existed })
    }

    fn request_counts(&self, now: i64) -> R<RequestCounts> {
        let mut counts = RequestCounts::default();
        for r in self.exec(
            "SELECT state, COUNT(*) FROM requests WHERE state != 'closed' GROUP BY state",
            &[],
        )? {
            let n = u64::try_from(int(r.get(1))).unwrap_or(0);
            match text(r.first()).as_str() {
                "collecting" => counts.collecting = n,
                "ready" => counts.ready = n,
                "dispatching" => counts.dispatching = n,
                _ => {}
            }
        }
        counts.closed_24h = self
            .one(
                "SELECT COUNT(*) FROM requests WHERE state = 'closed' AND closed_ms > ?",
                &[(now - 86_400_000).into()],
            )?
            .map(|r| u64::try_from(int(r.first())).unwrap_or(0))
            .unwrap_or(0);
        Ok(counts)
    }

    fn probe(&self, rid: &str) -> R<Option<String>> {
        let Some(r) = self.request(rid)? else {
            return Ok(None);
        };
        #[derive(Serialize)]
        struct ProbeSource {
            idx: i64,
            url: String,
            kind: String,
            status: String,
            fetch_starts: i64,
            parse_starts: i64,
            issues: Box<RawValue>,
            retryable: bool,
            job_count: i64,
            jobs: Option<Box<RawValue>>,
        }
        #[derive(Serialize)]
        struct ProbePage {
            idx: i64,
            record: Box<RawValue>,
        }
        #[derive(Serialize)]
        struct ProbeView {
            id: String,
            kind: &'static str,
            state: String,
            created_ms: i64,
            sources_total: i64,
            sources_ended: i64,
            jobs_found: i64,
            jobs_total: i64,
            sources: Vec<ProbeSource>,
            pages: Vec<ProbePage>,
        }
        let sources = self
            .exec(
                "SELECT idx, url, kind, status, fetch_starts, parse_starts, issues, retryable, job_count, jobs FROM sources WHERE request_id = ? ORDER BY idx",
                &[rid.into()],
            )?
            .into_iter()
            .map(|row| ProbeSource {
                idx: int(row.first()),
                url: text(row.get(1)),
                kind: text(row.get(2)),
                status: text(row.get(3)),
                fetch_starts: int(row.get(4)),
                parse_starts: int(row.get(5)),
                issues: raw_json(&text(row.get(6)), "[]"),
                retryable: int(row.get(7)) != 0,
                job_count: int(row.get(8)),
                jobs: opt_text(row.get(9)).map(|j| raw_json(&j, "[]")),
            })
            .collect();
        let pages = self
            .exec(
                "SELECT idx, body FROM pages WHERE request_id = ? ORDER BY idx",
                &[rid.into()],
            )?
            .into_iter()
            .map(|row| {
                let mut it = row.into_iter();
                let idx = it.next().and_then(|v| v.as_i64()).unwrap_or(0);
                let body = it
                    .next()
                    .and_then(SqlValue::into_string)
                    .unwrap_or_else(|| "null".to_string());
                ProbePage {
                    idx,
                    record: raw_json(&body, "null"),
                }
            })
            .collect();
        let view = ProbeView {
            id: rid.to_string(),
            kind: r.kind.as_str(),
            state: r.state,
            created_ms: r.created_ms,
            sources_total: r.sources_total,
            sources_ended: r.sources_ended,
            jobs_found: r.jobs_found,
            jobs_total: r.jobs_total,
            sources,
            pages,
        };
        serde_json::to_string(&view)
            .map(Some)
            .map_err(|e| Fail::Bad(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dead_letter_answers_are_found_by_id_and_bounded() {
        let mut last = Some(record_letter(None, LETTER_RETRY, "m0"));
        for n in 1..12 {
            last = Some(record_letter(
                last.as_deref(),
                LETTER_SPARED,
                &format!("m{n}"),
            ));
        }
        let kept = last.unwrap_or_default();
        assert_eq!(kept.lines().count(), DLQ_LETTERS_KEPT + 1);
        // The counted answer stays; the oldest spared ones went.
        assert_eq!(kept.lines().next(), Some("retry m0"));
        assert_eq!(kept.lines().nth(1), Some("spared m4"));
        assert_eq!(recorded_letter(Some(&kept), "m0"), Some(LETTER_RETRY));
        assert_eq!(recorded_letter(Some(&kept), "m11"), Some(LETTER_SPARED));
        assert_eq!(recorded_letter(Some(&kept), "m3"), None);
        assert_eq!(recorded_letter(None, "m3"), None);
        let closed = record_letter(Some(&kept), LETTER_GAVE_UP, "m12");
        assert_eq!(closed.lines().next(), Some("retry m0"));
        assert_eq!(closed.lines().nth(1), Some("spared m4"));
        assert_eq!(closed.lines().last(), Some("gave_up m12"));
        // However many counted answers pile up, none is dropped: the uncounted ones go.
        let mut last = None;
        for n in 0..40 {
            let answer = if n % 4 == 0 {
                LETTER_RETRY
            } else {
                LETTER_SPARED
            };
            last = Some(record_letter(last.as_deref(), answer, &format!("c{n}")));
        }
        let kept = last.unwrap_or_default();
        assert_eq!(kept.lines().filter(|l| counted_letter(l)).count(), 10);
        assert_eq!(kept.lines().filter(|l| !counted_letter(l)).count(), 8);
        assert_eq!(recorded_letter(Some(&kept), "c0"), Some(LETTER_RETRY));
        assert_eq!(recorded_letter(Some(&kept), "c1"), None);
        assert_eq!(recorded_letter(Some(&kept), "c39"), Some(LETTER_SPARED));
        // A one-line value reads the same, and the latest answer to a letter wins.
        assert_eq!(recorded_letter(Some("retry m1"), "m1"), Some(LETTER_RETRY));
        let again = record_letter(Some("retry m1"), LETTER_GAVE_UP, "m1");
        assert_eq!(again, "retry m1\ngave_up m1");
        assert_eq!(recorded_letter(Some(&again), "m1"), Some(LETTER_GAVE_UP));
        assert_eq!(record_letter(Some(""), LETTER_SPARED, "a b"), "spared a b");
        assert_eq!(
            recorded_letter(Some("spared a b"), "a b"),
            Some(LETTER_SPARED)
        );
    }
}
