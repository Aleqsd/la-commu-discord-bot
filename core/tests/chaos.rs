//! Chaos simulation: queue invocations interleaved on the virtual clock (up to `parallel` at
//! once), random Store latency, Store and Queue failures before and after their effect, SQL
//! failures in the middle of a route (rolled back like `transactionSync`), killed invocations and
//! lost acks, Discord 5xx and 429s, storms and runs of long 429s, dead letters with new message
//! ids (or some of them), lost source messages, crashing timer deliveries, finalize deliveries
//! dying right after `/plan` or right after a channel post (killed, or the commit of the posted
//! job failing before it applies), lost `/v1/step` and `/v1/dlq` answers, Store outages of
//! 30-150 s, persistent or intermittent long 429s (`retry_after` of seconds to 12 minutes) with
//! more finalizes of the request arriving (as timers, duplicates and the DLQ send them), busy
//! copies whose sends report an error after they went out, holders killed after their `/plan`,
//! a ladder of rising send, ack and plan-answer faults up to most deliveries failing (its top
//! rung also with every admission spared, so that every request dispatches under it), a Queues
//! backlog delivering every message up to 2 or 5 minutes late, runs that straddle midnight UTC,
//! and dead letters dropped once their DLQ deliveries ran out. Two `post` requests with the
//! same reference race each other: 1-4 pages on two hosts and maybe a
//! poster, or one poster with 30-49 jobs whose dispatch hands over to continuations. Admissions
//! can run beside the queue work (their `wait_until` continuation too) and be older than they
//! look (late summary timers).
//!
//! Checks, live while the simulation runs: a job posted while its poster does not hold the
//! Store's lease, a job posted after its outcome was committed, the same nonce posted again while
//! the delivery that posted it runs on or after it committed, a posted job's commit refused, a
//! summary sent without the lease, the DLQ giving a request up while another id holds a live
//! lease, a finalize sent without a lease in reply to a finalize (busy copies and dead-letter
//! retries carry minted leases), a rate-limited give-up although a post of that request went out
//! after its last 429, a step (an abort, a rate-limited give-up) releasing the reservation of a
//! job that a delivery posted, a rate-limited give-up after fewer than `MAX_STALLS` rate-limit
//! windows since the request's last post, more busy copies of a request queued or running at
//! once than the profile's bound (`COPY_CHAINS_MAX`, more under a backlog), more than
//! `DELIVERIES_10_MIN_MAX` finalize deliveries of one request (dead letters included) within 10
//! minutes. After the queues drain: each request closed (an open one has no
//! message left to finish it), or undone at admission after a "not started" card (no post, no
//! PATCH, its rate stamp and budget share released); exactly one rate stamp per admitted member;
//! the budget of each UTC day equal to the sources of the requests admitted that day that exist,
//! no meter below 0; no orphan rows; a summary (or a logged reason not to send one: token
//! expired, `🪦 Gave up`) for every closed request, listing only jobs it posted and accounting for
//! each job it posted (listed, reported failed by name, or one per poison line); a job posted by
//! one request at most; the history holding every job posted for certain; no continuation's lease
//! holding a request more than 150 s with no message carrying it, when dead letters keep their
//! ids; no request without progress (a plan, a step, a dead letter answered, a close, while it is
//! open) for more than 270 s outside Store outages (or 90 s past the longest scripted
//! `retry_after`, which a continuation waits out), plus the delivery lateness of a backlog
//! profile; no more than `MAX_STALLS` rate-limit windows
//! of one request without a post (a rate-limit livelock: the stall count lost between finalizes,
//! or restarted without a post); a persistently rate-limited request closed within
//! (`MAX_STALLS` + 2) × (the longest `retry_after` + 240 s) + 15 min of its first 429; the
//! simulation over within 8 hours and 40,000 deliveries.
//!
//! Accepted and counted, not flagged (docs/operations.md, "Known residuals"): a job that a
//! delivery posted and could not commit, then skipped as poison after two crashed deliveries (or
//! whose request the DLQ gave up), keeps its reservation 15 minutes only, so another request
//! finalized later can post it again; a request left open, or given up without its log line, by
//! a dead letter dropped after its DLQ deliveries ran out; a request left collecting after its
//! five admission undos all failed (`🚫 Could not release the admission`).
//!
//! The sweep is deterministic (seeded). `chaos_sweep` runs a few seeds per profile in a few
//! seconds; `CHAOS_SEEDS=n` sets the count, `CHAOS_FROM=n` skips the first n seeds of each
//! profile, `CHAOS_ONLY=name,name` picks profiles, `CHAOS_STATS` prints every run, and
//! `cargo test --release -p la-commu-core --test chaos -- --ignored` runs the long sweep (300 per
//! profile). `chaos_pinned_seeds` replays the seeds that found defects. `CHAOS_STATS` lines also
//! count the DLQ give-ups (`dlq_giveups`), those after the cursor moved since the dead letter that
//! started the request's count (`after_progress`), the jobs they left unposted (`jobs_left`),
//! the most rate-limited handovers of one request at one job (`stall_run`), the most rate-limit
//! windows of one request without a post (`windows_max`), the rate-limited give-ups
//! (`rl_giveups`), the longest time from a request's first 429 to its close (`rl_close_max`),
//! the deliveries of busy copies of each request (`copy_dlv`), the most copies of one request
//! queued or running at once (`copies_max`), the most finalize deliveries of one request in the
//! run and within 10 minutes (`req_dlv_max`, `dlv10_max`), and the requests left open by a
//! dropped dead letter (`open_dropped`; the others in `exhausted` were given up without their
//! log line).
//! `CHAOS_PROFILE=name CHAOS_SEED=n cargo test -p la-commu-core --test chaos chaos_one --
//! --nocapture` replays one run with its log (`CHAOS_TRACE` adds every Store call). From the
//! repository root `-p la-commu-core` is needed: the root manifest is a package, so only its own
//! crate's tests are run by default.

mod common;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll};

use common::world::*;
use la_commu_core::config::Config;
use la_commu_core::flow::{
    self, admission, ConsumerQueue, Ctx, Disposition, IsolateState, MessageMeta, Runtime,
};
use la_commu_core::io::*;
use la_commu_core::queue_msg::Message;
use la_commu_core::snowflake::{self, DISCORD_EPOCH_MS};
use la_commu_core::store::Store;
use la_commu_core::store_api::{
    DlqRequest, DlqResponse, DoneKind, PlanRequest, StepRequest, StepResponse,
};
use serde_json::{json, Value};

/// A xorshift generator (deterministic per seed).
#[derive(Clone)]
struct Rng(Rc<Cell<u64>>);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(Rc::new(Cell::new(
            seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
        )))
    }

    fn next(&self) -> u64 {
        let mut x = self.0.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0.set(x);
        x
    }

    fn below(&self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }

    fn chance(&self, p: f64) -> bool {
        (self.next() % 1_000_000) as f64 / 1_000_000.0 < p
    }
}

/// The faults of one profile (probabilities per call, latencies in ms).
#[derive(Clone, Copy)]
struct Knobs {
    store_before: f64,
    store_after: f64,
    store_latency: u64,
    queue_before: f64,
    queue_after: f64,
    kill: f64,
    lost_ack: f64,
    parallel: usize,
    discord_faults: bool,
    slow: bool,
    /// A Store route fails at one of its first 8 statements (rolled back).
    mid_route: f64,
    /// Dead letters reach the DLQ with a new message id (Queues may not keep it).
    dlq_new_id: bool,
    /// The admissions and their `wait_until` continuations run beside the queue work.
    concurrent: bool,
    /// The interactions were created this long before they arrive.
    age_ms: u64,
    /// One poster with 30-49 jobs: the dispatch hands over to continuations.
    many_jobs: bool,
    /// A source message is lost at its send.
    drop_source: f64,
    /// A timer delivery crashes before doing anything.
    timer_fail: f64,
    /// A continuation's send reports an error although the message went out.
    cont_after: f64,
    /// A finalize delivery dies right after its `/plan` applied (its answer is lost), so a
    /// holder can be dead-lettered while its lease is live.
    plan_lost: f64,
    /// Retries of a dead letter (`max_retries` of `lacommu-dlq` in `wrangler.jsonc`: 2). A dead
    /// letter whose deliveries all fail is dropped, as Queues drops it.
    dlq_max: u32,
    /// Chance per run of a storm of 5-9 long 429s (11-31 s) on the channel posts, after a few
    /// that succeed: the dispatch stalls until it gives up.
    rl_storm: f64,
    /// Runs of long 429s (12.5 s) between successes on the channel posts, in place of the
    /// `discord_faults` script.
    long_429: bool,
    /// Chance per run of 1-3 Store outages of 30-150 s, in which every Store call fails.
    outage: f64,
    /// In an outage the calls apply, and only their answers are lost.
    outage_after: bool,
    /// Lost answers of `/v1/dlq` (after it applied).
    dlq_lost: f64,
    /// Lost answers of `/v1/step` (after it applied).
    step_lost: f64,
    /// After a successful channel post, the delivery is killed at its next await.
    kill_after_post: f64,
    /// After a successful channel post, the delivery's next `/v1/step` (the commit of the posted
    /// job) fails before it applies.
    commit_fail_after_post: f64,
    /// Chance per run of persistent 429s on the channel posts, after a few that succeed: every
    /// `retry_after` outlasts the 180 s lease and stays under twice it, so a continuation lands
    /// while another finalize's fresh lease holds the request.
    rl_persist: f64,
    /// Chance per request of one more finalize, sent without a lease (as a timer, a duplicate or
    /// the DLQ sends one), 30 s after the request's first handover.
    second_finalize: f64,
    /// The `retry_after` range of the persistent and intermittent 429s, in seconds (both ends
    /// included).
    persist_lo: u64,
    persist_hi: u64,
    /// Chance per run of intermittent long 429s after a few successes: each channel post gets a
    /// 429 (`retry_after` in the range above) with probability `intermittent_p`, else a 200.
    rl_intermittent: f64,
    intermittent_p: f64,
    /// Up to this many more finalizes per request, sent without a lease (as timers, duplicates
    /// or the DLQ send them), spread over `extra_spread_ms` after the request's first handover.
    extra_finalizes: u64,
    extra_spread_ms: u64,
    /// Each dead letter keeps its message id or gets a new one, at random.
    dlq_mixed: bool,
    /// The virtual clock starts this long after `START_MS` (noon UTC), for runs that straddle
    /// midnight.
    start_shift_ms: u64,
    /// A busy copy's send reports an error although the message went out (the round-2.5 chaos
    /// verifier's knob; drawn after `cont_after`, before `queue_after`).
    copy_after: f64,
    /// Per await, a delivery whose `/plan` answered `ok` dies (the round-2.5 chaos verifier's
    /// knob: holders dying while copies wait).
    kill_holder: f64,
    /// The admissions (and their `wait_until` continuations) meet no Store or Queue fault, so
    /// every request reaches its dispatch however heavy the other faults are.
    safe_admission: bool,
    /// Every message a delivery sends (and an admission, unless `safe_admission`) is delivered
    /// up to this long after its delay: a Queues backlog, in which a waiting copy can come back
    /// past its grace (the round-2.6 chaos verifier's knob, drawn right after the send).
    deliver_late_ms: u64,
    /// The most busy copies of one request queued or running at once that a run accepts
    /// (`COPY_CHAINS_MAX` unless the profile says more).
    copy_bound: usize,
}

const fn base(parallel: usize, store_latency: u64) -> Knobs {
    Knobs {
        store_before: 0.0,
        store_after: 0.0,
        store_latency,
        queue_before: 0.0,
        queue_after: 0.0,
        kill: 0.0,
        lost_ack: 0.0,
        parallel,
        discord_faults: false,
        slow: false,
        mid_route: 0.0,
        dlq_new_id: false,
        concurrent: false,
        age_ms: 0,
        many_jobs: false,
        drop_source: 0.0,
        timer_fail: 0.0,
        cont_after: 0.0,
        plan_lost: 0.0,
        dlq_max: 2,
        rl_storm: 0.0,
        long_429: false,
        outage: 0.0,
        outage_after: false,
        dlq_lost: 0.0,
        step_lost: 0.0,
        kill_after_post: 0.0,
        commit_fail_after_post: 0.0,
        rl_persist: 0.0,
        second_finalize: 0.0,
        persist_lo: 181,
        persist_hi: 358,
        rl_intermittent: 0.0,
        intermittent_p: 0.7,
        extra_finalizes: 0,
        extra_spread_ms: 0,
        dlq_mixed: false,
        start_shift_ms: 0,
        copy_after: 0.0,
        kill_holder: 0.0,
        safe_admission: false,
        deliver_late_ms: 0,
        copy_bound: COPY_CHAINS_MAX,
    }
}

thread_local! {
    /// `start_shift_ms` of the run in progress.
    static SHIFT: Cell<u64> = const { Cell::new(0) };
}

/// The start of the virtual clock of the run in progress.
fn t0() -> u64 {
    START_MS + SHIFT.with(|s| s.get())
}

const EVERYTHING: Knobs = Knobs {
    store_before: 0.03,
    store_after: 0.03,
    queue_before: 0.03,
    queue_after: 0.03,
    kill: 0.005,
    lost_ack: 0.03,
    discord_faults: true,
    ..base(6, 800)
};

