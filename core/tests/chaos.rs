//! Chaos simulation: queue invocations interleaved on the virtual clock (up to `parallel` at
//! once), random Store latency, Store and Queue failures before and after their effect, killed
//! invocations and lost acks, Discord 5xx and 429s. Two `post` requests with the same reference
//! (1-4 pages on two hosts, maybe a poster) race each other. After the queues drain, each run
//! checks liveness, cross-request dedupe, history, duplicate posts and summaries. A job posted by
//! a delivery that died before its commit, whose re-post under the same nonce then failed, or by
//! a request the DLQ gave up on, is "uncertain": the bot cannot know it went out, so it may be
//! reported as failed and stay out of the history (its reservation keeps other requests from
//! posting it).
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
use la_commu_core::snowflake::{self, DISCORD_EPOCH_MS};
use la_commu_core::store::Store;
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
#[derive(Clone, Copy, Default)]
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
}

impl Knobs {
    /// A job can be posted twice under one nonce only when a delivery dies between the post and
    /// its commit (a kill, or a Store call that fails before it applies); Discord's `nonce`
    /// covers that window.
    fn allows_same_nonce_reposts(&self) -> bool {
        self.kill > 0.0 || self.store_before > 0.0
    }
}

const PROFILES: [(&str, Knobs, u64); 10] = [
    (
        "calm",
        Knobs {
            store_before: 0.0,
            store_after: 0.0,
            store_latency: 300,
            queue_before: 0.0,
            queue_after: 0.0,
            kill: 0.0,
            lost_ack: 0.0,
            parallel: 4,
            discord_faults: false,
            slow: false,
        },
        0,
    ),
    (
        "store-faults",
        Knobs {
            store_before: 0.05,
            store_after: 0.05,
            store_latency: 500,
            queue_before: 0.0,
            queue_after: 0.0,
            kill: 0.0,
            lost_ack: 0.0,
            parallel: 4,
            discord_faults: false,
            slow: false,
        },
        1_000,
    ),
    (
        "queue-faults",
        Knobs {
            store_before: 0.0,
            store_after: 0.0,
            store_latency: 500,
            queue_before: 0.08,
            queue_after: 0.08,
            kill: 0.0,
            lost_ack: 0.05,
            parallel: 4,
            discord_faults: false,
            slow: false,
        },
        2_000,
    ),
    (
        "kills",
        Knobs {
            store_before: 0.0,
            store_after: 0.0,
            store_latency: 500,
            queue_before: 0.0,
            queue_after: 0.0,
            kill: 0.01,
            lost_ack: 0.0,
            parallel: 4,
            discord_faults: false,
            slow: false,
        },
        3_000,
    ),
    (
        "everything",
        Knobs {
            store_before: 0.03,
            store_after: 0.03,
            store_latency: 800,
            queue_before: 0.03,
            queue_after: 0.03,
            kill: 0.005,
            lost_ack: 0.03,
            parallel: 6,
            discord_faults: true,
            slow: false,
        },
        4_000,
    ),
    (
        "discord",
        Knobs {
            store_before: 0.0,
            store_after: 0.0,
            store_latency: 300,
            queue_before: 0.0,
            queue_after: 0.0,
            kill: 0.0,
            lost_ack: 0.0,
            parallel: 4,
            discord_faults: true,
            slow: false,
        },
        5_000,
    ),
    (
        "slow",
        Knobs {
            store_before: 0.01,
            store_after: 0.01,
            store_latency: 300,
            queue_before: 0.01,
            queue_after: 0.01,
            kill: 0.002,
            lost_ack: 0.01,
            parallel: 4,
            discord_faults: true,
            slow: true,
        },
        6_000,
    ),
    (
        "discord+lost-ack",
        Knobs {
            store_before: 0.0,
            store_after: 0.0,
            store_latency: 300,
            queue_before: 0.0,
            queue_after: 0.0,
            kill: 0.0,
            lost_ack: 0.10,
            parallel: 4,
            discord_faults: true,
            slow: false,
        },
        7_000,
    ),
    (
        "discord+kills",
        Knobs {
            store_before: 0.0,
            store_after: 0.0,
            store_latency: 300,
            queue_before: 0.0,
            queue_after: 0.0,
            kill: 0.02,
            lost_ack: 0.0,
            parallel: 4,
            discord_faults: true,
            slow: false,
        },
        8_000,
    ),
    (
        "discord+queue-after",
        Knobs {
            store_before: 0.0,
            store_after: 0.0,
            store_latency: 300,
            queue_before: 0.0,
            queue_after: 0.10,
            kill: 0.0,
            lost_ack: 0.0,
            parallel: 4,
            discord_faults: true,
            slow: false,
        },
        9_000,
    ),
];

