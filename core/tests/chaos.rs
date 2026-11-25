//! Chaos simulation: queue invocations interleaved on the virtual clock (up to `parallel` at
//! once), random Store latency, Store and Queue failures before and after their effect, SQL
//! failures in the middle of a route (rolled back like `transactionSync`), killed invocations and
//! lost acks, Discord 5xx and 429s, dead letters with new message ids, lost source messages and
//! crashing timer deliveries. Two `post` requests with the same reference race each other: 1-4
//! pages on two hosts and maybe a poster, or one poster with 30-49 jobs whose dispatch hands over
//! to continuations. Admissions can run beside the queue work (their `wait_until` continuation
//! too) and be older than they look (late summary timers).
//!
//! Checks, live while the simulation runs: a job posted while its poster does not hold the
//! Store's lease, a job posted after its outcome was committed, the same nonce posted again while
//! the delivery that posted it runs on or after it committed, a posted job's commit refused, a
//! summary sent without the lease. After the queues drain: each request closed, or undone at
//! admission after a "not started" card (no post, no PATCH, its rate stamp and budget share
//! released); exactly one rate stamp per admitted member; the daily budget equal to the sources
//! of the requests that exist; no orphan rows; a summary (or a logged reason not to send one:
//! token expired, `🪦 Gave up`) for every closed request, listing only jobs it posted and
//! accounting for each job it posted (listed, reported failed by name, or one per poison line);
//! a job posted by one request at most; the history holding every job posted for certain.
//!
//! One residual is accepted and counted, not flagged (docs/operations.md, "Known residuals"): a
//! job that a delivery posted and could not commit, then skipped as poison after two crashed
//! deliveries, keeps its reservation 15 minutes only, so another request finalized later (at the
//! 2-hour hard stop) can post it again.
//!
//! The sweep is deterministic (seeded). `chaos_sweep` runs a few seeds per profile in a few
//! seconds; `CHAOS_SEEDS=n` sets the count, and `cargo test --release -p la-commu-core --test
//! chaos -- --ignored` runs the long sweep (300 per profile). `CHAOS_PROFILE=name CHAOS_SEED=n
//! cargo test -p la-commu-core --test chaos chaos_one -- --nocapture` replays one run with its
//! log. From the repository root `-p la-commu-core` is needed: the root manifest is a package,
//! so only its own crate's tests are run by default.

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
use la_commu_core::store_api::{DoneKind, StepRequest, StepResponse};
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
    }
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
const PROFILES: [(&str, Knobs, u64, u64); 18] = [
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
];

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
}