/// The profiles: name, faults, first seed, seeds in the default sweep (the handover profiles
/// post up to 49 jobs per request, so they run fewer).
static PROFILES: [(&str, Knobs, u64, u64); 55] = [
    ("calm", base(4, 300), 0, 30),
    (
        "store-faults",
        Knobs {
            store_before: 0.05,
            store_after: 0.05,
            ..base(4, 500)
        },
        1_000,
        30,
    ),
    (
        "queue-faults",
        Knobs {
            queue_before: 0.08,
            queue_after: 0.08,
            lost_ack: 0.05,
            ..base(4, 500)
        },
        2_000,
        30,
    ),
    (
        "kills",
        Knobs {
            kill: 0.01,
            ..base(4, 500)
        },
        3_000,
        30,
    ),
    ("everything", EVERYTHING, 4_000, 30),
    (
        "discord",
        Knobs {
            discord_faults: true,
            ..base(4, 300)
        },
        5_000,
        30,
    ),
    (
        "slow",
        Knobs {
            store_before: 0.01,
            store_after: 0.01,
            queue_before: 0.01,
            queue_after: 0.01,
            kill: 0.002,
            lost_ack: 0.01,
            discord_faults: true,
            slow: true,
            ..base(4, 300)
        },
        6_000,
        30,
    ),
    (
        "discord+lost-ack",
        Knobs {
            lost_ack: 0.10,
            discord_faults: true,
            ..base(4, 300)
        },
        7_000,
        30,
    ),
    (
        "discord+kills",
        Knobs {
            kill: 0.02,
            discord_faults: true,
            ..base(4, 300)
        },
        8_000,
        30,
    ),
    (
        "discord+queue-after",
        Knobs {
            queue_after: 0.10,
            discord_faults: true,
            ..base(4, 300)
        },
        9_000,
        30,
    ),
    (
        "handover",
        Knobs {
            store_after: 0.03,
            queue_before: 0.05,
            queue_after: 0.15,
            lost_ack: 0.05,
            many_jobs: true,
            ..base(4, 300)
        },
        10_000,
        8,
    ),
    (
        "handover+race",
        Knobs {
            cont_after: 0.5,
            discord_faults: true,
            many_jobs: true,
            ..base(6, 800)
        },
        11_000,
        8,
    ),
    (
        "handover+deaths",
        Knobs {
            mid_route: 0.03,
            concurrent: true,
            many_jobs: true,
            ..EVERYTHING
        },
        12_000,
        8,
    ),
    (
        "concurrent",
        Knobs {
            store_after: 0.05,
            queue_before: 0.05,
            queue_after: 0.10,
            lost_ack: 0.05,
            discord_faults: true,
            concurrent: true,
            ..base(6, 800)
        },
        13_000,
        20,
    ),
    (
        "deadline",
        Knobs {
            store_before: 0.03,
            store_after: 0.05,
            queue_before: 0.03,
            queue_after: 0.05,
            concurrent: true,
            ..base(4, 1_500)
        },
        14_000,
        20,
    ),
    (
        "late+new-ids",
        Knobs {
            kill: 0.02,
            lost_ack: 0.05,
            queue_after: 0.05,
            discord_faults: true,
            concurrent: true,
            dlq_new_id: true,
            age_ms: 12 * 60_000,
            ..base(6, 800)
        },
        15_000,
        20,
    ),
    (
        "safety-nets",
        Knobs {
            store_before: 0.02,
            store_after: 0.02,
            kill: 0.005,
            drop_source: 0.05,
            timer_fail: 0.6,
            concurrent: true,
            ..base(4, 300)
        },
        16_000,
        20,
    ),
    (
        "everything+",
        Knobs {
            mid_route: 0.03,
            concurrent: true,
            dlq_new_id: true,
            ..EVERYTHING
        },
        17_000,
        20,
    ),
    (
        // Handovers under heavy faults: nearly every continuation's send reports an error, so
        // senders die beside their queued continuations, and requests get several dead letters.
        "handover+heavy",
        Knobs {
            store_before: 0.15,
            store_after: 0.05,
            queue_after: 0.2,
            kill: 0.03,
            cont_after: 0.9,
            discord_faults: true,
            many_jobs: true,
            ..base(6, 1_500)
        },
        40_000,
        8,
    ),
    (
        // Holders die while their lease is live, and their dead letters come with new ids:
        // four or more dead finalize letters per request, and retries whose sends fail. The DLQ
        // deliveries do not run out here (`dlq_max`), so every open request at the end is one
        // the Store left without a retry.
        "new-ids+deaths",
        Knobs {
            store_before: 0.08,
            store_after: 0.03,
            queue_before: 0.15,
            queue_after: 0.03,
            cont_after: 0.2,
            lost_ack: 0.05,
            kill: 0.01,
            plan_lost: 0.45,
            concurrent: true,
            many_jobs: true,
            dlq_new_id: true,
            dlq_max: 6,
            ..base(6, 500)
        },
        18_000,
        8,
    ),
    (
        // A large dispatch whose commits get lost (Store failures before the step applies,
        // kills) between runs of long 429s: deliveries die past their plan cursor, then the
        // re-posts stall until the dispatch gives up.
        "giveup-hunt",
        Knobs {
            store_before: 0.06,
            kill: 0.01,
            discord_faults: true,
            long_429: true,
            many_jobs: true,
            ..base(4, 300)
        },
        70_000,
        8,
    ),
    (
        "giveup-hunt-small",
        Knobs {
            store_before: 0.06,
            kill: 0.01,
            discord_faults: true,
            long_429: true,
            ..base(4, 300)
        },
        90_000,
        30,
    ),
    (
        // 429 storms (5-9 long 429s in a row) with kills and Store faults.
        "rl-storm",
        Knobs {
            rl_storm: 0.8,
            store_before: 0.03,
            store_after: 0.05,
            lost_ack: 0.03,
            kill: 0.02,
            discord_faults: true,
            concurrent: true,
            ..base(4, 500)
        },
        160_000,
        20,
    ),
    (
        "rl-storm+new-ids",
        Knobs {
            rl_storm: 0.8,
            store_after: 0.05,
            step_lost: 0.05,
            kill: 0.03,
            plan_lost: 0.1,
            cont_after: 0.3,
            lost_ack: 0.03,
            concurrent: true,
            many_jobs: true,
            dlq_new_id: true,
            ..base(6, 500)
        },
        180_000,
        8,
    ),
    (
        // Heavy faults with dead letters under new ids: busy copies fork (sends that report an
        // error after they went out) and die under a live holder.
        "heavy-lost+new-ids",
        Knobs {
            store_before: 0.10,
            store_after: 0.12,
            queue_before: 0.05,
            queue_after: 0.2,
            kill: 0.03,
            lost_ack: 0.05,
            cont_after: 0.9,
            mid_route: 0.03,
            discord_faults: true,
            concurrent: true,
            many_jobs: true,
            dlq_new_id: true,
            ..base(6, 1_500)
        },
        110_000,
        8,
    ),
    (
        // Store outages (every call fails for 30-150 s, 1-3 times).
        "outage",
        Knobs {
            outage: 0.9,
            store_after: 0.03,
            queue_after: 0.05,
            lost_ack: 0.03,
            kill: 0.005,
            cont_after: 0.3,
            discord_faults: true,
            concurrent: true,
            many_jobs: true,
            ..base(6, 500)
        },
        120_000,
        8,
    ),
    (
        // Store outages in which the calls apply and their answers are lost.
        "outage-lost",
        Knobs {
            outage: 0.9,
            outage_after: true,
            store_after: 0.03,
            queue_after: 0.05,
            lost_ack: 0.03,
            kill: 0.005,
            cont_after: 0.3,
            discord_faults: true,
            concurrent: true,
            many_jobs: true,
            ..base(6, 500)
        },
        140_000,
        8,
    ),
    (
        // Lost `/v1/dlq` answers (each dead letter is delivered again) under new ids.
        "dlq-lost+new-ids",
        Knobs {
            plan_lost: 0.25,
            dlq_lost: 0.5,
            queue_before: 0.1,
            lost_ack: 0.05,
            cont_after: 0.3,
            many_jobs: true,
            concurrent: true,
            dlq_new_id: true,
            dlq_max: 4,
            ..base(6, 500)
        },
        200_000,
        8,
    ),
    (
        "everything-max",
        Knobs {
            store_before: 0.04,
            store_after: 0.04,
            queue_before: 0.04,
            queue_after: 0.04,
            kill: 0.01,
            lost_ack: 0.04,
            discord_faults: true,
            mid_route: 0.05,
            concurrent: true,
            dlq_new_id: true,
            many_jobs: true,
            cont_after: 0.5,
            plan_lost: 0.1,
            outage: 0.3,
            rl_storm: 0.3,
            dlq_lost: 0.2,
            step_lost: 0.03,
            ..base(6, 800)
        },
        240_000,
        8,
    ),
    (
        // The round-2 chaos verifier's 429 storms in large dispatches with kept message ids:
        // senders take their lease back from stall continuations, then post.
        "v-rl-storm-bulk",
        Knobs {
            rl_storm: 0.8,
            store_after: 0.05,
            step_lost: 0.05,
            kill: 0.02,
            cont_after: 0.3,
            lost_ack: 0.03,
            concurrent: true,
            many_jobs: true,
            ..base(6, 500)
        },
        170_000,
        8,
    ),
    (
        // The round-3 chaos verifier's profiles: deliveries killed right after a post, or whose
        // commit of the posted job fails, beside long 429s, storms and outages.
        "r3-died-hunt",
        Knobs {
            store_before: 0.03,
            store_after: 0.03,
            step_lost: 0.04,
            lost_ack: 0.03,
            kill: 0.01,
            kill_after_post: 0.12,
            commit_fail_after_post: 0.08,
            discord_faults: true,
            long_429: true,
            many_jobs: true,
            ..base(4, 300)
        },
        300_000,
        8,
    ),
    (
        "r3-died-storm+new-ids",
        Knobs {
            rl_storm: 0.9,
            kill: 0.01,
            kill_after_post: 0.10,
            commit_fail_after_post: 0.08,
            plan_lost: 0.1,
            cont_after: 0.5,
            queue_after: 0.1,
            lost_ack: 0.05,
            step_lost: 0.05,
            dlq_lost: 0.3,
            concurrent: true,
            many_jobs: true,
            dlq_new_id: true,
            dlq_max: 6,
            ..base(6, 500)
        },
        320_000,
        8,
    ),
    (
        "r3-outage+new-ids",
        Knobs {
            outage: 1.0,
            plan_lost: 0.15,
            dlq_lost: 0.2,
            rl_storm: 0.4,
            cont_after: 0.4,
            kill: 0.01,
            kill_after_post: 0.05,
            lost_ack: 0.03,
            store_after: 0.03,
            discord_faults: true,
            concurrent: true,
            many_jobs: true,
            dlq_new_id: true,
            dlq_max: 8,
            ..base(6, 500)
        },
        390_000,
        8,
    ),
    (
        // Persistent 429s longer than the lease and a second finalize per request: each
        // continuation lands under another finalize's lease and a busy copy takes over, so the
        // request gives up only if every finalize shares the stall count.
        "rl-persist",
        Knobs {
            rl_persist: 1.0,
            second_finalize: 0.7,
            store_after: 0.03,
            lost_ack: 0.03,
            kill: 0.005,
            concurrent: true,
            ..base(4, 300)
        },
        500_000,
        8,
    ),
    (
        "rl-persist+bulk",
        Knobs {
            rl_persist: 1.0,
            second_finalize: 0.5,
            step_lost: 0.05,
            kill: 0.01,
            kill_after_post: 0.05,
            cont_after: 0.3,
            plan_lost: 0.05,
            lost_ack: 0.03,
            concurrent: true,
            many_jobs: true,
            dlq_new_id: true,
            ..base(6, 500)
        },
        520_000,
        8,
    ),
    (
        // The round-3 chaos verifier's fork profile: nearly every continuation's send and a
        // third of the other sends report an error after the message went out, a tenth of the
        // acks are lost, a fifth of the finalizes die right after `/plan`, with new dead-letter
        // ids. Busy finalizes are delivered again and again while a holder lives.
        "r3-fork+new-ids",
        Knobs {
            store_before: 0.05,
            store_after: 0.10,
            queue_after: 0.3,
            lost_ack: 0.10,
            kill: 0.02,
            plan_lost: 0.2,
            cont_after: 0.9,
            mid_route: 0.05,
            dlq_lost: 0.3,
            step_lost: 0.05,
            discord_faults: true,
            concurrent: true,
            many_jobs: true,
            dlq_new_id: true,
            dlq_max: 8,
            ..base(8, 1_500)
        },
        330_000,
        8,
    ),
    // The round-4 chaos verifier's profiles: persistent and intermittent 429s of 2-12 minutes
    // with extra finalizes, take-backs, dying holders, mixed dead-letter ids, heavy faults that
    // keep requests open, and a run across midnight.
    (
        // Long 429s between successes (60 % of the posts).
        "x4-intermittent",
        Knobs {
            rl_intermittent: 1.0,
            intermittent_p: 0.6,
            persist_lo: 120,
            persist_hi: 720,
            extra_finalizes: 2,
            extra_spread_ms: 30 * 60_000,
            many_jobs: true,
            cont_after: 0.5,
            lost_ack: 0.05,
            kill_after_post: 0.05,
            commit_fail_after_post: 0.05,
            step_lost: 0.05,
            concurrent: true,
            ..base(6, 500)
        },
        640_000,
        8,
    ),
    (
        // Shorter long 429s (11-60 s) between successes, with nearly every continuation's send
        // reporting an error and many lost acks: take-backs after stalls.
        "x4-intermittent-short",
        Knobs {
            rl_intermittent: 1.0,
            intermittent_p: 0.7,
            persist_lo: 11,
            persist_hi: 60,
            many_jobs: true,
            cont_after: 0.9,
            lost_ack: 0.2,
            kill: 0.01,
            step_lost: 0.05,
            concurrent: true,
            ..base(6, 500)
        },
        650_000,
        8,
    ),
    (
        // 85 % of the posts rate-limited for 2-7 minutes: runs of stalls after progress, with
        // extra finalizes waiting behind the holder.
        "x4-intermittent-high",
        Knobs {
            rl_intermittent: 1.0,
            intermittent_p: 0.85,
            persist_lo: 120,
            persist_hi: 400,
            extra_finalizes: 2,
            extra_spread_ms: 20 * 60_000,
            many_jobs: true,
            cont_after: 0.3,
            lost_ack: 0.05,
            kill: 0.01,
            kill_after_post: 0.05,
            plan_lost: 0.05,
            dlq_mixed: true,
            concurrent: true,
            ..base(6, 500)
        },
        660_000,
        8,
    ),
    (
        // Persistent 429s of 2-12 minutes under heavy faults.
        "x4-persist-any-heavy",
        Knobs {
            rl_persist: 1.0,
            persist_lo: 120,
            persist_hi: 720,
            extra_finalizes: 3,
            extra_spread_ms: 40 * 60_000,
            many_jobs: true,
            store_before: 0.05,
            store_after: 0.05,
            queue_after: 0.1,
            cont_after: 0.5,
            kill: 0.01,
            lost_ack: 0.05,
            mid_route: 0.03,
            step_lost: 0.05,
            dlq_lost: 0.2,
            plan_lost: 0.05,
            dlq_mixed: true,
            concurrent: true,
            ..base(6, 800)
        },
        630_000,
        8,
    ),
    (
        // Persistent 429s with dying holders and dead letters (mixed ids): poison skips under a
        // rate limit.
        "x4-persist-dlq",
        Knobs {
            rl_persist: 1.0,
            persist_lo: 120,
            persist_hi: 720,
            plan_lost: 0.3,
            kill: 0.02,
            dlq_mixed: true,
            dlq_max: 6,
            many_jobs: true,
            extra_finalizes: 2,
            extra_spread_ms: 30 * 60_000,
            store_before: 0.05,
            concurrent: true,
            ..base(6, 500)
        },
        740_000,
        8,
    ),
    (
        // Persistent 429s with take-backs (continuation sends reporting an error after they went
        // out, lost acks and step answers).
        "x4-persist-takeback",
        Knobs {
            rl_persist: 1.0,
            persist_lo: 181,
            persist_hi: 359,
            cont_after: 0.9,
            lost_ack: 0.25,
            step_lost: 0.1,
            store_after: 0.05,
            many_jobs: true,
            extra_finalizes: 1,
            extra_spread_ms: 10 * 60_000,
            concurrent: true,
            ..base(6, 500)
        },
        730_000,
        8,
    ),
    (
        // The heavy-fault profile (busy copies multiplied) with long 429s keeping requests open.
        "x4-heavy-copies",
        Knobs {
            store_before: 0.10,
            store_after: 0.12,
            queue_before: 0.05,
            queue_after: 0.2,
            kill: 0.03,
            lost_ack: 0.05,
            cont_after: 0.9,
            mid_route: 0.03,
            discord_faults: true,
            concurrent: true,
            many_jobs: true,
            dlq_new_id: true,
            rl_intermittent: 1.0,
            intermittent_p: 0.5,
            persist_lo: 30,
            persist_hi: 300,
            extra_finalizes: 2,
            extra_spread_ms: 20 * 60_000,
            ..base(6, 1_500)
        },
        710_000,
        8,
    ),
    (
        "x4-everything",
        Knobs {
            store_before: 0.04,
            store_after: 0.04,
            queue_before: 0.04,
            queue_after: 0.04,
            kill: 0.01,
            lost_ack: 0.04,
            discord_faults: true,
            mid_route: 0.05,
            concurrent: true,
            dlq_mixed: true,
            many_jobs: true,
            cont_after: 0.5,
            plan_lost: 0.1,
            outage: 0.3,
            rl_intermittent: 0.5,
            intermittent_p: 0.6,
            persist_lo: 30,
            persist_hi: 720,
            dlq_lost: 0.2,
            step_lost: 0.03,
            kill_after_post: 0.05,
            commit_fail_after_post: 0.05,
            extra_finalizes: 2,
            extra_spread_ms: 30 * 60_000,
            ..base(6, 800)
        },
        720_000,
        8,
    ),
    (
        // 23:59 UTC, interactions 30 s old: admissions, undos and budget days straddle
        // midnight in large dispatches with long 429s.
        "x4-midnight-bulk",
        Knobs {
            start_shift_ms: 12 * 3_600_000 - 60_000,
            age_ms: 30_000,
            many_jobs: true,
            rl_intermittent: 0.5,
            intermittent_p: 0.5,
            persist_lo: 30,
            persist_hi: 200,
            store_after: 0.05,
            queue_after: 0.05,
            kill: 0.005,
            lost_ack: 0.03,
            concurrent: true,
            ..base(6, 1_500)
        },
        700_000,
        8,
    ),
    // The round-2.5 chaos verifier's profiles (same knobs and first seeds, so its seeds
    // replay): busy copies whose sends report an error after they went out, holders that die
    // while a copy waits, and its fault ladder (rungs 2-4: lost acks, copy and other sends that
    // report an error after they went out, lost plan answers, rising together) under
    // persistent 429s that keep a request open with a live holder. At `9d04f6f` rungs 2-4 had
    // up to 59, 327 and 883 copies of one request queued at once (dead letters' retries sent
    // copies, and each delivery of a spared dead letter sent a retry).
    (
        "z5-copy-storm",
        Knobs {
            lost_ack: 0.25,
            copy_after: 0.5,
            queue_after: 0.3,
            cont_after: 0.9,
            kill: 0.02,
            plan_lost: 0.2,
            rl_persist: 1.0,
            persist_lo: 120,
            persist_hi: 720,
            extra_finalizes: 3,
            extra_spread_ms: 40 * 60_000,
            many_jobs: true,
            concurrent: true,
            dlq_mixed: true,
            ..base(6, 800)
        },
        900_000,
        4,
    ),
    (
        "z5-holder-dies",
        Knobs {
            kill_holder: 0.02,
            plan_lost: 0.3,
            kill_after_post: 0.15,
            commit_fail_after_post: 0.1,
            lost_ack: 0.1,
            copy_after: 0.3,
            cont_after: 0.5,
            rl_intermittent: 1.0,
            intermittent_p: 0.5,
            persist_lo: 30,
            persist_hi: 300,
            extra_finalizes: 2,
            extra_spread_ms: 20 * 60_000,
            many_jobs: true,
            concurrent: true,
            dlq_mixed: true,
            ..base(6, 800)
        },
        940_000,
        4,
    ),
    (
        "z5-ladder-2",
        Knobs {
            lost_ack: 0.25,
            copy_after: 0.5,
            queue_after: 0.3,
            plan_lost: 0.2,
            cont_after: 0.9,
            rl_persist: 1.0,
            persist_lo: 120,
            persist_hi: 720,
            extra_finalizes: 2,
            extra_spread_ms: 30 * 60_000,
            many_jobs: true,
            concurrent: true,
            dlq_mixed: true,
            ..base(6, 800)
        },
        1_220_000,
        4,
    ),
    (
        "z5-ladder-3",
        Knobs {
            lost_ack: 0.3,
            copy_after: 0.6,
            queue_after: 0.4,
            plan_lost: 0.25,
            cont_after: 0.9,
            rl_persist: 1.0,
            persist_lo: 120,
            persist_hi: 720,
            extra_finalizes: 2,
            extra_spread_ms: 30 * 60_000,
            many_jobs: true,
            concurrent: true,
            dlq_mixed: true,
            ..base(6, 800)
        },
        1_240_000,
        4,
    ),
    (
        "z5-ladder-4",
        Knobs {
            lost_ack: 0.3,
            copy_after: 0.7,
            queue_after: 0.5,
            plan_lost: 0.3,
            cont_after: 0.9,
            rl_persist: 1.0,
            persist_lo: 120,
            persist_hi: 720,
            extra_finalizes: 2,
            extra_spread_ms: 30 * 60_000,
            many_jobs: true,
            concurrent: true,
            dlq_mixed: true,
            ..base(6, 800)
        },
        1_260_000,
        4,
    ),
    (
        // Only the DLQ consumer's sends report errors after they went out (and acks get lost):
        // each delivery of a spared dead letter sent one more retry.
        "z5-dlq-resend",
        Knobs {
            lost_ack: 0.1,
            queue_after: 0.3,
            plan_lost: 0.3,
            kill: 0.02,
            rl_persist: 1.0,
            persist_lo: 120,
            persist_hi: 720,
            extra_finalizes: 2,
            extra_spread_ms: 30 * 60_000,
            many_jobs: true,
            concurrent: true,
            dlq_mixed: true,
            ..base(6, 800)
        },
        1_280_000,
        4,
    ),
    (
        // The ladder's top rung, past the verifier's: most deliveries fail (six in ten acks and
        // plan answers lost, nearly every send reporting an error after it went out). Retries
        // that only waited for the waiting copy died in turn, and each delivery of their dead
        // letters sent another one: 4,496 deliveries of one request within 10 minutes at
        // `6a50e30`, with at most 10 copies queued at once.
        "z6-ladder-extreme",
        Knobs {
            lost_ack: 0.6,
            copy_after: 0.95,
            queue_after: 0.9,
            plan_lost: 0.6,
            cont_after: 1.0,
            rl_persist: 1.0,
            persist_lo: 120,
            persist_hi: 720,
            extra_finalizes: 2,
            extra_spread_ms: 30 * 60_000,
            many_jobs: true,
            concurrent: true,
            dlq_mixed: true,
            ..base(6, 800)
        },
        1_480_000,
        8,
    ),
    (
        // The same rung, every request admitted: nearly all the requests above never get past an
        // admission whose sends report errors, so here every run dispatches under it (at
        // `6a50e30`, 152 of its first 300 runs had over 1,000 deliveries of a request within 10
        // minutes, up to 4,520).
        "z6-ladder-extreme-admitted",
        Knobs {
            lost_ack: 0.6,
            copy_after: 0.95,
            queue_after: 0.9,
            plan_lost: 0.6,
            cont_after: 1.0,
            rl_persist: 1.0,
            persist_lo: 120,
            persist_hi: 720,
            extra_finalizes: 2,
            extra_spread_ms: 30 * 60_000,
            many_jobs: true,
            concurrent: true,
            dlq_mixed: true,
            safe_admission: true,
            ..base(6, 800)
        },
        1_500_000,
        4,
    ),
    // The round-2.6 chaos verifier's backlog profiles (same knobs and first seeds, so its seeds
    // replay): every message is delivered up to 2 or 5 minutes late, so waiting copies come back
    // past their 60-second grace and are replaced, under the ladder's faults with every request
    // admitted. The first never drops a dead letter (30 DLQ retries). Copies add up while the
    // backlog lasts, then decay: the highest counts of one request queued at once seen in 15,000
    // runs each are 20 and 37, hence bounds of their own.
    (
        "r6-late-copies",
        Knobs {
            deliver_late_ms: 120_000,
            lost_ack: 0.2,
            copy_after: 0.4,
            queue_after: 0.2,
            cont_after: 0.7,
            plan_lost: 0.15,
            kill_holder: 0.01,
            rl_persist: 1.0,
            persist_lo: 120,
            persist_hi: 720,
            extra_finalizes: 3,
            extra_spread_ms: 30 * 60_000,
            many_jobs: true,
            concurrent: true,
            dlq_mixed: true,
            safe_admission: true,
            dlq_max: 30,
            copy_bound: 32,
            ..base(6, 800)
        },
        2_180_000,
        4,
    ),
    (
        "r6-late-copies-extreme",
        Knobs {
            deliver_late_ms: 300_000,
            lost_ack: 0.3,
            copy_after: 0.6,
            queue_after: 0.4,
            plan_lost: 0.25,
            cont_after: 0.9,
            rl_persist: 1.0,
            persist_lo: 120,
            persist_hi: 720,
            extra_finalizes: 2,
            extra_spread_ms: 30 * 60_000,
            many_jobs: true,
            concurrent: true,
            dlq_mixed: true,
            safe_admission: true,
            copy_bound: 48,
            ..base(6, 800)
        },
        2_200_000,
        4,
    ),
];