/// The Store over the real SQLite logic, with latency and failures before or after the route.
#[derive(Clone)]
struct ChaosStore {
    store: Rc<Store<Sqlite>>,
    clock: Clock,
    rng: Rng,
    knobs: Knobs,
    enabled: Rc<Cell<bool>>,
    faults: Rc<Cell<u32>>,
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
            self.faults.set(self.faults.get() + 1);
            return Err(StoreError(format!("chaos before {}", request.route)));
        }
        let reply = handle(&self.store, &request, self.clock.now() as i64);
        let latency = if on {
            self.rng.below(self.knobs.store_latency + 1)
        } else {
            0
        };
        if latency > 0 {
            self.clock.sleep(latency).await;
        }
        if on && self.rng.chance(self.knobs.store_after) {
            self.faults.set(self.faults.get() + 1);
            return Err(StoreError(format!("chaos after {}", request.route)));
        }
        Ok(StoreHttpResponse {
            status: reply.status,
            body: reply.body,
        })
    }
}

/// Queues that fail before the send, or report an error after it succeeded.
#[derive(Clone)]
struct ChaosQueues {
    inner: FakeQueues,
    rng: Rng,
    knobs: Knobs,
    enabled: Rc<Cell<bool>>,
    faults: Rc<Cell<u32>>,
}

impl QueueApi for ChaosQueues {
    async fn send(
        &self,
        queue: QueueName,
        messages: Vec<OutgoingMessage>,
    ) -> Result<(), QueueError> {
        let on = self.enabled.get();
        if on && self.rng.chance(self.knobs.queue_before) {
            self.faults.set(self.faults.get() + 1);
            return Err(QueueError("chaos before send".into()));
        }
        self.inner.send(queue, messages).await?;
        if on && self.rng.chance(self.knobs.queue_after) {
            self.faults.set(self.faults.get() + 1);
            return Err(QueueError("chaos after send".into()));
        }
        Ok(())
    }
}