impl StoreApi for ChaosStore {
    async fn call(&self, request: StoreHttpRequest) -> Result<StoreHttpResponse, StoreError> {
        let on = self.enabled.get();
        let latency = if on {
            self.rng.below(self.knobs.store_latency + 1)
        } else {
            0
        };
        if latency > 0 {
            self.clock.sleep(latency).await;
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
        let mid = on && self.rng.chance(self.knobs.mid_route);
        if mid {
            self.store.sql().countdown.set(1 + self.rng.below(8) as u32);
        }
        let reply = handle(&self.store, &request, self.clock.now() as i64);
        self.store.sql().countdown.set(0);
        if mid && reply.rollback {
            self.trace.borrow_mut().mid_hits += 1;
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
        if on && self.rng.chance(self.knobs.store_after) {
            self.trace.borrow_mut().faults += 1;
            return Err(StoreError(format!("chaos after {}", request.route)));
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
}

impl QueueApi for ChaosQueues {
    async fn send(
        &self,
        queue: QueueName,
        messages: Vec<OutgoingMessage>,
    ) -> Result<(), QueueError> {
        let on = self.enabled.get();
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
        self.inner.send(queue, kept).await?;
        if on && continuation && self.rng.chance(self.knobs.cont_after) {
            self.trace.borrow_mut().faults += 1;
            return Err(QueueError("chaos after the continuation's send".into()));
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
        let clock = Clock::new(START_MS);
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
            },
            store: ChaosStore {
                store,
                clock: clock.clone(),
                rng: rng.clone(),
                knobs,
                enabled: enabled.clone(),
                trace: trace.clone(),
                flight: None,
            },
            queues: ChaosQueues {
                inner: FakeQueues::new(clock.clone()),
                rng: rng.clone(),
                knobs,
                enabled,
                trace: trace.clone(),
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

    /// The ports of one invocation (`flight`), with the finalize's request and lease.
    fn ctx(&self, flight: Option<u64>, who: Option<(String, String)>) -> Ctx<ChaosRt> {
        let mut discord = self.discord.clone();
        discord.who = flight.zip(who).map(|(f, (rid, lease))| (f, rid, lease));
        let mut store = self.store.clone();
        store.flight = flight;
        Ctx {
            config: self.config.clone(),
            page: self.pages.clone(),
            openai: self.openai.clone(),
            discord,
            store,
            queues: self.queues.clone(),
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
        let ctx = self.ctx(None, None);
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
        let max = if q.dlq { 2 } else { 4 };
        let mut again = q;
        if again.attempts > max {
            if !again.dlq {
                again.dlq = true;
                again.attempts = 0;
                again.due_ms = self.clock.now();
                if self.knobs.dlq_new_id {
                    again.id = format!("{}-dlq", again.id);
                }
                self.queues.inner.pending.borrow_mut().push_back(again);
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
        while flights.len() < self.knobs.parallel {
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
            assert!(*deliveries < 40_000, "message loop");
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
            let ctx = self.ctx(Some(flight), who);
            let body = q.body.clone();
            let invocation =
                Box::pin(async move { flow::consume(&ctx, queue, &body, &meta).await });
            flights.push((q, flight, invocation));
        }
    }

    /// Runs `tasks` (admissions and their continuations) and every message to completion, with
    /// up to `parallel` invocations in flight.
    fn run_all<'a>(&'a self, mut tasks: Vec<Task<'a>>) -> u64 {
        let mut flights: Vec<Flight> = Vec::new();
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut deliveries = 0u64;
        for _ in 0..10_000_000u64 {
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
                    Poll::Pending if self.rng.chance(self.knobs.kill) => {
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
    stats: String,
    log: Vec<String>,
}

fn count(sim: &Sim, sql: &str, params: &[SqlValue]) -> i64 {
    sim.store.store.sql().exec(sql, params).unwrap().rows[0][0]
        .as_i64()
        .unwrap_or(-1)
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
    if knobs.discord_faults {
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
    let gave_up: BTreeSet<String> = [&id_a, &id_b]
        .into_iter()
        .filter(|id| sim.logs.contains(&format!("🪦 Gave up on request {id}")))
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
        if state != "closed" {
            anomalies.push(format!(
                "request {id} ended in state '{state}' (reply type {})",
                reply["type"]
            ));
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
            anomalies.push(format!(
                "request {id} (reply type {}) closed with {} posted job(s), no summary and no reason logged",
                reply["type"],
                posted_titles.len()
            ));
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
    // residual: posted by a delivery that could not commit it, skipped as poison, and posted
    // again by the other request once its reservation was stale (15 min).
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
            poisoned.contains(&early_key) && late.at_ms >= early.at_ms + 13 * 60_000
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
    anomalies.extend(trace.notes.iter().cloned());
    let handovers = sim
        .queues
        .inner
        .sent_messages()
        .iter()
        .filter(|m| matches!(m, Message::Finalize { lease: Some(l), .. } if l.starts_with("cont-")))
        .count();
    let nonces: BTreeSet<&String> = trace.posts.iter().map(|p| &p.nonce).collect();
    let stats = format!(
        "seed={seed} titles={} posts={} nonces={} posted={} uncertain={} keys={posted_keys} reposts={} residuals={residuals} undone={undone} handovers={handovers} faults={} mid={} dropped={} timer_fails={} poison={} deliveries={deliveries} t={}s",
        titles.len(),
        trace.posts.len(),
        nonces.len(),
        by_title.len(),
        uncertain.len(),
        trace.reposts,
        trace.faults,
        trace.mid_hits,
        trace.dropped,
        trace.timer_fails,
        poisoned.len(),
        (sim.clock.now() - START_MS) / 1000
    );
    drop(trace);
    Run {
        anomalies,
        residuals,
        stats,
        log: sim.logs.lines(),
    }
}

/// Runs `seeds(profile default)` seeds of every profile; returns the failures (profile, seed,
/// stats, anomalies).
fn sweep(seeds: impl Fn(u64) -> u64) -> Vec<String> {
    let mut failures = Vec::new();
    for (name, knobs, base, default) in PROFILES {
        let n = seeds(default);
        let mut bad = 0;
        let mut residuals = 0;
        for seed in base..base + n {
            let run = scenario(seed, knobs);
            if run.residuals > 0 {
                residuals += 1;
            }
            if !run.anomalies.is_empty() {
                bad += 1;
                failures.push(format!("[{name}] {} :: {:?}", run.stats, run.anomalies));
            }
        }
        println!("[{name}] {bad}/{n} seeds with anomalies, {residuals} with the accepted residual");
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