/// A handover that applied (`/v1/step {handover}`).
struct Handover {
    rid: String,
    /// The cursor before and after the step.
    before: i64,
    after: i64,
    /// The step's `stall` flag, if it sent one.
    stall: Option<bool>,
    /// The delivery met a 429, and posted a job.
    saw_429: bool,
    posted: bool,
    /// The request's posted outcomes after the step.
    posts: usize,
    /// When it applied, and the `retry_after` of its delivery's last 429 in whole seconds (0
    /// without one).
    at: u64,
    wait_ms: u64,
}

/// A channel post that went out.
#[derive(Clone)]
struct Post {
    nonce: String,
    title: String,
    /// The delivery that posted it.
    flight: Option<u64>,
    at_ms: u64,
}

/// Facts recorded while the simulation runs.
#[derive(Default)]
struct Trace {
    /// Invariant violations seen live.
    notes: Vec<String>,
    posts: Vec<Post>,
    /// Nonces whose re-post failed after the same nonce had been posted: the job is in the
    /// channel, but its delivery died before the commit and the re-post failed, so the bot
    /// cannot know it went out (it reports the failure and keeps the reservation).
    uncertain: BTreeSet<String>,
    /// Commits that applied: (rid, seq) and the delivery that made them.
    committed: BTreeMap<(String, u32), Option<u64>>,
    /// Deliveries that ended (finished or killed).
    ended: BTreeSet<u64>,
    /// Same-nonce posts whose earlier poster ended before its commit applied.
    reposts: u64,
    faults: u32,
    mid_hits: u32,
    dropped: u32,
    timer_fails: u32,
    /// Requests whose dead letter was dropped after its DLQ deliveries ran out (it may have
    /// carried the request's last retry, or a give-up that no consumer saw).
    dlq_dropped: BTreeSet<String>,
    /// Requests the Store gave up (`/v1/dlq` closed them), whether or not a consumer saw it.
    store_gave_up: BTreeSet<String>,
    /// Deliveries whose `/plan` answered `ok`: flight → (request, lease).
    planned: BTreeMap<u64, (String, String)>,
    /// Minted continuation leases holding a request (live, no continuation planned) while no
    /// queued or running message carries them: (request, lease) → (since, lease end), and
    /// the spans that ended (request, length).
    phantom_open: BTreeMap<(String, String), (u64, u64)>,
    phantoms: Vec<(String, u64)>,
    /// Store outage windows (absolute ms).
    outages: Vec<(u64, u64)>,
    /// Per request, the time of its last progress (a plan or step answered `ok`, a finalize
    /// dead letter answered, a close), and the gaps over 120 s between two: (request, from, to).
    progress: BTreeMap<String, u64>,
    long_gaps: Vec<(String, u64, u64)>,
    /// Per request, the last 429 and the last successful post of its channel posts.
    last_429: BTreeMap<String, u64>,
    last_ok_post: BTreeMap<String, u64>,
    /// Deliveries to kill at their next await (after a post), and deliveries whose next
    /// `/v1/step` fails before it applies (after a post).
    doomed: BTreeSet<u64>,
    fail_step: BTreeSet<u64>,
    /// Deliveries that posted a job, and deliveries a channel post answered 429.
    posted_ok: BTreeSet<u64>,
    saw_429: BTreeSet<u64>,
    /// Handovers that applied, in order.
    handovers: Vec<Handover>,
    /// Rate-limited give-ups that applied: (request, handovers before it, posted outcomes).
    rl_giveups: Vec<(String, usize, usize)>,
    /// Per finalize delivery, the `retry_after` of its last 429 in whole seconds (ms); per
    /// request, its first 429.
    retry_ms: BTreeMap<u64, u64>,
    first_429: BTreeMap<String, u64>,
    /// Per request, the deliveries of busy copies (a `copy-` lease), and the most copies queued
    /// or running at once.
    copy_deliveries: BTreeMap<String, u64>,
    copies_live: BTreeMap<String, usize>,
    /// Per request, when each of its finalize deliveries started (dead letters included).
    finalize_starts: BTreeMap<String, Vec<u64>>,
    /// Requests whose first handover was seen (for `second_finalize`).
    second_drawn: BTreeSet<String>,
    /// The simulation was stopped at its horizon.
    stopped: Option<String>,
    /// Per request, the cursor when its count of dead finalizes last started (a letter counted
    /// from 0); the DLQ give-ups, those after the cursor moved since that letter, and the jobs
    /// they left unposted.
    first_count: BTreeMap<String, i64>,
    dlq_giveups: u32,
    dlq_giveups_after_progress: u32,
    dlq_giveup_jobs_left: u32,
}

type Shared = Rc<RefCell<Trace>>;

/// The seq of a nonce (`lc{base36 rid}-{base36 seq}`).
fn seq_of(nonce: &str) -> Option<u32> {
    let tail = nonce.rsplit('-').next()?;
    u32::from_str_radix(tail, 36).ok()
}

/// The request id part of a nonce.
fn nonce_rid(nonce: &str) -> &str {
    nonce.split('-').next().unwrap_or("")
}

/// A dead finalize letter and the request row before `/v1/dlq` ran: (letter, state, lease id,
/// lease end).
type DeadLetter = (DlqRequest, String, Option<String>, i64);

fn dead_letter_row(store: &Store<Sqlite>, letter: DlqRequest) -> Option<DeadLetter> {
    let rows = store
        .sql()
        .exec(
            "SELECT state, lease_id, lease_until FROM requests WHERE id = ?",
            &[letter.rid.as_str().into()],
        )
        .ok()?
        .rows;
    let row = rows.first()?;
    Some((
        letter,
        row[0].as_str().unwrap_or("").to_string(),
        row[1].as_str().map(str::to_string),
        row[2].as_i64().unwrap_or(0),
    ))
}

/// The posted outcomes of a request (the `"p":1` lines of `outcomes`).
fn posts_of(store: &Store<Sqlite>, rid: &str) -> usize {
    store
        .sql()
        .exec("SELECT outcomes FROM requests WHERE id = ?", &[rid.into()])
        .ok()
        .and_then(|r| {
            r.rows
                .first()
                .and_then(|row| row[0].as_str().map(str::to_string))
        })
        .map_or(0, |o| o.matches("\"p\":1").count())
}

/// The request id and lease of a finalize body, without decoding it.
fn finalize_rid_lease(body: &str) -> Option<(&str, &str)> {
    if !body.starts_with("{\"t\":\"finalize\"") {
        return None;
    }
    let field = |name: &str| {
        let key = format!("\"{name}\":\"");
        let start = body.find(&key)? + key.len();
        let len = body[start..].find('"')?;
        Some(&body[start..start + len])
    };
    Some((field("rid")?, field("lease").unwrap_or("")))
}

/// The request row's (lease, cursor, state).
fn request_row(store: &Store<Sqlite>, rid: &str) -> Option<(Option<String>, i64, String)> {
    let rows = store
        .sql()
        .exec(
            "SELECT lease_id, cursor, state FROM requests WHERE id = ?",
            &[rid.into()],
        )
        .ok()?
        .rows;
    let row = rows.first()?;
    Some((
        row[0].as_str().map(str::to_string),
        row[1].as_i64().unwrap_or(-1),
        row[2].as_str().unwrap_or("").to_string(),
    ))
}

/// The Store over the real SQLite logic, with latency and failures before, inside or after the
/// route.
#[derive(Clone)]
struct ChaosStore {
    store: Rc<Store<Sqlite>>,
    clock: Clock,
    rng: Rng,
    knobs: Knobs,
    enabled: Rc<Cell<bool>>,
    trace: Shared,
    /// The delivery using this handle.
    flight: Option<u64>,
    /// `CHAOS_TRACE` is set: `chaos_one` prints every Store call.
    verbose: bool,
}