/// Discord, recording every channel post that succeeded, and the nonces of failed posts.
#[derive(Clone)]
struct ChaosDiscord {
    inner: FakeDiscord,
    ok_posts: Rc<RefCell<Vec<Value>>>,
    /// Nonces whose post failed after the same nonce had been posted: the job is in the
    /// channel, but its delivery died before the commit and the re-post failed, so the bot
    /// cannot know it went out (it reports the failure and keeps the reservation).
    uncertain: Rc<RefCell<BTreeSet<String>>>,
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
                    self.ok_posts.borrow_mut().push(body);
                }
                _ => {
                    let posted = self
                        .ok_posts
                        .borrow()
                        .iter()
                        .any(|p| p["nonce"].as_str() == Some(nonce.as_str()));
                    if posted {
                        self.uncertain.borrow_mut().insert(nonce);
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
}

type Flight = (Queued, Pin<Box<dyn Future<Output = Disposition>>>);

impl Sim {
    fn new(seed: u64, knobs: Knobs) -> Sim {
        let clock = Clock::new(START_MS);
        let rng = Rng::new(seed);
        let discord = FakeDiscord::default();
        discord.add_channel("1", GUILD, "art-jobs");
        discord.add_channel("2", GUILD, "dev-jobs");
        let enabled = Rc::new(Cell::new(true));
        let faults = Rc::new(Cell::new(0));
        Sim {
            pages: FakePages::new(clock.clone()),
            openai: FakeOpenAi::default(),
            discord: ChaosDiscord {
                inner: discord,
                ok_posts: Rc::default(),
                uncertain: Rc::default(),
            },
            store: ChaosStore {
                store: Rc::new(new_store()),
                clock: clock.clone(),
                rng: rng.clone(),
                knobs,
                enabled: enabled.clone(),
                faults: faults.clone(),
            },
            queues: ChaosQueues {
                inner: FakeQueues::new(clock.clone()),
                rng: rng.clone(),
                knobs,
                enabled,
                faults,
            },
            logs: Logs::default(),
            isolate: Rc::default(),
            config: Rc::new(test_config(&[])),
            clock,
            rng,
            knobs,
            next_seq: Cell::new(1),
        }
    }

    fn ctx(&self) -> Ctx<ChaosRt> {
        Ctx {
            config: self.config.clone(),
            page: self.pages.clone(),
            openai: self.openai.clone(),
            discord: self.discord.clone(),
            store: self.store.clone(),
            queues: self.queues.clone(),
            timer: self.clock.clone(),
            log: self.logs.clone(),
            isolate: self.isolate.clone(),
        }
    }

    fn snowflake(&self) -> String {
        let seq = self.next_seq.get();
        self.next_seq.set(seq + 1);
        (((self.clock.now() - DISCORD_EPOCH_MS) << 22) | seq).to_string()
    }

    /// `/jobbot post` by `user`; runs the admission's continuation (`wait_until`) too.
    fn post(&self, reference: &str, user: &str, token: &str) -> (String, Value) {
        let id = self.snowflake();
        let payload = json!({
            "id": id, "application_id": APP, "type": 2, "token": token, "guild_id": GUILD,
            "member": {"user": {"id": user, "username": format!("user{user}"), "discriminator": "0"}, "permissions": "2048"},
            "data": {"name": "jobbot", "options": [{"type": 1, "name": "post", "options": [{"name": "reference", "type": 3, "value": reference}]}]}
        });
        let ctx = self.ctx();
        let raw = payload.to_string();
        let received = self.clock.now();
        let mut reply = run(
            &self.clock,
            admission::handle_interaction(&ctx, raw.as_bytes(), received),
        );
        if let Some(continuation) = reply.continuation.take() {
            run(&self.clock, continuation);
        }
        (id, serde_json::from_str(&reply.reply.body).unwrap())
    }

    fn retry_or_dlq(&self, q: Queued, delay_s: u32) {
        let max = if q.dlq { 2 } else { 4 };
        let mut again = q;
        if again.attempts > max {
            if !again.dlq {
                again.dlq = true;
                again.attempts = 0;
                again.due_ms = self.clock.now();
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
            assert!(*deliveries < 20_000, "message loop");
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
            let ctx = self.ctx();
            let body = q.body.clone();
            let invocation =
                Box::pin(async move { flow::consume(&ctx, queue, &body, &meta).await });
            flights.push((q, invocation));
        }
    }

    /// Runs every message to completion, with up to `parallel` invocations in flight.
    fn run_all(&self) -> u64 {
        let mut flights: Vec<Flight> = Vec::new();
        let mut cx = Context::from_waker(std::task::Waker::noop());
        let mut deliveries = 0u64;
        for _ in 0..5_000_000u64 {
            self.start_due(&mut flights, &mut deliveries);
            let mut progressed = false;
            let mut i = 0;
            while i < flights.len() {
                match flights[i].1.as_mut().poll(&mut cx) {
                    Poll::Ready(disposition) => {
                        let (q, _) = flights.remove(i);
                        self.settle(q, disposition);
                        progressed = true;
                    }
                    Poll::Pending if self.rng.chance(self.knobs.kill) => {
                        // The invocation dies at this await (CPU kill, eviction): redelivered.
                        let (q, invocation) = flights.remove(i);
                        drop(invocation);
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
                    return deliveries;
                }
            }
        }
        panic!("simulation did not finish");
    }
}

/// The request id part of a nonce (`lc{base36 rid}-{base36 seq}`).
fn nonce_rid(nonce: &str) -> &str {
    nonce.split('-').next().unwrap_or("")
}

struct Run {
    anomalies: Vec<String>,
    stats: String,
    log: Vec<String>,
}

fn scenario(seed: u64, knobs: Knobs) -> Run {
    let sim = Sim::new(seed, knobs);
    let rng = sim.rng.clone();
    let mut anomalies = Vec::new();
    // 1-4 pages on two hosts with 1-3 jobs each (OpenAI fails 15 % of the calls), maybe a poster.
    let mut refs = Vec::new();
    let mut titles = BTreeSet::new();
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
    let (id_a, reply_a) = sim.post(&reference, "42", "tokA");
    sim.clock.advance(rng.below(30_000));
    let (id_b, reply_b) = sim.post(&reference, "43", "tokB");
    let deliveries = sim.run_all();

    let ok_posts = sim.discord.ok_posts.borrow().clone();
    let uncertain_nonces = sim.discord.uncertain.borrow().clone();
    // A request the DLQ gave up on (F10) was closed where it stood: the job it posted last may
    // have missed its commit (its reservation still holds it back elsewhere).
    let gave_up: BTreeSet<String> = [&id_a, &id_b]
        .into_iter()
        .filter(|id| sim.logs.contains(&format!("🪦 Gave up on request {id}")))
        .map(|id| nonce_rid(&snowflake::nonce(id, 0)).to_string())
        .collect();
    let mut by_title: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut nonces: BTreeMap<String, usize> = BTreeMap::new();
    let mut uncertain: BTreeSet<String> = BTreeSet::new();
    for post in &ok_posts {
        let title = post["embeds"][0]["title"]
            .as_str()
            .unwrap_or("")
            .to_string();
        let nonce = post["nonce"].as_str().unwrap_or("").to_string();
        if uncertain_nonces.contains(&nonce) || gave_up.contains(nonce_rid(&nonce)) {
            uncertain.insert(title.chars().skip_while(|c| !c.is_alphabetic()).collect());
        }
        by_title
            .entry(title)
            .or_default()
            .insert(nonce_rid(&nonce).to_string());
        *nonces.entry(nonce).or_default() += 1;
    }
    let poison = sim.logs.count("🧨");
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
    for (id, reply, token) in [(&id_a, &reply_a, "tokA"), (&id_b, &reply_b, "tokB")] {
        let state = sim
            .store
            .store
            .sql()
            .exec(
                &format!("SELECT state FROM requests WHERE id = '{id}'"),
                &[],
            )
            .unwrap()
            .rows
            .first()
            .and_then(|r| r[0].as_str().map(str::to_string))
            .unwrap_or_default();
        let my_rid = nonce_rid(&snowflake::nonce(id, 0)).to_string();
        let posted_by_me: BTreeSet<String> = by_title
            .iter()
            .filter(|(_, rids)| rids.contains(&my_rid))
            .map(|(t, _)| t.clone())
            .collect();
        let patches = patches_of(token);
        // Liveness: closed, or undone at admission after a "not started" card.
        if state.is_empty() {
            if reply["type"] != 4 {
                anomalies.push(format!(
                    "request {id} vanished after a type {} reply",
                    reply["type"]
                ));
            }
            if !posted_by_me.is_empty() || !patches.is_empty() {
                anomalies.push(format!(
                    "undone request {id} posted {} job(s) and sent {} PATCH(es)",
                    posted_by_me.len(),
                    patches.len()
                ));
            }
            continue;
        }
        if state != "closed" {
            anomalies.push(format!(
                "request {id} ended in state '{state}' (reply type {})",
                reply["type"]
            ));
        }
        // The last PATCH lists exactly the jobs this request posted, unless the summary could
        // not be sent: the token expired, or the DLQ gave up on the request (F10: a finalize
        // dead-lettered twice closes the request without a summary).
        if sim
            .logs
            .contains(&format!("🧾 Summary for interaction {id} not delivered"))
            || sim.logs.contains(&format!("🪦 Gave up on request {id}"))
        {
            continue;
        }
        let Some(last) = patches.last() else {
            if !posted_by_me.is_empty() {
                anomalies.push(format!(
                    "request {id} posted {} job(s) but sent no PATCH",
                    posted_by_me.len()
                ));
            }
            continue;
        };
        if last["embeds"][0]["title"] == "⏳ Job posting in progress" {
            anomalies.push(format!(
                "request {id}: the interim message is the last PATCH"
            ));
        }
        let listed: BTreeSet<String> = last["embeds"][0]["description"]
            .as_str()
            .unwrap_or("")
            .lines()
            .filter_map(|l| l.strip_prefix("• "))
            .map(|l| l.split(" @ ").next().unwrap_or("").to_string())
            .collect();
        let posted_titles: BTreeSet<String> = posted_by_me
            .iter()
            .map(|t| t.chars().skip_while(|c| !c.is_alphabetic()).collect())
            .collect();
        // A job whose post went out before its delivery died, and whose re-post failed, may be
        // reported as failed: the bot cannot know it was posted.
        let missing: BTreeSet<&String> = posted_titles
            .difference(&listed)
            .filter(|t| !uncertain.contains(*t))
            .collect();
        if !listed.is_subset(&posted_titles) || (!missing.is_empty() && poison == 0) {
            anomalies.push(format!(
                "request {id} posted {posted_titles:?} but its summary lists {listed:?}"
            ));
        }
    }
    // Cross-request dedupe: a job is posted by one request at most.
    for (title, rids) in &by_title {
        if rids.len() > 1 {
            anomalies.push(format!("{title} posted by requests {rids:?}"));
        }
    }
    // Every posted job is committed to the history (a skipped poison job and the uncertain
    // jobs excepted).
    let posted_keys = sim
        .store
        .store
        .sql()
        .exec("SELECT COUNT(*) FROM history WHERE state = 1", &[])
        .unwrap()
        .rows[0][0]
        .as_i64()
        .unwrap_or(0) as usize;
    let certain = by_title.len() - uncertain.len().min(by_title.len());
    if (posted_keys < certain || posted_keys > by_title.len()) && poison == 0 {
        anomalies.push(format!(
            "history has {posted_keys} posted key(s) for {} posted job(s) ({} uncertain)",
            by_title.len(),
            uncertain.len()
        ));
    }
    // A nonce posted twice: only a delivery that died between the post and its commit may.
    if !knobs.allows_same_nonce_reposts() {
        for (nonce, n) in &nonces {
            if *n > 1 {
                anomalies.push(format!("nonce {nonce} posted {n} times"));
            }
        }
    }
    let stats = format!(
        "seed={seed} titles={} posts={} nonces={} posted={} uncertain={} keys={posted_keys} faults={} poison={poison} deliveries={deliveries} t={}s",
        titles.len(),
        ok_posts.len(),
        nonces.len(),
        by_title.len(),
        uncertain.len(),
        sim.store.faults.get(),
        (sim.clock.now() - START_MS) / 1000
    );
    Run {
        anomalies,
        stats,
        log: sim.logs.lines(),
    }
}

/// Runs `seeds` seeds of every profile; returns the failures (profile, seed, stats, anomalies).
fn sweep(seeds: u64) -> Vec<String> {
    let mut failures = Vec::new();
    for (name, knobs, base) in PROFILES {
        let mut bad = 0;
        for seed in base..base + seeds {
            let run = scenario(seed, knobs);
            if !run.anomalies.is_empty() {
                bad += 1;
                failures.push(format!("[{name}] {} :: {:?}", run.stats, run.anomalies));
            }
        }
        println!("[{name}] {bad}/{seeds} seeds with anomalies");
    }
    failures
}

fn seeds_from_env(default: u64) -> u64 {
    std::env::var("CHAOS_SEEDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default)
}

#[test]
fn chaos_sweep() {
    let failures = sweep(seeds_from_env(30));
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
#[ignore = "long sweep: 300 seeds per profile"]
fn chaos_long_sweep() {
    let failures = sweep(seeds_from_env(300));
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn chaos_one() {
    let (Ok(name), Ok(seed)) = (std::env::var("CHAOS_PROFILE"), std::env::var("CHAOS_SEED")) else {
        return;
    };
    let (_, knobs, _) = PROFILES
        .iter()
        .find(|(n, _, _)| *n == name)
        .expect("a profile name");
    let run = scenario(seed.parse().expect("a seed"), *knobs);
    for line in &run.log {
        println!("    log: {line}");
    }
    println!("{} :: {:?}", run.stats, run.anomalies);
}