impl StoreApi for ChaosStore {
    async fn call(&self, request: StoreHttpRequest) -> Result<StoreHttpResponse, StoreError> {
        // Calls outside any delivery are the admissions' (and their continuations').
        let on = self.enabled.get() && !(self.flight.is_none() && self.knobs.safe_admission);
        let latency = if on {
            self.rng.below(self.knobs.store_latency + 1)
        } else {
            0
        };
        if latency > 0 {
            self.clock.sleep(latency).await;
        }
        let at = self.clock.now();
        let in_outage = on
            && self
                .trace
                .borrow()
                .outages
                .iter()
                .any(|(a, b)| at >= *a && at < *b);
        if in_outage && !self.knobs.outage_after {
            self.trace.borrow_mut().faults += 1;
            return Err(StoreError(format!("chaos outage before {}", request.route)));
        }
        if on && request.route == "step" {
            if let Some(f) = self.flight {
                let doomed = self.trace.borrow_mut().fail_step.remove(&f);
                if doomed {
                    self.trace.borrow_mut().faults += 1;
                    return Err(StoreError("chaos before the step after a post".into()));
                }
            }
        }
        if on && self.rng.chance(self.knobs.store_before) {
            self.trace.borrow_mut().faults += 1;
            return Err(StoreError(format!("chaos before {}", request.route)));
        }
        // A posted job's commit: the cursor before the route tells whether it applied.
        let commit = (request.route == "step")
            .then(|| serde_json::from_slice::<StepRequest>(&request.body).ok())
            .flatten()
            .and_then(|step| {
                let done = step.done.filter(|d| d.kind == DoneKind::Posted)?;
                let cursor = request_row(&self.store, &step.rid)?.1;
                Some((step.rid, step.lease_id, done.seq, cursor))
            });
        // A dead finalize letter: the request row before the route.
        let dead_letter = (request.route == "dlq")
            .then(|| serde_json::from_slice::<DlqRequest>(&request.body).ok())
            .flatten()
            .filter(|d| d.t == "finalize")
            .and_then(|d| dead_letter_row(&self.store, d));
        // A rate-limited give-up: the request and whether it names the job at the cursor.
        let give_up = (request.route == "step")
            .then(|| serde_json::from_slice::<StepRequest>(&request.body).ok())
            .flatten()
            .filter(|s| {
                s.give_up
                    .as_ref()
                    .is_some_and(|g| g.line.contains("Discord kept rate-limiting"))
                    || s.done
                        .as_ref()
                        .is_some_and(|d| d.line.contains("Discord kept rate-limiting"))
            })
            .map(|s| s.rid);
        // The reservations a step releases: (request, [(seq, what)]).
        let releases = (request.route == "step")
            .then(|| serde_json::from_slice::<StepRequest>(&request.body).ok())
            .flatten()
            .and_then(|s| {
                let (_, cursor, _) = request_row(&self.store, &s.rid)?;
                let done_applies = s.done.as_ref().is_some_and(|d| i64::from(d.seq) == cursor);
                let mut out: Vec<(u32, &'static str)> = Vec::new();
                if let Some(d) = s.done.as_ref().filter(|_| done_applies) {
                    if d.kind == DoneKind::Abort {
                        out.push((d.seq, "abort"));
                    }
                }
                if s.give_up.is_some() {
                    let seq = cursor + i64::from(done_applies);
                    out.push((u32::try_from(seq).ok()?, "rate-limited give-up"));
                }
                Some((s.rid, out))
            });
        // A handover: (request, cursor before, the `stall` flag if the step sent one). Read as
        // JSON, so that the check also runs over code that sends no flag.
        let handover = (request.route == "step")
            .then(|| serde_json::from_slice::<Value>(&request.body).ok())
            .flatten()
            .filter(|b| b["handover"] == true)
            .and_then(|b| {
                let rid = b["rid"].as_str()?.to_string();
                let (_, cursor, _) = request_row(&self.store, &rid)?;
                Some((rid, cursor, b.get("stall").and_then(Value::as_bool)))
            });
        // A dead finalize letter: its request's count, cursor, jobs and state before the route.
        let counted = (request.route == "dlq")
            .then(|| serde_json::from_slice::<DlqRequest>(&request.body).ok())
            .flatten()
            .filter(|d| d.t == "finalize")
            .and_then(|d| {
                let rows = self
                    .store
                    .sql()
                    .exec(
                        "SELECT dlq_finalizes, cursor, jobs_total, state FROM requests WHERE id = ?",
                        &[d.rid.as_str().into()],
                    )
                    .ok()?
                    .rows;
                let row = rows.first()?;
                Some((
                    d.rid.clone(),
                    row[0].as_i64().unwrap_or(0),
                    row[1].as_i64().unwrap_or(0),
                    row[2].as_i64().unwrap_or(0),
                    row[3].as_str().unwrap_or("").to_string(),
                ))
            });
        // The request was closed before this route: what happens to it is no progress (extra
        // finalizes and their dead letters often come after the close).
        let closed_before = serde_json::from_slice::<Value>(&request.body)
            .ok()
            .and_then(|v| v.get("rid").and_then(Value::as_str).map(str::to_string))
            .and_then(|rid| request_row(&self.store, &rid))
            .is_some_and(|r| r.2 == "closed");
        // The SQL fault in the middle of the route, armed after the reads above so that none of
        // them takes its place.
        let mid = on && self.rng.chance(self.knobs.mid_route);
        if mid {
            self.store.sql().countdown.set(1 + self.rng.below(8) as u32);
        }
        let now = self.clock.now() as i64;
        let reply = handle(&self.store, &request, now);
        // A fault the route did not reach must not hit the reads below.
        self.store.sql().countdown.set(0);
        let step_applied = !reply.rollback
            && request.route == "step"
            && matches!(
                serde_json::from_slice::<StepResponse>(&reply.body),
                Ok(StepResponse::Ok { .. })
            );
        // A step must never release the reservation of a job a delivery posted: another request
        // would post it again.
        if let (Some((rid, released)), true) = (releases, step_applied) {
            for (seq, what) in released {
                let kept = self
                    .store
                    .sql()
                    .exec(
                        "SELECT COUNT(*) FROM history WHERE owner = ? AND state = 0",
                        &[format!("{rid}:{seq}").into()],
                    )
                    .ok()
                    .and_then(|r| r.rows.first().and_then(|row| row[0].as_i64()))
                    .unwrap_or(0);
                let nonce = snowflake::nonce(&rid, seq);
                let mut trace = self.trace.borrow_mut();
                if kept == 0 && trace.posts.iter().any(|p| p.nonce == nonce) {
                    trace.notes.push(format!(
                        "{what} of {rid} released the reservation of job {seq}, which a delivery posted ({nonce})"
                    ));
                }
            }
        }
        if let (Some((rid, before, flag)), true) = (handover, step_applied) {
            let after = request_row(&self.store, &rid).map_or(before, |r| r.1);
            let posts = posts_of(&self.store, &rid);
            let mut trace = self.trace.borrow_mut();
            let saw_429 = self.flight.is_some_and(|f| trace.saw_429.contains(&f));
            let posted = self.flight.is_some_and(|f| trace.posted_ok.contains(&f));
            let wait_ms = self
                .flight
                .and_then(|f| trace.retry_ms.get(&f).copied())
                .unwrap_or(0);
            trace.handovers.push(Handover {
                rid,
                before,
                after,
                stall: flag,
                saw_429,
                posted,
                posts,
                at: now as u64,
                wait_ms,
            });
        }
        if let (Some(rid), true) = (give_up.clone(), step_applied) {
            let posts = posts_of(&self.store, &rid);
            let mut trace = self.trace.borrow_mut();
            let at = trace.handovers.len();
            trace.rl_giveups.push((rid, at, posts));
        }
        if let (Some((rid, before, cursor, total, state)), false) = (counted, reply.rollback) {
            let after = self
                .store
                .sql()
                .exec(
                    "SELECT dlq_finalizes FROM requests WHERE id = ?",
                    &[rid.as_str().into()],
                )
                .ok()
                .and_then(|r| r.rows.first().and_then(|row| row[0].as_i64()))
                .unwrap_or(before);
            let gave_up =
                serde_json::from_slice::<DlqResponse>(&reply.body).is_ok_and(|a| a.gave_up);
            let mut trace = self.trace.borrow_mut();
            if after > before && before == 0 {
                trace.first_count.insert(rid.clone(), cursor);
            }
            if gave_up && state != "closed" {
                trace.dlq_giveups += 1;
                trace.dlq_giveup_jobs_left += u32::try_from(total - cursor).unwrap_or(0);
                if trace.first_count.get(&rid).is_some_and(|c| *c < cursor) {
                    trace.dlq_giveups_after_progress += 1;
                }
            }
        }
        if mid && reply.rollback {
            self.trace.borrow_mut().mid_hits += 1;
        }
        // A rate-limited give-up must follow 5 continuations without a post: a post of that
        // request after its last 429 means the stall count was stale.
        if let Some(rid) = give_up.filter(|_| !reply.rollback && reply.status == 200) {
            let mut trace = self.trace.borrow_mut();
            let last_429 = trace.last_429.get(&rid).copied().unwrap_or(0);
            let last_ok = trace.last_ok_post.get(&rid).copied().unwrap_or(0);
            if last_ok > last_429 {
                trace.notes.push(format!(
                    "rate-limited give-up of {rid} although a post went out {} s after its last 429",
                    (last_ok - last_429) / 1000
                ));
            }
        }
        let progressed = !reply.rollback
            && !closed_before
            && match request.route.as_str() {
                "plan" => reply.body.starts_with(b"{\"status\":\"ok\""),
                "step" => matches!(
                    serde_json::from_slice::<StepResponse>(&reply.body),
                    Ok(StepResponse::Ok { .. })
                ),
                "close" => reply.status == 200,
                "dlq" => {
                    reply.status == 200
                        && serde_json::from_slice::<DlqRequest>(&request.body)
                            .is_ok_and(|d| d.t == "finalize")
                }
                _ => false,
            };
        if progressed {
            let rid = serde_json::from_slice::<Value>(&request.body)
                .ok()
                .and_then(|v| v.get("rid").and_then(Value::as_str).map(str::to_string));
            if let Some(rid) = rid {
                let at = now as u64;
                let mut trace = self.trace.borrow_mut();
                let from = *trace.progress.get(&rid).unwrap_or(&at);
                if at.saturating_sub(from) > 120_000 {
                    trace.long_gaps.push((rid.clone(), from, at));
                }
                trace.progress.insert(rid, at);
            }
        }
        if self.verbose {
            let cut = |b: &[u8]| {
                String::from_utf8_lossy(b)
                    .chars()
                    .take(200)
                    .collect::<String>()
            };
            println!(
                "    store t={} flight={:?} {} {} -> {} {}{}",
                (now as u64).saturating_sub(t0()),
                self.flight,
                request.route,
                cut(&request.body),
                reply.status,
                cut(&reply.body),
                if reply.rollback { " (rolled back)" } else { "" }
            );
        }
        // The DLQ never closes a request under another id's live lease: that finalize, running
        // or dead with its letter unmatched, would lose its commits and its summary.
        if let Some((letter, state, held, until)) = dead_letter {
            let gave_up =
                serde_json::from_slice::<DlqResponse>(&reply.body).is_ok_and(|a| a.gave_up);
            let mine = letter.lease.as_deref().or(letter.own_id.as_deref());
            let live_other = held.filter(|h| Some(h.as_str()) != mine && until > now);
            if gave_up && state != "closed" {
                self.trace
                    .borrow_mut()
                    .store_gave_up
                    .insert(letter.rid.clone());
            }
            if let (true, Some(holder)) = (gave_up && state != "closed", live_other) {
                let mut trace = self.trace.borrow_mut();
                let running = trace.planned.iter().any(|(f, (r, l))| {
                    *r == letter.rid && *l == holder && !trace.ended.contains(f)
                });
                trace.notes.push(format!(
                    "DLQ gave {} up while {holder} held a live lease{} (dead letter lease {:?}, own {:?})",
                    letter.rid,
                    if running { " and still ran" } else { "" },
                    letter.lease,
                    letter.own_id
                ));
            }
        }
        if let (Some(flight), true) = (
            self.flight,
            request.route == "plan" && reply.body.starts_with(b"{\"status\":\"ok\""),
        ) {
            if let Ok(plan) = serde_json::from_slice::<PlanRequest>(&request.body) {
                self.trace
                    .borrow_mut()
                    .planned
                    .insert(flight, (plan.rid, plan.lease_id));
            }
        }
        if let Some((rid, lease, seq, cursor)) = commit {
            match serde_json::from_slice::<StepResponse>(&reply.body) {
                Ok(StepResponse::LeaseLost) => self.trace.borrow_mut().notes.push(format!(
                    "commit of posted seq {seq} of {rid} refused (lease lost, lease {lease})"
                )),
                Ok(StepResponse::Ok { .. }) if i64::from(seq) == cursor => {
                    self.trace
                        .borrow_mut()
                        .committed
                        .insert((rid, seq), self.flight);
                }
                _ => {}
            }
        }
        let latency = if on {
            self.rng.below(self.knobs.store_latency + 1)
        } else {
            0
        };
        if latency > 0 {
            self.clock.sleep(latency).await;
        }
        if in_outage && self.knobs.outage_after {
            self.trace.borrow_mut().faults += 1;
            return Err(StoreError(format!("chaos outage after {}", request.route)));
        }
        if on && self.rng.chance(self.knobs.store_after) {
            self.trace.borrow_mut().faults += 1;
            return Err(StoreError(format!("chaos after {}", request.route)));
        }
        if on
            && self.knobs.dlq_lost > 0.0
            && request.route == "dlq"
            && self.rng.chance(self.knobs.dlq_lost)
        {
            self.trace.borrow_mut().faults += 1;
            return Err(StoreError("chaos after dlq (answer lost)".into()));
        }
        if on
            && self.knobs.step_lost > 0.0
            && request.route == "step"
            && self.rng.chance(self.knobs.step_lost)
        {
            self.trace.borrow_mut().faults += 1;
            return Err(StoreError("chaos after step (answer lost)".into()));
        }
        if on
            && self.knobs.plan_lost > 0.0
            && request.route == "plan"
            && self.rng.chance(self.knobs.plan_lost)
        {
            self.trace.borrow_mut().faults += 1;
            return Err(StoreError("chaos after plan (the delivery dies)".into()));
        }
        Ok(StoreHttpResponse {
            status: reply.status,
            body: reply.body,
        })
    }
}

/// Queues that fail before the send, report an error after it succeeded, or lose sources.
#[derive(Clone)]
struct ChaosQueues {
    inner: FakeQueues,
    rng: Rng,
    knobs: Knobs,
    enabled: Rc<Cell<bool>>,
    trace: Shared,
    /// The handle of a finalize delivery (dead letters included): every finalize it sends
    /// must carry a lease (a continuation's, a busy copy's or a retry's).
    replying: bool,
    /// The handle of an admission (and its `wait_until` continuation), outside any delivery.
    admitting: bool,
}

impl QueueApi for ChaosQueues {
    async fn send(
        &self,
        queue: QueueName,
        messages: Vec<OutgoingMessage>,
    ) -> Result<(), QueueError> {
        let on = self.enabled.get() && !(self.admitting && self.knobs.safe_admission);
        if on && self.rng.chance(self.knobs.queue_before) {
            self.trace.borrow_mut().faults += 1;
            return Err(QueueError("chaos before send".into()));
        }
        let kept: Vec<OutgoingMessage> = if on && queue == QueueName::Sources {
            messages
                .into_iter()
                .filter(|_| {
                    let lost = self.rng.chance(self.knobs.drop_source);
                    if lost {
                        self.trace.borrow_mut().dropped += 1;
                    }
                    !lost
                })
                .collect()
        } else {
            messages
        };
        let continuation = kept.iter().any(|m| {
            matches!(Message::decode(&m.body), Ok(Message::Finalize { lease: Some(l), .. }) if l.starts_with("cont-"))
        });
        let copy = kept.iter().any(|m| {
            matches!(Message::decode(&m.body), Ok(Message::Finalize { lease: Some(l), .. }) if l.starts_with("copy-"))
        });
        if self.replying {
            for m in &kept {
                if let Ok(Message::Finalize {
                    rid, lease: None, ..
                }) = Message::decode(&m.body)
                {
                    self.trace.borrow_mut().notes.push(format!(
                        "a finalize delivery sent a finalize of {rid} without a lease"
                    ));
                }
            }
        }
        // The requests whose first handover this is, for a second finalize.
        let firsts: Vec<String> = if on
            && continuation
            && (self.knobs.second_finalize > 0.0 || self.knobs.extra_finalizes > 0)
        {
            kept.iter()
                .filter_map(|m| match Message::decode(&m.body) {
                    Ok(Message::Finalize {
                        rid,
                        lease: Some(lease),
                        ..
                    }) if lease.starts_with("cont-") => Some(rid),
                    _ => None,
                })
                .filter(|rid| self.trace.borrow_mut().second_drawn.insert(rid.clone()))
                .collect()
        } else {
            Vec::new()
        };
        let sent = kept.len();
        self.inner.send(queue, kept).await?;
        if on && self.knobs.deliver_late_ms > 0 {
            let mut pending = self.inner.pending.borrow_mut();
            let queued = pending.len();
            for q in pending.iter_mut().skip(queued.saturating_sub(sent)) {
                q.due_ms += self.rng.below(self.knobs.deliver_late_ms + 1);
            }
        }
        for rid in firsts {
            if self.knobs.extra_finalizes > 0 {
                let n = 1 + self.rng.below(self.knobs.extra_finalizes);
                for k in 0..n {
                    let due =
                        self.inner.clock.now() + self.rng.below(self.knobs.extra_spread_ms + 1);
                    self.inner.pending.borrow_mut().push_back(Queued {
                        queue: QueueName::Dispatch,
                        body: Message::finalize(&rid).outgoing(0).body,
                        due_ms: due,
                        id: format!("extra-{rid}-{k}"),
                        attempts: 0,
                        dlq: false,
                    });
                }
            }
            if self.knobs.second_finalize > 0.0 && self.rng.chance(self.knobs.second_finalize) {
                self.inner.pending.borrow_mut().push_back(Queued {
                    queue: QueueName::Dispatch,
                    body: Message::finalize(&rid).outgoing(0).body,
                    due_ms: self.inner.clock.now() + 30_000,
                    id: format!("second-{rid}"),
                    attempts: 0,
                    dlq: false,
                });
            }
        }
        if on && continuation && self.rng.chance(self.knobs.cont_after) {
            self.trace.borrow_mut().faults += 1;
            return Err(QueueError("chaos after the continuation's send".into()));
        }
        if on && copy && self.knobs.copy_after > 0.0 && self.rng.chance(self.knobs.copy_after) {
            self.trace.borrow_mut().faults += 1;
            return Err(QueueError("chaos after the copy's send".into()));
        }
        if on && self.rng.chance(self.knobs.queue_after) {
            self.trace.borrow_mut().faults += 1;
            return Err(QueueError("chaos after send".into()));
        }
        Ok(())
    }
}

/// Discord, recording every channel post that succeeded and checking each against the Store.
#[derive(Clone)]
struct ChaosDiscord {
    inner: FakeDiscord,
    clock: Clock,
    store: Rc<Store<Sqlite>>,
    trace: Shared,
    /// The finalize delivery using this handle: (flight, rid, lease).
    who: Option<(u64, String, String)>,
    rng: Rng,
    knobs: Knobs,
}

impl ChaosDiscord {
    fn posted(&self, nonce: &str, title: String) {
        let mut trace = self.trace.borrow_mut();
        let flight = self.who.as_ref().map(|(f, _, _)| *f);
        if let Some((_, rid, lease)) = &self.who {
            match request_row(&self.store, rid) {
                Some((held, cursor, state)) => {
                    if held.as_deref() != Some(lease.as_str()) {
                        trace.notes.push(format!(
                            "POST {nonce} by lease {lease} while the Store holds {held:?} (state {state})"
                        ));
                    }
                    if seq_of(nonce).is_some_and(|seq| i64::from(seq) < cursor) {
                        trace.notes.push(format!(
                            "POST {nonce} after its outcome was committed (cursor {cursor})"
                        ));
                    }
                }
                None => trace
                    .notes
                    .push(format!("POST {nonce} for a request that no longer exists")),
            }
        }
        // The same nonce again: only once the delivery that posted it ended without its commit
        // (a kill, or a Store call that failed before it applied); Discord's nonce covers that.
        let previous = trace
            .posts
            .iter()
            .rev()
            .find(|p| p.nonce == nonce)
            .map(|p| p.flight);
        if let Some(previous_flight) = previous {
            let key = (
                self.who
                    .as_ref()
                    .map(|(_, rid, _)| rid.clone())
                    .unwrap_or_default(),
                seq_of(nonce).unwrap_or(u32::MAX),
            );
            let running = previous_flight.is_some_and(|f| !trace.ended.contains(&f));
            let committed = trace.committed.contains_key(&key);
            if running || committed {
                trace.notes.push(format!(
                    "nonce {nonce} posted again (delivery {previous_flight:?} that posted it {})",
                    if running {
                        "still runs"
                    } else {
                        "committed it"
                    }
                ));
            } else {
                trace.reposts += 1;
            }
        }
        trace.posts.push(Post {
            nonce: nonce.to_string(),
            title,
            flight,
            at_ms: self.clock.now(),
        });
        if let Some(f) = flight {
            trace.posted_ok.insert(f);
            if self.knobs.kill_after_post > 0.0 && self.rng.chance(self.knobs.kill_after_post) {
                trace.doomed.insert(f);
            }
            if self.knobs.commit_fail_after_post > 0.0
                && self.rng.chance(self.knobs.commit_fail_after_post)
            {
                trace.fail_step.insert(f);
            }
        }
    }
}

impl DiscordTransport for ChaosDiscord {
    async fn send(
        &self,
        request: &DiscordHttpRequest,
    ) -> Result<DiscordHttpResponse, TransportError> {
        let reply = self.inner.send(request).await;
        if request.method == HttpMethod::Post && request.path.ends_with("/messages") {
            let body: Value =
                serde_json::from_str(request.body.as_deref().unwrap_or("null")).unwrap();
            let nonce = body["nonce"].as_str().unwrap_or("").to_string();
            if let Some((flight, rid, _)) = &self.who {
                let status = reply.as_ref().map(|r| r.status).unwrap_or(0);
                let now = self.clock.now();
                let mut trace = self.trace.borrow_mut();
                if status == 429 {
                    trace.saw_429.insert(*flight);
                    trace.first_429.entry(rid.clone()).or_insert(now);
                    trace.last_429.insert(rid.clone(), now);
                    // The wait a continuation is sent with: `retry_after`, in whole seconds.
                    let retry_after = reply
                        .as_ref()
                        .ok()
                        .and_then(|r| serde_json::from_str::<Value>(&r.body).ok())
                        .and_then(|b| b["retry_after"].as_f64())
                        .unwrap_or(0.0);
                    let ms = (retry_after.max(0.0) * 1000.0).ceil() as u64;
                    trace.retry_ms.insert(*flight, ms.div_ceil(1000) * 1000);
                } else if (200..300).contains(&status) {
                    trace.last_ok_post.insert(rid.clone(), now);
                }
            }
            match &reply {
                Ok(response) if (200..300).contains(&response.status) => {
                    let title = body["embeds"][0]["title"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    self.posted(&nonce, title);
                }
                _ => {
                    let mut trace = self.trace.borrow_mut();
                    if trace.posts.iter().any(|p| p.nonce == nonce) {
                        trace.uncertain.insert(nonce);
                    }
                }
            }
        } else if request.method == HttpMethod::Patch {
            if let Some((_, rid, lease)) = &self.who {
                if let Some((held, _, state)) = request_row(&self.store, rid) {
                    if held.as_deref() != Some(lease.as_str()) && state != "closed" {
                        self.trace.borrow_mut().notes.push(format!(
                            "summary PATCH of {rid} by lease {lease} while the Store holds {held:?} (state {state})"
                        ));
                    }
                }
            }
        }
        reply
    }
}

struct ChaosRt;

impl Runtime for ChaosRt {
    type Page = FakePages;
    type OpenAi = FakeOpenAi;
    type Discord = ChaosDiscord;
    type Store = ChaosStore;
    type Queues = ChaosQueues;
    type Timer = Clock;
    type Log = Logs;
}

type Task<'a> = Pin<Box<dyn Future<Output = ()> + 'a>>;
type Flight = (Queued, u64, Pin<Box<dyn Future<Output = Disposition>>>);

struct Sim {
    clock: Clock,
    config: Rc<Config>,
    pages: FakePages,
    openai: FakeOpenAi,
    discord: ChaosDiscord,
    store: ChaosStore,
    queues: ChaosQueues,
    logs: Logs,
    isolate: Rc<IsolateState>,
    rng: Rng,
    knobs: Knobs,
    next_seq: Cell<u64>,
    next_flight: Cell<u64>,
    trace: Shared,
}

impl Sim {
    fn new(seed: u64, knobs: Knobs) -> Sim {
        let clock = Clock::new(t0());
        let rng = Rng::new(seed);
        let discord = FakeDiscord::default();
        discord.add_channel("1", GUILD, "art-jobs");
        discord.add_channel("2", GUILD, "dev-jobs");
        let enabled = Rc::new(Cell::new(true));
        let trace: Shared = Rc::default();
        let store = Rc::new(new_store());
        let config = if knobs.many_jobs {
            test_config(&[("MAX_JOBS_PER_SOURCE", "80")])
        } else {
            test_config(&[])
        };
        Sim {
            pages: FakePages::new(clock.clone()),
            openai: FakeOpenAi::default(),
            discord: ChaosDiscord {
                inner: discord,
                clock: clock.clone(),
                store: store.clone(),
                trace: trace.clone(),
                who: None,
                rng: rng.clone(),
                knobs,
            },
            store: ChaosStore {
                store,
                clock: clock.clone(),
                rng: rng.clone(),
                knobs,
                enabled: enabled.clone(),
                trace: trace.clone(),
                flight: None,
                verbose: std::env::var("CHAOS_TRACE").is_ok(),
            },
            queues: ChaosQueues {
                inner: FakeQueues::new(clock.clone()),
                rng: rng.clone(),
                knobs,
                enabled,
                trace: trace.clone(),
                replying: false,
                admitting: false,
            },
            logs: Logs::default(),
            isolate: Rc::default(),
            config: Rc::new(config),
            clock,
            rng,
            knobs,
            next_seq: Cell::new(1),
            next_flight: Cell::new(1),
            trace,
        }
    }

    /// The ports of one invocation (`flight`), with the finalize's request and lease;
    /// `replying` for a finalize delivery, dead letters included.
    fn ctx(
        &self,
        flight: Option<u64>,
        who: Option<(String, String)>,
        replying: bool,
    ) -> Ctx<ChaosRt> {
        let mut discord = self.discord.clone();
        discord.who = flight.zip(who).map(|(f, (rid, lease))| (f, rid, lease));
        let mut store = self.store.clone();
        store.flight = flight;
        let mut queues = self.queues.clone();
        queues.replying = replying;
        queues.admitting = flight.is_none();
        Ctx {
            config: self.config.clone(),
            page: self.pages.clone(),
            openai: self.openai.clone(),
            discord,
            store,
            queues,
            timer: self.clock.clone(),
            log: self.logs.clone(),
            isolate: self.isolate.clone(),
        }
    }

    fn snowflake(&self) -> String {
        let seq = self.next_seq.get();
        self.next_seq.set(seq + 1);
        (((self.clock.now() - self.knobs.age_ms - DISCORD_EPOCH_MS) << 22) | seq).to_string()
    }

    /// `/jobbot post` by `user`: the interaction id, the reply and the continuation handed to
    /// `wait_until`.
    async fn admit(
        &self,
        reference: &str,
        user: &str,
        token: &str,
    ) -> (String, Value, Option<Task<'static>>) {
        let id = self.snowflake();
        let payload = json!({
            "id": id, "application_id": APP, "type": 2, "token": token, "guild_id": GUILD,
            "member": {"user": {"id": user, "username": format!("user{user}"), "discriminator": "0"}, "permissions": "2048"},
            "data": {"name": "jobbot", "options": [{"type": 1, "name": "post", "options": [{"name": "reference", "type": 3, "value": reference}]}]}
        });
        let ctx = self.ctx(None, None, false);
        let raw = payload.to_string();
        let received = self.clock.now();
        let mut reply = admission::handle_interaction(&ctx, raw.as_bytes(), received).await;
        let continuation = reply.continuation.take().map(|c| {
            let task: Task<'static> = Box::pin(c);
            task
        });
        (
            id,
            serde_json::from_str(&reply.reply.body).unwrap(),
            continuation,
        )
    }

    fn retry_or_dlq(&self, q: Queued, delay_s: u32) {
        let max = if q.dlq { self.knobs.dlq_max } else { 4 };
        let mut again = q;
        if again.attempts > max {
            if !again.dlq {
                again.dlq = true;
                again.attempts = 0;
                again.due_ms = self.clock.now();
                if self.knobs.dlq_new_id || (self.knobs.dlq_mixed && self.rng.chance(0.5)) {
                    again.id = format!("{}-dlq", again.id);
                }
                self.queues.inner.pending.borrow_mut().push_back(again);
            } else if let Some(rid) = Message::decode(&again.body)
                .ok()
                .and_then(|m| m.rid().map(str::to_string))
            {
                // Queues drops a dead letter whose DLQ deliveries ran out.
                self.trace.borrow_mut().dlq_dropped.insert(rid);
            }
        } else {
            again.due_ms = self.clock.now() + u64::from(delay_s) * 1000;
            self.queues.inner.pending.borrow_mut().push_back(again);
        }
    }

    fn settle(&self, q: Queued, disposition: Disposition) {
        match disposition {
            Disposition::Ack => {
                if self.rng.chance(self.knobs.lost_ack) {
                    // The work is done but the ack is lost: Queues delivers the message again.
                    self.retry_or_dlq(q, 15);
                }
            }
            Disposition::Retry { delay_s } => self.retry_or_dlq(q, delay_s),
        }
    }

    fn start_due(&self, flights: &mut Vec<Flight>, deliveries: &mut u64) {
        while flights.len() < self.knobs.parallel && *deliveries < MAX_DELIVERIES {
            let next = {
                let mut pending = self.queues.inner.pending.borrow_mut();
                let now = self.clock.now();
                let i = pending
                    .iter()
                    .enumerate()
                    .filter(|(_, q)| q.due_ms <= now)
                    .min_by_key(|(i, q)| (q.due_ms, *i))
                    .map(|(i, _)| i);
                i.and_then(|i| pending.remove(i))
            };
            let Some(mut q) = next else { return };
            q.attempts += 1;
            *deliveries += 1;
            if !q.dlq && q.queue == QueueName::Timers && self.rng.chance(self.knobs.timer_fail) {
                // The timer delivery crashes before it does anything.
                self.trace.borrow_mut().timer_fails += 1;
                self.retry_or_dlq(q, 15);
                continue;
            }
            let queue = if q.dlq {
                ConsumerQueue::Dlq
            } else {
                match q.queue {
                    QueueName::Sources => ConsumerQueue::Sources,
                    QueueName::Dispatch => ConsumerQueue::Dispatch,
                    QueueName::Timers => ConsumerQueue::Timers,
                }
            };
            let meta = MessageMeta {
                id: q.id.clone(),
                attempts: q.attempts,
            };
            let who = if q.dlq {
                None
            } else {
                match Message::decode(&q.body) {
                    Ok(Message::Finalize { rid, lease, .. }) => {
                        Some((rid, lease.unwrap_or_else(|| q.id.clone())))
                    }
                    _ => None,
                }
            };
            let flight = self.next_flight.get();
            self.next_flight.set(flight + 1);
            if self.store.verbose {
                println!(
                    "    start t={} flight={flight} {} dlq={} attempt={} {}",
                    self.clock.now() - t0(),
                    q.id,
                    q.dlq,
                    q.attempts,
                    q.body.chars().take(120).collect::<String>()
                );
            }
            if let Some((rid, _)) = finalize_rid_lease(&q.body) {
                let now = self.clock.now();
                self.trace
                    .borrow_mut()
                    .finalize_starts
                    .entry(rid.to_string())
                    .or_default()
                    .push(now);
            }
            let replying = matches!(Message::decode(&q.body), Ok(Message::Finalize { .. }));
            if let Some((rid, lease)) = finalize_rid_lease(&q.body).filter(|_| !q.dlq) {
                if lease.starts_with("copy-") {
                    *self
                        .trace
                        .borrow_mut()
                        .copy_deliveries
                        .entry(rid.to_string())
                        .or_default() += 1;
                }
            }
            let ctx = self.ctx(Some(flight), who, replying);
            let body = q.body.clone();
            let invocation =
                Box::pin(async move { flow::consume(&ctx, queue, &body, &meta).await });
            flights.push((q, flight, invocation));
        }
    }

    /// Runs `tasks` (admissions and their continuations) and every message to completion, with
    /// up to `parallel` invocations in flight.
    /// Phantom leases: a minted continuation lease that holds a request (live, its chunk not
    /// started) while no queued or running message carries it, so nothing can dispatch until
    /// it expires (a bounded stall).
    fn check_phantoms(&self, flights: &[Flight]) {
        let now = self.clock.now();
        let rows = self
            .store
            .store
            .sql()
            .exec(
                "SELECT id, lease_id, lease_until FROM requests WHERE state IN ('ready', 'dispatching') AND lease_id LIKE 'cont-%' AND plan_open = 0 AND lease_until > ?",
                &[(now as i64).into()],
            )
            .unwrap()
            .rows;
        let mut current: BTreeMap<(String, String), u64> = BTreeMap::new();
        if !rows.is_empty() {
            let pending = self.queues.inner.pending.borrow();
            for r in rows {
                let rid = r[0].as_str().unwrap_or("").to_string();
                let lease = r[1].as_str().unwrap_or("").to_string();
                let until = r[2].as_i64().unwrap_or(0) as u64;
                let needle = format!("\"lease\":\"{lease}\"");
                let carried = pending.iter().any(|q| q.body.contains(&needle))
                    || flights.iter().any(|(q, _, _)| q.body.contains(&needle));
                if !carried {
                    current.insert((rid, lease), until);
                }
            }
        }
        let mut trace = self.trace.borrow_mut();
        let ended: Vec<(String, String)> = trace
            .phantom_open
            .keys()
            .filter(|k| !current.contains_key(*k))
            .cloned()
            .collect();
        for k in ended {
            if let Some((from, until)) = trace.phantom_open.remove(&k) {
                trace
                    .phantoms
                    .push((k.0, now.min(until).saturating_sub(from)));
            }
        }
        for (k, until) in current {
            trace
                .phantom_open
                .entry(k)
                .and_modify(|e| e.1 = until)
                .or_insert((now, until));
        }
    }

    /// Busy copies: the most messages carrying a `copy-` lease that are queued or running at
    /// once, per request.
    fn check_copies(&self, flights: &[Flight]) {
        let mut live: BTreeMap<&str, usize> = BTreeMap::new();
        let pending = self.queues.inner.pending.borrow();
        let bodies = pending
            .iter()
            .chain(flights.iter().map(|(q, _, _)| q))
            .filter(|q| !q.dlq)
            .map(|q| q.body.as_str());
        for body in bodies {
            if let Some((rid, lease)) = finalize_rid_lease(body) {
                if lease.starts_with("copy-") {
                    *live.entry(rid).or_default() += 1;
                }
            }
        }
        if live.is_empty() {
            return;
        }
        let mut trace = self.trace.borrow_mut();
        for (rid, n) in live {
            let max = trace.copies_live.entry(rid.to_string()).or_default();
            *max = (*max).max(n);
        }
    }

    fn close_phantoms(&self) {
        let now = self.clock.now();
        let mut trace = self.trace.borrow_mut();
        let open = std::mem::take(&mut trace.phantom_open);
        for ((rid, _), (from, until)) in open {
            trace
                .phantoms
                .push((rid, now.min(until).saturating_sub(from)));
        }
    }

    fn run_all<'a>(&'a self, mut tasks: Vec<Task<'a>>) -> u64 {
        let mut flights: Vec<Flight> = Vec::new();
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut deliveries = 0u64;
        for _ in 0..10_000_000u64 {
            if self.clock.now() > t0() + HORIZON_MS || deliveries >= MAX_DELIVERIES {
                // A request that never ends (a livelock, a message loop): stop, and let the
                // checks report it.
                let queued = self.queues.inner.pending.borrow().len();
                self.trace.borrow_mut().stopped = Some(format!(
                    "the simulation was stopped after {} min and {deliveries} deliveries with {queued} message(s) queued and {} invocation(s) running",
                    (self.clock.now() - t0()) / 60_000,
                    flights.len()
                ));
                self.close_phantoms();
                return deliveries;
            }
            self.start_due(&mut flights, &mut deliveries);
            let mut progressed = false;
            let mut t = 0;
            while t < tasks.len() {
                match tasks[t].as_mut().poll(&mut cx) {
                    Poll::Ready(()) => {
                        drop(tasks.remove(t));
                        progressed = true;
                    }
                    Poll::Pending => t += 1,
                }
            }
            let mut i = 0;
            while i < flights.len() {
                match flights[i].2.as_mut().poll(&mut cx) {
                    Poll::Ready(disposition) => {
                        let (q, flight, _) = flights.remove(i);
                        self.trace.borrow_mut().ended.insert(flight);
                        self.settle(q, disposition);
                        progressed = true;
                    }
                    Poll::Pending
                        if self.rng.chance(self.knobs.kill)
                            || self.trace.borrow_mut().doomed.remove(&flights[i].1)
                            || (self.knobs.kill_holder > 0.0
                                && self.trace.borrow().planned.contains_key(&flights[i].1)
                                && self.rng.chance(self.knobs.kill_holder)) =>
                    {
                        // The invocation dies at this await (CPU kill, eviction): redelivered.
                        let (q, flight, invocation) = flights.remove(i);
                        drop(invocation);
                        self.trace.borrow_mut().ended.insert(flight);
                        self.retry_or_dlq(q, 15);
                        progressed = true;
                    }
                    Poll::Pending => i += 1,
                }
            }
            if progressed {
                continue;
            }
            self.check_phantoms(&flights);
            self.check_copies(&flights);
            let sleeper = self.clock.earliest();
            let due = if flights.len() < self.knobs.parallel {
                self.queues
                    .inner
                    .pending
                    .borrow()
                    .iter()
                    .map(|q| q.due_ms)
                    .min()
            } else {
                None
            };
            match (sleeper, due) {
                (Some(a), Some(b)) => self.clock.set(a.min(b)),
                (Some(t), None) | (None, Some(t)) => self.clock.set(t),
                (None, None) => {
                    assert!(flights.is_empty(), "invocations stuck without a sleep");
                    assert!(tasks.is_empty(), "tasks stuck without a sleep");
                    self.close_phantoms();
                    return deliveries;
                }
            }
        }
        panic!("simulation did not finish");
    }
}

struct Run {
    anomalies: Vec<String>,
    /// Jobs posted again under the accepted residual.
    residuals: usize,
    /// Requests left open after one of their dead letters was dropped (its DLQ deliveries ran
    /// out): documented.
    exhausted: usize,
    /// Requests left collecting after their admission undo failed five times: documented.
    undo_failed: usize,
    stats: String,
    log: Vec<String>,
}

fn count(sim: &Sim, sql: &str, params: &[SqlValue]) -> i64 {
    sim.store.store.sql().exec(sql, params).unwrap().rows[0][0]
        .as_i64()
        .unwrap_or(-1)
}

/// The longest a minted lease may hold a request with no message carrying it, when dead
/// letters keep their message ids.
const PHANTOM_LIMIT_MS: u64 = 150_000;
/// The longest a request may go without progress outside Store outages: a dead holder's
/// lease (180 s) plus the retries' delays.
const STUCK_LIMIT_MS: u64 = 270_000;
/// The simulation stops after this much virtual time (a run lasts about 2 hours at most: the
/// hard stop), or this many deliveries (a run makes a few hundred at most): a request still open
/// then is in a loop.
const HORIZON_MS: u64 = 8 * 3_600_000;
const MAX_DELIVERIES: u64 = 40_000;
/// Rate-limit windows of one request without a post before the give-up (F6 step 4, STR-N13).
const MAX_STALLS: u32 = la_commu_core::flow::finalize_post::MAX_STALLS as u32;
/// The most busy copies of one request queued or running at once. The Store keeps one copy
/// waiting per request; a copy is also sent by its sender delivered again (at most every 15 s,
/// five times), by a busy finalize that is not a copy (a dead letter's retry, a timer's or a
/// duplicate finalize), and in place of a copy late past its grace. Each copy it replaced ends
/// at its next delivery, within a minute. Without the record, every busy delivery sent one and
/// the copies of a request kept open grew geometrically (thousands queued; the fault ladder
/// reached 883 at `9d04f6f`). The bound leaves room above the highest count seen so far (17,
/// `z6-ladder-extreme-admitted` 1507407, in 15,000 runs of each ladder rung), which is a
/// measurement, not a limit: it rises slowly with more runs and higher fault rates. It holds
/// while deliveries are timely: a copy that comes back late past its grace is replaced, so a
/// Queues backlog adds copies while it lasts (the backlog profiles have bounds of their own).
const COPY_CHAINS_MAX: usize = 24;
/// The most finalize deliveries of one request (dead letters included) within 10 minutes. The
/// copies stay few, a dead letter spared under a live lease gets no retry while the waiting
/// copy covers one, and every other message comes from an event that does not multiply, so
/// even the ladder's top rung, where most deliveries fail, stays at a few hundred. Retries
/// multiplying through the DLQ (each delivery of a dead letter sent one, and they died in
/// turn) reached 4,496.
const DELIVERIES_10_MIN_MAX: usize = 1_000;

/// STR-N13's count of a request after `handovers` (F6 step 4): the rate-limit windows since its
/// last post. A handover after a chunk that posted nothing is a stall (its step says so, or,
/// over code that sends no such flag, its delivery met a 429, posted nothing and did not move
/// the cursor). A stall opens a window as long as the `retry_after` its delivery met (none for
/// the call budget), and a stall inside the window of the last one counted is the same 429 met
/// again (a take-back after a lost answer or a failed send, a finalize taking over), not a new
/// one. A post starts the count afresh. Returns the posted outcomes the count was kept with,
/// the count, and the largest count reached.
fn stall_windows(handovers: &[Handover], rid: &str) -> (usize, u32, u32) {
    let flagged = handovers.iter().any(|h| h.stall.is_some());
    let mut posts = 0usize;
    let mut count = 0u32;
    let mut window_end = 0u64;
    let mut max = 0u32;
    for h in handovers.iter().filter(|h| h.rid == rid) {
        if h.posts != posts {
            posts = h.posts;
            count = 0;
            window_end = 0;
        }
        let stall = if flagged {
            h.stall == Some(true)
        } else {
            h.saw_429 && !h.posted && h.before == h.after
        };
        if stall && h.at >= window_end {
            count += 1;
            window_end = h.at + h.wait_ms;
            max = max.max(count);
        }
    }
    (posts, count, max)
}

/// A request's summary: the titles it lists and its notes.
fn summary_of(patch: &Value) -> (BTreeSet<String>, String) {
    let listed = patch["embeds"][0]["description"]
        .as_str()
        .unwrap_or("")
        .lines()
        .filter_map(|l| l.strip_prefix("• "))
        .map(|l| l.split(" @ ").next().unwrap_or("").to_string())
        .collect();
    let notes = patch["embeds"][0]["fields"]
        .as_array()
        .map(|fields| {
            fields
                .iter()
                .map(|f| f["value"].as_str().unwrap_or(""))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    (listed, notes)
}

/// A job title without its embed prefix (the emoji before the first letter).
fn bare(title: &str) -> String {
    title.chars().skip_while(|c| !c.is_alphabetic()).collect()
}

fn scenario(seed: u64, knobs: Knobs) -> Run {
    SHIFT.with(|s| s.set(knobs.start_shift_ms));
    let sim = Sim::new(seed, knobs);
    let rng = sim.rng.clone();
    let mut anomalies = Vec::new();
    let mut refs = Vec::new();
    let mut titles = BTreeSet::new();
    if knobs.many_jobs {
        // One poster with 30-49 jobs: the first chunk posts 28, continuations post the rest.
        let n = 30 + rng.below(20);
        let jobs: Vec<Value> = (0..n)
            .map(|j| {
                let title = format!("Bulk {j}");
                titles.insert(title.clone());
                json!({"job_title": title, "company_name": "Acme", "team": if j % 2 == 0 {"art"} else {"dev"}, "job_url": format!("https://jobs.example.com/s{seed}/{j}")})
            })
            .collect();
        sim.openai.on(
            &format!("s{seed}-bulk.png"),
            (0..40).map(|_| openai_jobs(json!(jobs.clone()))).collect(),
        );
        refs.push(format!("image: https://cdn.example.com/s{seed}-bulk.png"));
    } else {
        // 1-4 pages on two hosts with 1-3 jobs each (OpenAI fails 15 % of the calls), maybe a
        // poster.
        for i in 0..1 + rng.below(4) {
            let host = if rng.chance(0.5) {
                "a.example.com"
            } else {
                "b.example.com"
            };
            let url = format!("https://{host}/s{seed}p{i}");
            let mut page = html(&format!("<main><p>Jobs on page {i}</p></main>"));
            if knobs.slow {
                page.chunk_delay_ms = 10_000 + rng.below(15_000);
            }
            sim.pages.serve(&url, page);
            let jobs: Vec<Value> = (0..1 + rng.below(3))
                .map(|j| {
                    let title = format!("Role {i}-{j}");
                    titles.insert(title.clone());
                    json!({"job_title": title, "company_name": "Acme", "team": if j % 2 == 0 {"art"} else {"dev"}})
                })
                .collect();
            let mut replies = Vec::new();
            if knobs.slow {
                for _ in 0..rng.below(5) {
                    replies.push(openai_status(500));
                }
            }
            for _ in 0..40 {
                replies.push(if rng.chance(0.15) {
                    openai_status(500)
                } else {
                    openai_jobs(json!(jobs.clone()))
                });
            }
            sim.openai.on(&format!("Source URL: {url}\\n"), replies);
            refs.push(url);
        }
        if rng.chance(0.5) {
            let jobs = json!([{"job_title": "Poster Role", "company_name": "Acme", "team": "art"}]);
            titles.insert("Poster Role".to_string());
            sim.openai.on(
                &format!("s{seed}.png"),
                (0..40).map(|_| openai_jobs(jobs.clone())).collect(),
            );
            refs.push(format!("image: https://cdn.example.com/s{seed}.png"));
        }
    }
    if knobs.long_429 {
        // Runs of long 429s between successes, on every channel post.
        let mut posts = Vec::new();
        for _ in 0..12 {
            for _ in 0..rng.below(6) {
                posts.push(discord_json(200, json!({"id": "1", "channel_id": "1"})));
            }
            for _ in 0..rng.below(8) {
                posts.push(discord_json(
                    429,
                    json!({"message": "You are being rate limited.", "retry_after": 12.5, "global": false}),
                ));
            }
        }
        sim.discord
            .inner
            .script(HttpMethod::Post, "/channels/", posts);
    } else if knobs.discord_faults {
        let posts = (0..rng.below(10))
            .map(|_| match rng.below(5) {
                0 | 1 => discord_json(502, json!({"message": "bad gateway", "code": 0})),
                2 => discord_json(
                    429,
                    json!({"message": "You are being rate limited.", "retry_after": 12.5, "global": false}),
                ),
                3 => discord_json(
                    429,
                    json!({"message": "You are being rate limited.", "retry_after": 1.5, "global": false}),
                ),
                _ => discord_json(200, json!({"id": "1", "channel_id": "1"})),
            })
            .collect();
        sim.discord
            .inner
            .script(HttpMethod::Post, "/channels/", posts);
        let gets = (0..rng.below(3))
            .map(|_| discord_json(500, json!({"message": "oops", "code": 0})))
            .collect();
        sim.discord
            .inner
            .script(HttpMethod::Get, "/channels/", gets);
    }
    if knobs.rl_storm > 0.0 && rng.chance(knobs.rl_storm) {
        let ok_first = if knobs.many_jobs {
            rng.below(30)
        } else {
            rng.below(4)
        };
        let storm = 5 + rng.below(5);
        let mut posts: Vec<DiscordReply> = (0..ok_first)
            .map(|_| discord_json(200, json!({"id": "1", "channel_id": "1"})))
            .collect();
        for _ in 0..storm {
            let after = 11 + rng.below(20);
            posts.push(discord_json(
                429,
                json!({"message": "You are being rate limited.", "retry_after": after as f64 + 0.5, "global": false}),
            ));
        }
        sim.discord
            .inner
            .script(HttpMethod::Post, "/channels/", posts);
    }
    // The longest wait a continuation may be sent with (a 429's retry_after).
    let mut longest_retry_ms = 0u64;
    if knobs.rl_persist > 0.0 && rng.chance(knobs.rl_persist) {
        // After a few successes, every channel post gets a 429 whose retry_after outlasts the
        // 180 s lease and stays under twice it.
        let ok_first = if knobs.many_jobs {
            rng.below(30)
        } else {
            rng.below(4)
        };
        let mut posts: Vec<DiscordReply> = (0..ok_first)
            .map(|_| discord_json(200, json!({"id": "1", "channel_id": "1"})))
            .collect();
        for _ in 0..600 {
            let after = knobs.persist_lo + rng.below(knobs.persist_hi - knobs.persist_lo + 1);
            longest_retry_ms = longest_retry_ms.max(after * 1000 + 500);
            posts.push(discord_json(
                429,
                json!({"message": "You are being rate limited.", "retry_after": after as f64 + 0.5, "global": false}),
            ));
        }
        sim.discord
            .inner
            .script(HttpMethod::Post, "/channels/", posts);
    }
    if knobs.rl_intermittent > 0.0 && rng.chance(knobs.rl_intermittent) {
        // After a few successes, each channel post gets a long 429 or goes through, at random.
        let ok_first = if knobs.many_jobs {
            rng.below(30)
        } else {
            rng.below(4)
        };
        let mut posts: Vec<DiscordReply> = (0..ok_first)
            .map(|_| discord_json(200, json!({"id": "1", "channel_id": "1"})))
            .collect();
        for _ in 0..600 {
            if rng.chance(knobs.intermittent_p) {
                let after = knobs.persist_lo + rng.below(knobs.persist_hi - knobs.persist_lo + 1);
                longest_retry_ms = longest_retry_ms.max(after * 1000 + 500);
                posts.push(discord_json(
                    429,
                    json!({"message": "You are being rate limited.", "retry_after": after as f64 + 0.5, "global": false}),
                ));
            } else {
                posts.push(discord_json(200, json!({"id": "1", "channel_id": "1"})));
            }
        }
        sim.discord
            .inner
            .script(HttpMethod::Post, "/channels/", posts);
    }
    let persistent = knobs.rl_persist > 0.0;
    if knobs.outage > 0.0 && rng.chance(knobs.outage) {
        let windows = 1 + rng.below(3);
        let mut trace = sim.trace.borrow_mut();
        for _ in 0..windows {
            let start = t0() + 20_000 + rng.below(900_000);
            let length = 30_000 + rng.below(120_000);
            trace.outages.push((start, start + length));
        }
    }
    let reference = refs.join(" ");
    let b_delay = rng.below(30_000);
    let slot_b: Rc<RefCell<Option<(String, Value)>>> = Rc::default();
    let (id_a, reply_a, cont_a) = run(&sim.clock, sim.admit(&reference, "42", "tokA"));
    let deliveries = if knobs.concurrent {
        // The first admission's continuation and the second admission run beside the queue
        // work.
        let mut tasks: Vec<Task<'_>> = Vec::new();
        if let Some(c) = cont_a {
            tasks.push(c);
        }
        let slot = slot_b.clone();
        let sim_ref = &sim;
        let reference_b = reference.clone();
        tasks.push(Box::pin(async move {
            sim_ref.clock.sleep(b_delay).await;
            let (id, reply, cont) = sim_ref.admit(&reference_b, "43", "tokB").await;
            *slot.borrow_mut() = Some((id, reply));
            if let Some(c) = cont {
                c.await;
            }
        }));
        sim.run_all(tasks)
    } else {
        if let Some(c) = cont_a {
            run(&sim.clock, c);
        }
        sim.clock.advance(b_delay);
        let (id, reply, cont) = run(&sim.clock, sim.admit(&reference, "43", "tokB"));
        *slot_b.borrow_mut() = Some((id, reply));
        if let Some(c) = cont {
            run(&sim.clock, c);
        }
        sim.run_all(Vec::new())
    };
    let (id_b, reply_b) = slot_b.borrow().clone().expect("B admitted");

    let trace = sim.trace.borrow();
    // Requests the DLQ gave up, or may have left open (a dropped dead letter): their posted
    // jobs may never have been committed.
    let gave_up: BTreeSet<String> = [&id_a, &id_b]
        .into_iter()
        .filter(|id| {
            sim.logs.contains(&format!("🪦 Gave up on request {id}"))
                || trace.store_gave_up.contains(id.as_str())
                || trace.dlq_dropped.contains(id.as_str())
        })
        .map(|id| nonce_rid(&snowflake::nonce(id, 0)).to_string())
        .collect();
    // Jobs skipped as poison: (request part of the nonce, seq).
    let poisoned: BTreeSet<(String, u32)> = [&id_a, &id_b]
        .into_iter()
        .flat_map(|id| {
            let rid = nonce_rid(&snowflake::nonce(id, 0)).to_string();
            sim.logs
                .lines()
                .into_iter()
                .filter_map(|l| {
                    let rest = l.strip_prefix("🧨 Skipped job ")?;
                    let (seq, tail) = rest.split_once(" of request ")?;
                    tail.starts_with(id.as_str())
                        .then(|| seq.parse().ok())
                        .flatten()
                })
                .map(move |seq| (rid.clone(), seq))
                .collect::<Vec<_>>()
        })
        .collect();
    let mut by_title: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut uncertain: BTreeSet<String> = BTreeSet::new();
    let mut maybe_uncommitted: BTreeSet<String> = BTreeSet::new();
    for post in &trace.posts {
        let rid = nonce_rid(&post.nonce).to_string();
        let title = bare(&post.title);
        if trace.uncertain.contains(&post.nonce) || gave_up.contains(&rid) {
            uncertain.insert(title.clone());
        }
        if let Some(seq) = seq_of(&post.nonce) {
            if poisoned.contains(&(rid.clone(), seq)) {
                maybe_uncommitted.insert(title.clone());
            }
        }
        by_title.entry(title).or_default().insert(rid);
    }
    let patches_of = |token: &str| -> Vec<Value> {
        sim.discord
            .inner
            .requests
            .borrow()
            .iter()
            .filter(|r| r.method == HttpMethod::Patch && r.path.contains(&format!("/{token}/")))
            .map(|r| serde_json::from_str(r.body.as_deref().unwrap()).unwrap())
            .collect()
    };
    let mut total_sources = 0i64;
    let mut undone = 0;
    let mut exhausted = 0;
    let mut open_dropped = 0;
    let mut undo_failed = 0;
    for (id, reply, token, user) in [
        (&id_a, &reply_a, "tokA", "42"),
        (&id_b, &reply_b, "tokB", "43"),
    ] {
        let state = sim
            .store
            .store
            .sql()
            .exec(
                "SELECT state, sources_total FROM requests WHERE id = ?",
                &[id.as_str().into()],
            )
            .unwrap()
            .rows
            .first()
            .map(|r| {
                total_sources += r[1].as_i64().unwrap_or(0);
                r[0].as_str().unwrap_or("").to_string()
            })
            .unwrap_or_default();
        let stamps = count(
            &sim,
            "SELECT COUNT(*) FROM rate_stamps WHERE user_id = ?",
            &[user.into()],
        );
        let my_rid = nonce_rid(&snowflake::nonce(id, 0)).to_string();
        let posted_titles: BTreeSet<String> = by_title
            .iter()
            .filter(|(_, rids)| rids.contains(&my_rid))
            .map(|(t, _)| t.clone())
            .collect();
        let patches = patches_of(token);
        // Liveness: closed, or undone at admission after a "not started" card.
        if state.is_empty() {
            undone += 1;
            if reply["type"] != 4 {
                anomalies.push(format!(
                    "request {id} vanished after a type {} reply",
                    reply["type"]
                ));
            }
            if !posted_titles.is_empty() || !patches.is_empty() {
                anomalies.push(format!(
                    "undone request {id} posted {} job(s) and sent {} PATCH(es)",
                    posted_titles.len(),
                    patches.len()
                ));
            }
            if stamps != 0 {
                anomalies.push(format!(
                    "undone request {id}: user {user} still has {stamps} rate stamp(s)"
                ));
            }
            continue;
        }
        if stamps != 1 {
            anomalies.push(format!(
                "request {id} ({state}): user {user} has {stamps} rate stamp(s), expected 1"
            ));
        }
        // A dead letter that Queues dropped after its DLQ deliveries ran out: its retry was
        // never sent, or no consumer saw its give-up (documented residual).
        let dropped = trace.dlq_dropped.contains(id.as_str());
        if state != "closed" {
            // The queues are empty: nothing is left to finish the request. A request whose five
            // admission undos all failed (a Store outage) stays until the GC (documented).
            if dropped {
                exhausted += 1;
                open_dropped += 1;
            } else if sim.logs.contains(&format!(
                "🚫 Could not release the admission of interaction {id}"
            )) {
                undo_failed += 1;
            } else {
                anomalies.push(format!(
                    "request {id} is left '{state}' with no message to finish it (reply type {})",
                    reply["type"]
                ));
            }
            continue;
        }
        // Every closed request sends a summary, unless it says why it could not: the token
        // expired, or the DLQ gave the request up (F10).
        if sim
            .logs
            .contains(&format!("🧾 Summary for interaction {id} not delivered"))
            || sim.logs.contains(&format!("🪦 Gave up on request {id}"))
        {
            continue;
        }
        let Some(last) = patches.last() else {
            if dropped && trace.store_gave_up.contains(id.as_str()) {
                exhausted += 1;
            } else {
                anomalies.push(format!(
                    "request {id} (reply type {}) closed with {} posted job(s), no summary and no reason logged",
                    reply["type"],
                    posted_titles.len()
                ));
            }
            continue;
        };
        if last["embeds"][0]["title"] == "⏳ Job posting in progress" {
            anomalies.push(format!(
                "request {id}: the interim message is the last PATCH"
            ));
            continue;
        }
        let (listed, notes) = summary_of(last);
        if !listed.is_subset(&posted_titles) {
            anomalies.push(format!(
                "request {id} lists {listed:?} but posted {posted_titles:?}"
            ));
        }
        // A posted job missing from the summary must be reported: by name (its re-post after a
        // crash failed: the bot cannot know it went out) or by a poison line (one per job).
        let mut poison_lines = notes.matches("Couldn't post a job from").count();
        let truncated = notes.len() >= 1_000 || notes.contains('…');
        let mut unexplained = Vec::new();
        for t in posted_titles.difference(&listed) {
            if notes.contains(&format!("Failed to post `{t}`")) {
                continue;
            }
            if poison_lines > 0 {
                poison_lines -= 1;
                continue;
            }
            unexplained.push(t.clone());
        }
        if !unexplained.is_empty() && !truncated {
            anomalies.push(format!(
                "request {id} posted {unexplained:?} but its summary neither lists nor reports them"
            ));
        }
    }
    // Cross-request dedupe: a job is posted by one request at most, except the accepted
    // residual: posted by a delivery that could not commit it, skipped as poison (or its
    // request given up by the DLQ before it was committed), and posted again by the other
    // request once its reservation was stale (15 min).
    let mut residuals = 0;
    for (title, rids) in &by_title {
        if rids.len() < 2 {
            continue;
        }
        let first_of = |rid: &str| {
            trace
                .posts
                .iter()
                .filter(|p| bare(&p.title) == *title && nonce_rid(&p.nonce) == rid)
                .min_by_key(|p| p.at_ms)
                .cloned()
        };
        let mut firsts: Vec<Post> = rids.iter().filter_map(|r| first_of(r)).collect();
        firsts.sort_by_key(|p| p.at_ms);
        let stale_repost = firsts.len() == 2 && {
            let (early, late) = (&firsts[0], &firsts[1]);
            let early_key = (
                nonce_rid(&early.nonce).to_string(),
                seq_of(&early.nonce).unwrap_or(u32::MAX),
            );
            (poisoned.contains(&early_key) || gave_up.contains(&early_key.0))
                && late.at_ms >= early.at_ms + 13 * 60_000
        };
        if stale_repost {
            residuals += 1;
        } else {
            anomalies.push(format!("{title} posted by requests {rids:?}"));
        }
    }
    // Every posted job is committed to the history, except those the bot cannot know about.
    let posted_keys = count(&sim, "SELECT COUNT(*) FROM history WHERE state = 1", &[]) as usize;
    let unknown = uncertain.union(&maybe_uncommitted).count();
    let certain = by_title.len().saturating_sub(unknown);
    if posted_keys < certain || posted_keys > by_title.len() {
        anomalies.push(format!(
            "history has {posted_keys} posted key(s) for {} posted job(s) ({unknown} uncertain)",
            by_title.len()
        ));
    }
    // The daily budget counts the sources of the requests that exist (undone ones released).
    let budget = count(&sim, "SELECT COALESCE(SUM(sources), 0) FROM budget", &[]);
    if budget != total_sources {
        anomalies.push(format!(
            "budget counts {budget} source(s) for {total_sources} admitted"
        ));
    }
    let orphans = count(
        &sim,
        "SELECT (SELECT COUNT(*) FROM sources WHERE request_id NOT IN (SELECT id FROM requests)) + (SELECT COUNT(*) FROM pages WHERE request_id NOT IN (SELECT id FROM requests))",
        &[],
    );
    if orphans != 0 {
        anomalies.push(format!("{orphans} orphan source/page row(s)"));
    }
    // A bounded stall: a minted lease that no message carries holds the request until it
    // expires (180 s). When dead letters keep their ids, the sender's redelivery takes it back
    // at its `/plan` and the DLQ releases it for a dead sender; with new ids, the DLQ cannot
    // tell the dead sender, and its retry waits for the lease. A sender whose dead letter was
    // dropped (its DLQ deliveries ran out, a Store outage for instance) is the documented
    // residual: nothing is left to release the lease.
    let max_phantom = trace.phantoms.iter().map(|(_, d)| *d).max().unwrap_or(0);
    let max_flagged = trace
        .phantoms
        .iter()
        .filter(|(rid, _)| !trace.dlq_dropped.contains(rid))
        .map(|(_, d)| *d)
        .max()
        .unwrap_or(0);
    if !knobs.dlq_new_id && !knobs.dlq_mixed && max_flagged > PHANTOM_LIMIT_MS {
        anomalies.push(format!(
            "a continuation's lease held a request {} s with no message carrying it",
            max_flagged / 1000
        ));
    }
    anomalies.extend(trace.notes.iter().cloned());
    // A request without progress for long, outside Store outages: something waits for nothing
    // (a dead letter dropped after its DLQ deliveries ran out is the documented residual). A
    // backlog delays the message that brings the next progress by up to `deliver_late_ms`.
    let mut max_gap = 0u64;
    let stuck_limit = STUCK_LIMIT_MS.max(longest_retry_ms + 90_000) + knobs.deliver_late_ms;
    for (rid, from, to) in &trace.long_gaps {
        if trace.dlq_dropped.contains(rid.as_str()) {
            continue;
        }
        let overlap: u64 = trace
            .outages
            .iter()
            .map(|(a, b)| (*b).min(*to).saturating_sub((*a).max(*from)))
            .sum();
        let gap = (to - from).saturating_sub(overlap);
        max_gap = max_gap.max(gap);
        if gap > stuck_limit {
            anomalies.push(format!(
                "request {rid} made no progress for {} s (t={}..{} s, {} s of Store outage)",
                gap / 1000,
                from.saturating_sub(t0()) / 1000,
                to.saturating_sub(t0()) / 1000,
                overlap / 1000
            ));
        }
    }
    // STR-N13 holds per request since its last post (F6 step 4): the dispatch gives up at the
    // MAX_STALLS-th rate-limit window without a post, whichever finalizes met the 429s, and
    // never before. More windows than that is a rate-limit livelock (the count was lost between
    // finalizes, or restarted without a post: a poison skip, a duplicate); a give-up after fewer
    // is a stall counted twice (a 429 met again in its window, after a take-back or a lost step
    // answer). `stall_run` is the most rate-limited handovers of one request at one job.
    let mut stall_run = 0u32;
    let mut runs: BTreeMap<&str, (i64, u32)> = BTreeMap::new();
    for h in &trace.handovers {
        let run = runs.entry(h.rid.as_str()).or_insert((-1, 0));
        if run.0 != h.after {
            *run = (h.after, 0);
        }
        let stall = h.stall == Some(true)
            || (h.stall.is_none() && h.saw_429 && !h.posted && h.before == h.after);
        if stall {
            run.1 += 1;
            stall_run = stall_run.max(run.1);
        }
    }
    let mut windows_max = 0u32;
    for id in [&id_a, &id_b] {
        let (_, _, max) = stall_windows(&trace.handovers, id);
        windows_max = windows_max.max(max);
        if max > MAX_STALLS {
            anomalies.push(format!(
                "request {id} met {max} rate-limit windows without a post (the give-up comes after {MAX_STALLS}): a livelock"
            ));
        }
    }
    for (rid, at, posts) in &trace.rl_giveups {
        let (kept, count, _) = stall_windows(&trace.handovers[..*at], rid);
        let count = if kept == *posts { count } else { 0 };
        if count < MAX_STALLS {
            anomalies.push(format!(
                "rate-limited give-up of {rid} after {count} rate-limit window(s) since its last post"
            ));
        }
    }
    // A persistently rate-limited request closes within a bound after its first 429: the
    // windows of the give-up, with room for the lease and the retries of each.
    let mut rl_close_max = 0u64;
    if persistent {
        let bound = (u64::from(MAX_STALLS) + 2) * (longest_retry_ms + 240_000) + 15 * 60_000;
        for r in sim
            .store
            .store
            .sql()
            .exec("SELECT id, closed_ms FROM requests", &[])
            .unwrap()
            .rows
        {
            let id = r[0].as_str().unwrap_or("").to_string();
            let Some(first) = trace.first_429.get(&id).copied() else {
                continue;
            };
            let closed = r[1].as_i64().map_or(sim.clock.now(), |c| c as u64);
            let span = closed.saturating_sub(first);
            rl_close_max = rl_close_max.max(span);
            if span > bound && !trace.dlq_dropped.contains(&id) {
                anomalies.push(format!(
                    "request {id} closed {} s after its first 429 (bound {} s)",
                    span / 1000,
                    bound / 1000
                ));
            }
        }
    }
    // The budget of each UTC day counts the sources of the requests admitted that day that
    // still exist, and no meter is below 0.
    let mut expected_days: BTreeMap<String, i64> = BTreeMap::new();
    for r in sim
        .store
        .store
        .sql()
        .exec("SELECT admitted_ms, sources_total FROM requests", &[])
        .unwrap()
        .rows
    {
        let Some(at) = r[0].as_i64() else {
            anomalies.push("a request without admitted_ms".to_string());
            continue;
        };
        *expected_days
            .entry(la_commu_core::budget::day_key(at as u64))
            .or_default() += r[1].as_i64().unwrap_or(0);
    }
    let actual_days: BTreeMap<String, i64> = sim
        .store
        .store
        .sql()
        .exec("SELECT day, sources FROM budget", &[])
        .unwrap()
        .rows
        .iter()
        .map(|r| {
            (
                r[0].as_str().unwrap_or("").to_string(),
                r[1].as_i64().unwrap_or(0),
            )
        })
        .collect();
    let negative = count(
        &sim,
        "SELECT COUNT(*) FROM budget WHERE sources < 0 OR rows_est < 0",
        &[],
    );
    if negative != 0 {
        anomalies.push(format!("{negative} budget row(s) below 0"));
    }
    let days: BTreeSet<&String> = expected_days.keys().chain(actual_days.keys()).collect();
    for day in days {
        let e = expected_days.get(day).copied().unwrap_or(0);
        let a = actual_days.get(day).copied().unwrap_or(0);
        if e != a {
            anomalies.push(format!(
                "the budget of {day} counts {a} source(s), {e} admitted that day still exist"
            ));
        }
    }
    // Busy copies stay few while a holder lives: the Store keeps one waiting per request, so
    // their chains cannot multiply (each busy delivery that came back used to add one, and the
    // copies of a request kept open by faults grew geometrically).
    let copies_max = trace.copies_live.values().copied().max().unwrap_or(0);
    for (rid, n) in &trace.copies_live {
        if *n > knobs.copy_bound {
            anomalies.push(format!(
                "request {rid} had {n} busy copies queued or running at once (bound {})",
                knobs.copy_bound
            ));
        }
    }
    // Nothing multiplies the deliveries of a request either: the most of its finalize
    // deliveries within any 10 minutes, and in the whole run.
    let mut dlv10_max = 0usize;
    let mut req_dlv_max = 0usize;
    for (rid, starts) in &trace.finalize_starts {
        req_dlv_max = req_dlv_max.max(starts.len());
        let mut from = 0;
        let mut most = 0;
        for (i, at) in starts.iter().enumerate() {
            while starts[from] + 600_000 < *at {
                from += 1;
            }
            most = most.max(i + 1 - from);
        }
        if most > DELIVERIES_10_MIN_MAX {
            anomalies.push(format!(
                "request {rid} had {most} finalize deliveries within 10 minutes (bound {DELIVERIES_10_MIN_MAX})"
            ));
        }
        dlv10_max = dlv10_max.max(most);
    }
    if let Some(stopped) = &trace.stopped {
        anomalies.push(stopped.clone());
    }
    let handovers = sim
        .queues
        .inner
        .sent_messages()
        .iter()
        .filter(|m| matches!(m, Message::Finalize { lease: Some(l), .. } if l.starts_with("cont-")))
        .count();
    let nonces: BTreeSet<&String> = trace.posts.iter().map(|p| &p.nonce).collect();
    let stats = format!(
        "seed={seed} titles={} posts={} nonces={} posted={} uncertain={} keys={posted_keys} reposts={} residuals={residuals} exhausted={exhausted} max_phantom={}s max_gap={}s outages={} undone={undone} handovers={handovers} faults={} mid={} dropped={} timer_fails={} poison={} deliveries={deliveries} t={}s",
        titles.len(),
        trace.posts.len(),
        nonces.len(),
        by_title.len(),
        uncertain.len(),
        trace.reposts,
        max_phantom / 1000,
        max_gap / 1000,
        trace.outages.len(),
        trace.faults,
        trace.mid_hits,
        trace.dropped,
        trace.timer_fails,
        poisoned.len(),
        (sim.clock.now() - t0()) / 1000
    );
    let copy_dlv = |id: &str| trace.copy_deliveries.get(id).copied().unwrap_or(0);
    let stats = format!(
        "{stats} undo_failed={undo_failed} dlq_giveups={} after_progress={} jobs_left={} stall_run={stall_run} windows_max={windows_max} rl_giveups={} rl_close_max={}s copy_dlv={}/{} copies_max={copies_max} req_dlv_max={req_dlv_max} dlv10_max={dlv10_max} open_dropped={open_dropped}",
        trace.dlq_giveups,
        trace.dlq_giveups_after_progress,
        trace.dlq_giveup_jobs_left,
        trace.rl_giveups.len(),
        rl_close_max / 1000,
        copy_dlv(&id_a),
        copy_dlv(&id_b)
    );
    drop(trace);
    Run {
        anomalies,
        residuals,
        exhausted,
        undo_failed,
        stats,
        log: sim.logs.lines(),
    }
}

/// Runs `seeds(profile default)` seeds of every profile; returns the failures (profile, seed,
/// stats, anomalies).
fn sweep(seeds: impl Fn(u64) -> u64) -> Vec<String> {
    let mut failures = Vec::new();
    let only: Option<Vec<String>> = std::env::var("CHAOS_ONLY")
        .ok()
        .map(|v| v.split(',').map(str::to_string).collect());
    let every_run = std::env::var("CHAOS_STATS").is_ok();
    let from: u64 = std::env::var("CHAOS_FROM")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    for (name, knobs, base, default) in PROFILES {
        if only.as_ref().is_some_and(|o| !o.iter().any(|x| x == name)) {
            continue;
        }
        let n = seeds(default);
        let mut bad = 0;
        let mut residuals = 0;
        let mut exhausted = 0;
        let mut undo_failed = 0;
        for seed in base + from..base + from + n {
            let run = scenario(seed, knobs);
            if every_run {
                println!("[{name}] {}", run.stats);
            }
            if run.residuals > 0 {
                residuals += 1;
            }
            if run.exhausted > 0 {
                exhausted += 1;
            }
            if run.undo_failed > 0 {
                undo_failed += 1;
            }
            if !run.anomalies.is_empty() {
                bad += 1;
                failures.push(format!("[{name}] {} :: {:?}", run.stats, run.anomalies));
            }
        }
        println!(
            "[{name}] {bad}/{n} seeds with anomalies, {residuals} with the accepted residual, {exhausted} with a dead letter dropped, {undo_failed} with an admission undo that failed"
        );
    }
    failures
}

fn seeds_from_env() -> Option<u64> {
    std::env::var("CHAOS_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
}

#[test]
fn chaos_sweep() {
    let override_seeds = seeds_from_env();
    let failures = sweep(|default| override_seeds.unwrap_or(default));
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
#[ignore = "long sweep: 300 seeds per profile"]
fn chaos_long_sweep() {
    let n = seeds_from_env().unwrap_or(300);
    let failures = sweep(|_| n);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Seeds that found a defect, replayed on every run: a give-up deleting the reservation of a
/// job a crashed delivery may have posted (`handover+deaths` 20043, `everything+` 21703), or
/// that the delivery posted after moving the cursor (`giveup-hunt` 70172 and 70461,
/// `giveup-hunt-small` 90792 and 90909, `rl-storm` 160764, `rl-storm+new-ids` 180023: double
/// posts); a dead letter that handed over closing the request under its queued continuation
/// (`handover+heavy` 40456); spares used up by one letter delivered again (42299); dead letters
/// of busy copies with new ids closing requests under a running holder, which then posted a job
/// after the close (`heavy-lost+new-ids` 113505, 116264); a busy copy carrying a stale stall
/// count and giving up at once although posts went out (`everything-max` 243372, 244883,
/// 245872); a stall continuation giving up with the count it carried although its sender took
/// the lease back and posted (`v-rl-storm-bulk` 170810, `r3-died-storm+new-ids` 324082 and
/// 326626, `r3-outage+new-ids` 392175 and 396665); busy copies multiplying until the simulation
/// was stopped at 40,000 deliveries (`x4-intermittent-high` 661472); dead letters' retries
/// ending without a copy while the waiting copy had never been sent, which left the request
/// without a message (`heavy-lost+new-ids` 111899, `r3-fork+new-ids` 331963, `x4-heavy-copies`
/// 711027); dead letters' retries sending copies of their own, and each delivery of a spared
/// dead letter sending a retry, until hundreds of copies of a request were queued at once
/// (`z5-ladder-3` 1240757, `z5-copy-storm` 902445); retries that only waited for the waiting
/// copy dying in turn, their dead letters each sending more (`z6-ladder-extreme` 1480209:
/// 4,496 deliveries of one request within 10 minutes; `z6-ladder-extreme-admitted` 1500002:
/// 3,178); 17 busy copies of one request queued at once, past the copy check's first bound,
/// which was the highest count measured until then (`z6-ladder-extreme-admitted` 1507407); a
/// continuation that waited out its `retry_after` and then a backlog's delay taken for a request
/// without progress (`r6-late-copies` 2191452: 827 s; `r6-late-copies-extreme` 2203427: 875 s).
#[test]
fn chaos_pinned_seeds() {
    let mut failures = Vec::new();
    for (name, seed) in [
        ("handover+deaths", 20_043),
        ("everything+", 21_703),
        ("handover+heavy", 40_456),
        ("handover+heavy", 42_299),
        ("giveup-hunt", 70_172),
        ("giveup-hunt", 70_461),
        ("giveup-hunt-small", 90_792),
        ("giveup-hunt-small", 90_909),
        ("rl-storm", 160_764),
        ("rl-storm+new-ids", 180_023),
        ("heavy-lost+new-ids", 113_505),
        ("heavy-lost+new-ids", 116_264),
        ("everything-max", 243_372),
        ("everything-max", 244_883),
        ("everything-max", 245_872),
        ("v-rl-storm-bulk", 170_810),
        ("r3-died-storm+new-ids", 324_082),
        ("r3-died-storm+new-ids", 326_626),
        ("r3-outage+new-ids", 392_175),
        ("r3-outage+new-ids", 396_665),
        ("x4-intermittent-high", 661_472),
        ("heavy-lost+new-ids", 111_899),
        ("r3-fork+new-ids", 331_963),
        ("x4-heavy-copies", 711_027),
        ("z5-ladder-3", 1_240_757),
        ("z5-copy-storm", 902_445),
        ("z6-ladder-extreme", 1_480_209),
        ("z6-ladder-extreme-admitted", 1_500_002),
        ("z6-ladder-extreme-admitted", 1_507_407),
        ("r6-late-copies", 2_191_452),
        ("r6-late-copies-extreme", 2_203_427),
    ] {
        let (_, knobs, _, _) = PROFILES
            .iter()
            .find(|(n, _, _, _)| *n == name)
            .expect("a profile name");
        let run = scenario(seed, *knobs);
        if !run.anomalies.is_empty() {
            failures.push(format!("[{name}] {} :: {:?}", run.stats, run.anomalies));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn chaos_one() {
    let (Ok(name), Ok(seed)) = (std::env::var("CHAOS_PROFILE"), std::env::var("CHAOS_SEED")) else {
        return;
    };
    let (_, knobs, _, _) = PROFILES
        .iter()
        .find(|(n, _, _, _)| *n == name)
        .expect("a profile name");
    let run = scenario(seed.parse().expect("a seed"), *knobs);
    for line in &run.log {
        println!("    log: {line}");
    }
    println!("{} :: {:?}", run.stats, run.anomalies);
}
