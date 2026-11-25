//! Test harness: fakes for every port, a virtual-time executor, rusqlite behind `Sql`, and a
//! queue simulator that delivers messages (delays, retries, DLQ) to `flow::consume`.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::pin;
use std::rc::Rc;
use std::task::{Context, Poll};

use la_commu_core::config::{Config, RawConfig};
use la_commu_core::flow::admission::{self, InteractionReply};
use la_commu_core::flow::{
    self, ConsumerQueue, Ctx, Disposition, IsolateState, MessageMeta, Runtime,
};
use la_commu_core::io::*;
use la_commu_core::queue_msg::Message;
use la_commu_core::snowflake::DISCORD_EPOCH_MS;
use la_commu_core::store::{Store, StoreReply};
use serde_json::{json, Value};

/// 2026-11-24T12:00:00Z.
pub const START_MS: u64 = 1_795_521_600_000;

// ---------------------------------------------------------------------------------------------
// Virtual time
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct ClockInner {
    now: Cell<u64>,
    next_id: Cell<u64>,
    sleepers: RefCell<Vec<(u64, u64)>>,
    slept: RefCell<Vec<u64>>,
}

/// A virtual clock: `sleep` completes when the executor advances time to its deadline.
#[derive(Clone, Default)]
pub struct Clock(Rc<ClockInner>);

impl Clock {
    pub fn new(start: u64) -> Clock {
        let c = Clock::default();
        c.0.now.set(start);
        c
    }

    pub fn now(&self) -> u64 {
        self.0.now.get()
    }

    pub fn set(&self, t: u64) {
        if t > self.0.now.get() {
            self.0.now.set(t);
        }
    }

    pub fn advance(&self, ms: u64) {
        self.0.now.set(self.0.now.get() + ms);
    }

    /// Every sleep requested, in ms.
    pub fn slept(&self) -> Vec<u64> {
        self.0.slept.borrow().clone()
    }

    /// The earliest pending sleep deadline (the chaos simulator advances time to it).
    pub fn earliest(&self) -> Option<u64> {
        self.0.sleepers.borrow().iter().map(|(d, _)| *d).min()
    }
}

struct Sleep {
    clock: Clock,
    deadline: u64,
    id: u64,
    registered: bool,
}

impl Future for Sleep {
    type Output = ();
    fn poll(mut self: std::pin::Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        if self.clock.now() >= self.deadline {
            let id = self.id;
            self.clock.0.sleepers.borrow_mut().retain(|(_, i)| *i != id);
            self.registered = false;
            return Poll::Ready(());
        }
        if !self.registered {
            let (deadline, id) = (self.deadline, self.id);
            self.clock.0.sleepers.borrow_mut().push((deadline, id));
            self.registered = true;
        }
        Poll::Pending
    }
}

impl Drop for Sleep {
    fn drop(&mut self) {
        if self.registered {
            let id = self.id;
            self.clock.0.sleepers.borrow_mut().retain(|(_, i)| *i != id);
        }
    }
}

impl Timer for Clock {
    fn now_ms(&self) -> u64 {
        self.now()
    }

    async fn sleep(&self, ms: u64) {
        self.0.slept.borrow_mut().push(ms);
        let id = self.0.next_id.get();
        self.0.next_id.set(id + 1);
        Sleep {
            clock: self.clone(),
            deadline: self.now() + ms,
            id,
            registered: false,
        }
        .await
    }
}

/// Runs a future to completion, advancing virtual time when it only waits on sleeps.
pub fn run<F: Future>(clock: &Clock, fut: F) -> F::Output {
    let mut fut = pin!(fut);
    let waker = std::task::Waker::noop();
    let mut cx = Context::from_waker(waker);
    for _ in 0..1_000_000 {
        if let Poll::Ready(v) = fut.as_mut().poll(&mut cx) {
            return v;
        }
        match clock.earliest() {
            Some(d) => clock.set(d),
            None => panic!("future is stuck without a pending sleep"),
        }
    }
    panic!("future did not finish");
}

// ---------------------------------------------------------------------------------------------
// Logger
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Default)]
pub struct Logs(pub Rc<RefCell<Vec<(Level, String)>>>);

impl Logger for Logs {
    fn log(&self, level: Level, message: &str) {
        self.0.borrow_mut().push((level, message.to_string()));
    }
}

impl Logs {
    pub fn lines(&self) -> Vec<String> {
        self.0.borrow().iter().map(|(_, m)| m.clone()).collect()
    }

    pub fn at(&self, level: Level) -> Vec<String> {
        self.0
            .borrow()
            .iter()
            .filter(|(l, _)| *l == level)
            .map(|(_, m)| m.clone())
            .collect()
    }

    pub fn contains(&self, needle: &str) -> bool {
        self.0.borrow().iter().any(|(_, m)| m.contains(needle))
    }

    pub fn count(&self, needle: &str) -> usize {
        self.0
            .borrow()
            .iter()
            .filter(|(_, m)| m.contains(needle))
            .count()
    }

    pub fn clear(&self) {
        self.0.borrow_mut().clear();
    }
}

// ---------------------------------------------------------------------------------------------
// SQLite
// ---------------------------------------------------------------------------------------------

pub struct Sqlite {
    pub conn: rusqlite::Connection,
    /// Fault injection: the next statement whose SQL contains one of these fails (once).
    fail_on: RefCell<Vec<String>>,
    /// Fault injection: when set to n > 0, the n-th statement from now fails (the route then
    /// rolls back, as `transactionSync` does in the Durable Object).
    pub countdown: Cell<u32>,
}

impl Sqlite {
    pub fn new(conn: rusqlite::Connection) -> Sqlite {
        Sqlite {
            conn,
            fail_on: RefCell::default(),
            countdown: Cell::new(0),
        }
    }

    pub fn memory() -> Sqlite {
        Sqlite::new(rusqlite::Connection::open_in_memory().unwrap())
    }

    /// The next statement whose SQL contains `needle` fails with an SQL error.
    pub fn fail_next(&self, needle: &str) {
        self.fail_on.borrow_mut().push(needle.to_string());
    }
}

fn to_sql(v: &SqlValue) -> rusqlite::types::Value {
    match v {
        SqlValue::Null => rusqlite::types::Value::Null,
        SqlValue::Integer(i) => rusqlite::types::Value::Integer(*i),
        SqlValue::Real(f) => rusqlite::types::Value::Real(*f),
        SqlValue::Text(s) => rusqlite::types::Value::Text(s.clone()),
        SqlValue::Blob(b) => rusqlite::types::Value::Blob(b.clone()),
    }
}

impl Sql for Sqlite {
    fn exec(&self, sql: &str, params: &[SqlValue]) -> Result<SqlOutput, SqlError> {
        {
            let mut fail_on = self.fail_on.borrow_mut();
            if let Some(i) = fail_on.iter().position(|n| sql.contains(n.as_str())) {
                fail_on.remove(i);
                return Err(SqlError(format!("injected failure: {sql}")));
            }
        }
        let n = self.countdown.get();
        if n > 0 {
            self.countdown.set(n - 1);
            if n == 1 {
                return Err(SqlError(format!("injected mid-route failure: {sql}")));
            }
        }
        let e = |e: rusqlite::Error| SqlError(e.to_string());
        let mut stmt = self.conn.prepare(sql).map_err(e)?;
        let readonly = stmt.readonly();
        let cols = stmt.column_count();
        let mut rows = stmt
            .query(rusqlite::params_from_iter(params.iter().map(to_sql)))
            .map_err(e)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().map_err(e)? {
            let mut r = Vec::with_capacity(cols);
            for i in 0..cols {
                r.push(match row.get_ref(i).map_err(e)? {
                    rusqlite::types::ValueRef::Null => SqlValue::Null,
                    rusqlite::types::ValueRef::Integer(i) => SqlValue::Integer(i),
                    rusqlite::types::ValueRef::Real(f) => SqlValue::Real(f),
                    rusqlite::types::ValueRef::Text(t) => {
                        SqlValue::Text(String::from_utf8_lossy(t).into_owned())
                    }
                    rusqlite::types::ValueRef::Blob(b) => SqlValue::Blob(b.to_vec()),
                });
            }
            out.push(r);
        }
        drop(rows);
        let rows_written = if readonly { 0 } else { self.conn.changes() };
        Ok(SqlOutput {
            rows: out,
            rows_written,
        })
    }
}

/// A fresh store on an in-memory database.
pub fn new_store() -> Store<Sqlite> {
    Store::open(Sqlite::memory()).unwrap().0
}

/// A database loaded from an SQL dump (a fixture written by older code), not yet opened by the
/// Store.
pub fn sqlite_from_dump(dump: &str) -> Sqlite {
    let conn = rusqlite::Connection::open_in_memory().unwrap();
    conn.execute_batch(dump).unwrap();
    Sqlite::new(conn)
}

/// The `-- now_ms=` header of an SQL dump fixture: the clock when it was written.
pub fn dump_now_ms(dump: &str) -> u64 {
    dump.lines()
        .find_map(|l| l.strip_prefix("-- now_ms="))
        .and_then(|v| v.trim().parse().ok())
        .expect("a -- now_ms= line")
}

/// Runs one Store route the way the Durable Object does (`src/glue/store_do.rs`, design 2.1):
/// inside one transaction, rolled back when the route failed (`StoreReply::rollback`) and
/// committed otherwise.
pub fn handle(store: &Store<Sqlite>, request: &StoreHttpRequest, now: i64) -> StoreReply {
    let conn = &store.sql().conn;
    conn.execute_batch("BEGIN").unwrap();
    let reply = store.handle(request, now);
    conn.execute_batch(if reply.rollback { "ROLLBACK" } else { "COMMIT" })
        .unwrap();
    reply
}

// ---------------------------------------------------------------------------------------------
// Store port
// ---------------------------------------------------------------------------------------------

#[derive(Clone)]
pub struct FakeStore {
    pub store: Rc<Store<Sqlite>>,
    pub clock: Clock,
    pub calls: Rc<RefCell<Vec<String>>>,
    /// Routes that fail (transient) on their next calls.
    pub fail: Rc<RefCell<Vec<String>>>,
    /// Routes whose next call runs, then answers an error (the answer was lost).
    pub fail_after: Rc<RefCell<Vec<String>>>,
    /// Every call fails.
    pub down: Rc<Cell<bool>>,
    /// Calls take this long.
    pub latency_ms: Rc<Cell<u64>>,
    /// The next call whose body contains the text waits this much longer first (once).
    pub slow_body: Rc<RefCell<Vec<(String, u64)>>>,
    /// The next call whose body contains the text runs, then its answer is lost (once).
    pub lose_answer_of: Rc<RefCell<Vec<String>>>,
    /// The next call whose body contains the text fails before it applies (once).
    pub fail_body: Rc<RefCell<Vec<String>>>,
    /// `(route, field)`: the route's answers lose that field, as a Store of an older version
    /// answers without it.
    pub strip: Rc<RefCell<Vec<(String, String)>>>,
}

impl FakeStore {
    pub fn new(clock: Clock) -> FakeStore {
        FakeStore::over(clock, new_store())
    }

    /// The port over an existing store (a database written by older code, for instance).
    pub fn over(clock: Clock, store: Store<Sqlite>) -> FakeStore {
        FakeStore {
            store: Rc::new(store),
            clock,
            calls: Rc::default(),
            fail: Rc::default(),
            fail_after: Rc::default(),
            down: Rc::default(),
            latency_ms: Rc::default(),
            slow_body: Rc::default(),
            lose_answer_of: Rc::default(),
            fail_body: Rc::default(),
            strip: Rc::default(),
        }
    }

    pub fn query(&self, sql: &str) -> Vec<Vec<SqlValue>> {
        self.store.sql().exec(sql, &[]).unwrap().rows
    }

    pub fn int(&self, sql: &str) -> i64 {
        self.query(sql)[0][0].as_i64().unwrap()
    }

    pub fn text(&self, sql: &str) -> String {
        self.query(sql)[0][0].as_str().unwrap_or("").to_string()
    }

    pub fn routes(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }

    pub fn count(&self, route: &str) -> usize {
        self.calls.borrow().iter().filter(|r| *r == route).count()
    }
}

impl StoreApi for FakeStore {
    async fn call(&self, request: StoreHttpRequest) -> Result<StoreHttpResponse, StoreError> {
        let latency = self.latency_ms.get();
        if latency > 0 {
            self.clock.sleep(latency).await;
        }
        let extra = {
            let body = String::from_utf8_lossy(&request.body);
            let mut slow = self.slow_body.borrow_mut();
            match slow.iter().position(|(n, _)| body.contains(n.as_str())) {
                Some(i) => slow.remove(i).1,
                None => 0,
            }
        };
        if extra > 0 {
            self.clock.sleep(extra).await;
        }
        self.calls.borrow_mut().push(request.route.clone());
        if self.down.get() {
            return Err(StoreError("store down".into()));
        }
        let fail = {
            let mut f = self.fail.borrow_mut();
            match f.iter().position(|r| *r == request.route) {
                Some(i) => {
                    f.remove(i);
                    true
                }
                None => false,
            }
        } || {
            let body = String::from_utf8_lossy(&request.body);
            let mut f = self.fail_body.borrow_mut();
            match f.iter().position(|n| body.contains(n.as_str())) {
                Some(i) => {
                    f.remove(i);
                    true
                }
                None => false,
            }
        };
        if fail {
            return Err(StoreError(format!("injected failure on {}", request.route)));
        }
        let reply = handle(&self.store, &request, self.clock.now() as i64);
        let lost = {
            let mut f = self.fail_after.borrow_mut();
            match f.iter().position(|r| *r == request.route) {
                Some(i) => {
                    f.remove(i);
                    true
                }
                None => false,
            }
        } || {
            let body = String::from_utf8_lossy(&request.body);
            let mut f = self.lose_answer_of.borrow_mut();
            match f.iter().position(|n| body.contains(n.as_str())) {
                Some(i) => {
                    f.remove(i);
                    true
                }
                None => false,
            }
        };
        if lost {
            return Err(StoreError(format!(
                "injected failure after {}",
                request.route
            )));
        }
        let mut body = reply.body;
        for (route, field) in self.strip.borrow().iter() {
            if *route == request.route {
                if let Ok(Value::Object(mut answer)) = serde_json::from_slice::<Value>(&body) {
                    answer.remove(field);
                    body = serde_json::to_vec(&answer).unwrap();
                }
            }
        }
        Ok(StoreHttpResponse {
            status: reply.status,
            body,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Queues
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Queued {
    pub queue: QueueName,
    pub body: String,
    pub due_ms: u64,
    pub id: String,
    pub attempts: u32,
    pub dlq: bool,
}

#[derive(Clone)]
pub struct FakeQueues {
    pub clock: Clock,
    pub pending: Rc<RefCell<VecDeque<Queued>>>,
    pub sent: Rc<RefCell<Vec<(QueueName, Message, u32)>>>,
    pub fail_next: Rc<Cell<u32>>,
    /// Sends that succeed before `fail_next` applies.
    pub pass_first: Rc<Cell<u32>>,
    /// The next sends enqueue their messages, then report an error.
    pub fail_after_next: Rc<Cell<u32>>,
    /// Sends take this long before the messages are enqueued.
    pub send_delay_ms: Rc<Cell<u64>>,
    next_id: Rc<Cell<u64>>,
}

impl FakeQueues {
    pub fn new(clock: Clock) -> FakeQueues {
        FakeQueues {
            clock,
            pending: Rc::default(),
            sent: Rc::default(),
            fail_next: Rc::default(),
            pass_first: Rc::default(),
            fail_after_next: Rc::default(),
            send_delay_ms: Rc::default(),
            next_id: Rc::new(Cell::new(1)),
        }
    }

    pub fn sent_messages(&self) -> Vec<Message> {
        self.sent
            .borrow()
            .iter()
            .map(|(_, m, _)| m.clone())
            .collect()
    }

    pub fn sent_with_delay(&self) -> Vec<(Message, u32)> {
        self.sent
            .borrow()
            .iter()
            .map(|(_, m, d)| (m.clone(), *d))
            .collect()
    }

    pub fn clear_sent(&self) {
        self.sent.borrow_mut().clear();
    }
}

impl QueueApi for FakeQueues {
    async fn send(
        &self,
        queue: QueueName,
        messages: Vec<OutgoingMessage>,
    ) -> Result<(), QueueError> {
        let delay = self.send_delay_ms.get();
        if delay > 0 {
            self.clock.sleep(delay).await;
        }
        if self.pass_first.get() > 0 {
            self.pass_first.set(self.pass_first.get() - 1);
        } else if self.fail_next.get() > 0 {
            self.fail_next.set(self.fail_next.get() - 1);
            return Err(QueueError("injected queue failure".into()));
        }
        for m in messages {
            let parsed = Message::decode(&m.body).unwrap();
            self.sent.borrow_mut().push((queue, parsed, m.delay_s));
            let id = self.next_id.get();
            self.next_id.set(id + 1);
            self.pending.borrow_mut().push_back(Queued {
                queue,
                body: m.body,
                due_ms: self.clock.now() + u64::from(m.delay_s) * 1000,
                id: format!("msg-{id}"),
                attempts: 0,
                dlq: false,
            });
        }
        if self.fail_after_next.get() > 0 {
            self.fail_after_next.set(self.fail_after_next.get() - 1);
            return Err(QueueError("injected failure after the send".into()));
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------
// Discord
// ---------------------------------------------------------------------------------------------

pub type DiscordReply = Result<DiscordHttpResponse, TransportError>;

pub fn discord_json(status: u16, body: Value) -> DiscordReply {
    Ok(DiscordHttpResponse {
        status,
        content_type: Some("application/json".into()),
        via: Some("1.1 google".into()),
        body: body.to_string(),
        ..DiscordHttpResponse::default()
    })
}

pub fn discord_text(status: u16, body: &str) -> DiscordReply {
    Ok(DiscordHttpResponse {
        status,
        content_type: Some("text/html".into()),
        body: body.to_string(),
        ..DiscordHttpResponse::default()
    })
}

struct Rule {
    method: HttpMethod,
    prefix: String,
    replies: VecDeque<DiscordReply>,
}

#[derive(Clone, Default)]
pub struct FakeDiscord {
    rules: Rc<RefCell<Vec<Rule>>>,
    pub requests: Rc<RefCell<Vec<DiscordHttpRequest>>>,
    /// Channels known to `GET /channels/{id}` and `GET /guilds/{gid}/channels`: (id, guild, name).
    pub channels: Rc<RefCell<Vec<(String, String, String)>>>,
}

impl FakeDiscord {
    /// Queues replies for requests whose path starts with `prefix`.
    pub fn script(&self, method: HttpMethod, prefix: &str, replies: Vec<DiscordReply>) {
        self.rules.borrow_mut().push(Rule {
            method,
            prefix: prefix.to_string(),
            replies: replies.into(),
        });
    }

    pub fn add_channel(&self, id: &str, guild: &str, name: &str) {
        self.channels
            .borrow_mut()
            .push((id.to_string(), guild.to_string(), name.to_string()));
    }

    pub fn calls(&self, method: HttpMethod, prefix: &str) -> Vec<DiscordHttpRequest> {
        self.requests
            .borrow()
            .iter()
            .filter(|r| r.method == method && r.path.starts_with(prefix))
            .cloned()
            .collect()
    }

    /// The embeds posted to `channel_id`.
    pub fn posts(&self, channel_id: &str) -> Vec<Value> {
        self.calls(
            HttpMethod::Post,
            &format!("/channels/{channel_id}/messages"),
        )
        .iter()
        .map(|r| serde_json::from_str(r.body.as_deref().unwrap()).unwrap())
        .collect()
    }

    /// Every channel post body.
    pub fn all_posts(&self) -> Vec<Value> {
        self.requests
            .borrow()
            .iter()
            .filter(|r| r.method == HttpMethod::Post && r.path.ends_with("/messages"))
            .map(|r| serde_json::from_str(r.body.as_deref().unwrap()).unwrap())
            .collect()
    }

    /// Every PATCH @original body.
    pub fn patches(&self) -> Vec<Value> {
        self.requests
            .borrow()
            .iter()
            .filter(|r| r.method == HttpMethod::Patch)
            .map(|r| serde_json::from_str(r.body.as_deref().unwrap()).unwrap())
            .collect()
    }

    fn default_reply(&self, request: &DiscordHttpRequest) -> DiscordReply {
        let path = request.path.as_str();
        let channels = self.channels.borrow();
        if request.method == HttpMethod::Get {
            if let Some(rest) = path.strip_prefix("/guilds/") {
                let gid = rest.trim_end_matches("/channels");
                let list: Vec<Value> = channels
                    .iter()
                    .filter(|(_, g, _)| g == gid)
                    .map(|(id, _, name)| json!({"id": id, "name": name, "type": 0}))
                    .collect();
                return discord_json(200, Value::Array(list));
            }
            if let Some(id) = path.strip_prefix("/channels/") {
                return match channels.iter().find(|(c, _, _)| c == id) {
                    Some((id, g, name)) => discord_json(
                        200,
                        json!({"id": id, "guild_id": g, "name": name, "type": 0}),
                    ),
                    None => discord_json(404, json!({"message": "Unknown Channel", "code": 10003})),
                };
            }
        }
        if request.method == HttpMethod::Post
            && path.starts_with("/channels/")
            && path.ends_with("/messages")
        {
            let id = path
                .trim_start_matches("/channels/")
                .trim_end_matches("/messages");
            if !channels.iter().any(|(c, _, _)| c == id) {
                return discord_json(404, json!({"message": "Unknown Channel", "code": 10003}));
            }
            return discord_json(200, json!({"id": "1", "channel_id": id}));
        }
        discord_json(200, json!({"id": "1"}))
    }
}

impl DiscordTransport for FakeDiscord {
    async fn send(
        &self,
        request: &DiscordHttpRequest,
    ) -> Result<DiscordHttpResponse, TransportError> {
        self.requests.borrow_mut().push(request.clone());
        let scripted = {
            let mut rules = self.rules.borrow_mut();
            rules
                .iter_mut()
                .find(|r| {
                    r.method == request.method
                        && request.path.starts_with(&r.prefix)
                        && !r.replies.is_empty()
                })
                .and_then(|r| r.replies.pop_front())
        };
        match scripted {
            Some(reply) => reply,
            None => self.default_reply(request),
        }
    }
}

// ---------------------------------------------------------------------------------------------
// OpenAI
// ---------------------------------------------------------------------------------------------

pub type OpenAiReply = Result<OpenAiHttpResponse, TransportError>;

/// Replies keyed by a substring of the request body.
type ByBody = Rc<RefCell<Vec<(String, VecDeque<OpenAiReply>)>>>;

/// A Responses body whose output text is `text`.
pub fn responses_body(text: &str) -> String {
    json!({"status": "completed", "output": [
        {"type": "message", "content": [{"type": "output_text", "text": text}]}
    ]})
    .to_string()
}

pub fn openai_ok(text: &str) -> OpenAiReply {
    Ok(OpenAiHttpResponse {
        status: 200,
        content_type: Some("application/json".into()),
        body: responses_body(text).into_bytes(),
        ..OpenAiHttpResponse::default()
    })
}

pub fn openai_jobs(jobs: Value) -> OpenAiReply {
    openai_ok(&json!({ "jobs": jobs }).to_string())
}

pub fn openai_status(status: u16) -> OpenAiReply {
    Ok(OpenAiHttpResponse {
        status,
        content_type: Some("application/json".into()),
        // OpenAI's key order (a `json!` value would sort the keys).
        body: br#"{"error": {"message": "boom", "type": "x", "param": null, "code": null}}"#
            .to_vec(),
        ..OpenAiHttpResponse::default()
    })
}

pub fn openai_raw(status: u16, body: Value) -> OpenAiReply {
    Ok(OpenAiHttpResponse {
        status,
        content_type: Some("application/json".into()),
        body: body.to_string().into_bytes(),
        ..OpenAiHttpResponse::default()
    })
}

#[derive(Clone, Default)]
pub struct FakeOpenAi {
    replies: Rc<RefCell<VecDeque<OpenAiReply>>>,
    /// Replies by a substring of the request body (checked first).
    by_body: ByBody,
    pub requests: Rc<RefCell<Vec<OpenAiHttpRequest>>>,
}

impl FakeOpenAi {
    pub fn push(&self, reply: OpenAiReply) {
        self.replies.borrow_mut().push_back(reply);
    }

    /// Replies used when the request body contains `needle`.
    pub fn on(&self, needle: &str, replies: Vec<OpenAiReply>) {
        self.by_body
            .borrow_mut()
            .push((needle.to_string(), replies.into()));
    }

    pub fn bodies(&self) -> Vec<Value> {
        self.requests
            .borrow()
            .iter()
            .map(|r| serde_json::from_str(&r.body).unwrap())
            .collect()
    }

    /// The user prompt of every text request.
    pub fn prompts(&self) -> Vec<String> {
        self.bodies()
            .iter()
            .map(|b| match &b["input"][1]["content"] {
                Value::String(s) => s.clone(),
                other => other[0]["text"].as_str().unwrap_or("").to_string(),
            })
            .collect()
    }
}

impl OpenAiTransport for FakeOpenAi {
    async fn send(
        &self,
        request: &OpenAiHttpRequest,
    ) -> Result<OpenAiHttpResponse, TransportError> {
        self.requests.borrow_mut().push(request.clone());
        {
            let mut by_body = self.by_body.borrow_mut();
            if let Some((_, replies)) = by_body
                .iter_mut()
                .find(|(n, r)| request.body.contains(n.as_str()) && !r.is_empty())
            {
                return replies.pop_front().unwrap();
            }
        }
        self.replies
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| openai_jobs(json!([])))
    }
}

// ---------------------------------------------------------------------------------------------
// Page fetching
// ---------------------------------------------------------------------------------------------

/// A scripted page response.
#[derive(Clone, Debug, Default)]
pub struct FakePage {
    pub head: PageHead,
    pub chunks: Vec<Vec<u8>>,
    /// After the chunks, repeat this chunk forever.
    pub endless: Option<Vec<u8>>,
    /// Sleep before each chunk, and before the end of the body.
    pub chunk_delay_ms: u64,
    /// After the chunks, the read fails with this error instead of ending: a connection lost
    /// mid-body, or the runtime's answer for a body cut short by an abort.
    pub fail: Option<TransportError>,
}

/// One `PageBody::read` call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodyRead {
    pub limit: usize,
    pub size_hint: usize,
}

pub fn html(body: &str) -> FakePage {
    page("text/html; charset=utf-8", body.as_bytes())
}

pub fn page(content_type: &str, body: &[u8]) -> FakePage {
    FakePage {
        head: PageHead {
            status: 200,
            content_type: Some(content_type.to_string()),
            ..PageHead::default()
        },
        chunks: vec![body.to_vec()],
        ..FakePage::default()
    }
}

pub fn redirect(status: u16, location: &str) -> FakePage {
    FakePage {
        head: PageHead {
            status,
            location: Some(location.to_string()),
            ..PageHead::default()
        },
        ..FakePage::default()
    }
}

/// Pages keyed by URL.
type PageMap = Rc<RefCell<Vec<(String, VecDeque<FakePage>)>>>;

#[derive(Clone, Default)]
pub struct FakePages {
    pub clock: Clock,
    pages: PageMap,
    pub requests: Rc<RefCell<Vec<PageRequest>>>,
    pub chunks_pulled: Rc<Cell<usize>>,
    /// Every body read, in order.
    pub body_reads: Rc<RefCell<Vec<BodyRead>>>,
    /// Bodies whose stream was cancelled: dropped unread, or cut at the read limit.
    pub cancelled: Rc<Cell<usize>>,
    pub aborted: Rc<Cell<bool>>,
}

impl FakePages {
    pub fn new(clock: Clock) -> FakePages {
        FakePages {
            clock,
            ..FakePages::default()
        }
    }

    /// Serves `page` for `url` (repeatable: the last page stays).
    pub fn serve(&self, url: &str, page: FakePage) {
        let mut pages = self.pages.borrow_mut();
        match pages.iter_mut().find(|(u, _)| u == url) {
            Some((_, q)) => q.push_back(page),
            None => pages.push((url.to_string(), VecDeque::from([page]))),
        }
    }

    pub fn urls(&self) -> Vec<String> {
        self.requests
            .borrow()
            .iter()
            .map(|r| r.url.clone())
            .collect()
    }
}

pub struct FakeBody {
    clock: Clock,
    chunks: VecDeque<Vec<u8>>,
    endless: Option<Vec<u8>>,
    delay_ms: u64,
    fail: Option<TransportError>,
    pulled: Rc<Cell<usize>>,
    reads: Rc<RefCell<Vec<BodyRead>>>,
    cancelled: Rc<Cell<usize>>,
}

impl PageBody for FakeBody {
    /// The port's contract over the scripted chunks: one read per chunk, the bytes cut at
    /// `limit` with the rest of the stream cancelled, and `fail` in place of the end.
    async fn read(mut self, limit: usize, size_hint: usize) -> Result<BodyBytes, TransportError> {
        self.reads.borrow_mut().push(BodyRead { limit, size_hint });
        let mut out = BodyBytes::default();
        while out.bytes.len() < limit {
            if self.delay_ms > 0 {
                self.clock.sleep(self.delay_ms).await;
            }
            let Some(chunk) = self.chunks.pop_front().or_else(|| self.endless.clone()) else {
                return match self.fail.take() {
                    Some(error) => Err(error),
                    None => Ok(out),
                };
            };
            self.pulled.set(self.pulled.get() + 1);
            out.reads += 1;
            let room = limit - out.bytes.len();
            out.bytes.extend_from_slice(&chunk[..chunk.len().min(room)]);
        }
        self.cancelled.set(self.cancelled.get() + 1);
        Ok(out)
    }

    fn cancel(self) {
        self.cancelled.set(self.cancelled.get() + 1);
    }
}

impl PageClient for FakePages {
    type Body = FakeBody;

    async fn get(&self, request: &PageRequest) -> Result<(PageHead, FakeBody), TransportError> {
        self.requests.borrow_mut().push(request.clone());
        let page = {
            let mut pages = self.pages.borrow_mut();
            match pages.iter_mut().find(|(u, _)| *u == request.url) {
                Some((_, q)) if q.len() > 1 => q.pop_front(),
                Some((_, q)) => q.front().cloned(),
                None => None,
            }
        };
        let Some(page) = page else {
            return Err(TransportError::connection(format!(
                "no route to {}",
                request.url
            )));
        };
        Ok((
            page.head,
            FakeBody {
                clock: self.clock.clone(),
                chunks: page.chunks.into(),
                endless: page.endless,
                delay_ms: page.chunk_delay_ms,
                fail: page.fail,
                pulled: self.chunks_pulled.clone(),
                reads: self.body_reads.clone(),
                cancelled: self.cancelled.clone(),
            },
        ))
    }

    fn abort(&self) {
        self.aborted.set(true);
    }
}

// ---------------------------------------------------------------------------------------------
// The world
// ---------------------------------------------------------------------------------------------

pub struct TestRt;

impl Runtime for TestRt {
    type Page = FakePages;
    type OpenAi = FakeOpenAi;
    type Discord = FakeDiscord;
    type Store = FakeStore;
    type Queues = FakeQueues;
    type Timer = Clock;
    type Log = Logs;
}

pub const GUILD: &str = "123";
pub const APP: &str = "77";

/// Everything a flow test needs.
pub struct World {
    pub clock: Clock,
    pub config: Rc<Config>,
    pub pages: FakePages,
    pub openai: FakeOpenAi,
    pub discord: FakeDiscord,
    pub store: FakeStore,
    pub queues: FakeQueues,
    pub logs: Logs,
    pub isolate: Rc<IsolateState>,
    next_seq: Cell<u64>,
    /// Message ids already delivered at least once (id → attempts).
    pub deliveries: RefCell<Vec<(String, u32)>>,
}

/// The configuration of the tests: art and dev mapped (channels 1 and 2), game_design and
/// others mapped to channels that are not in the guild (3 and 4), like `make_bot`.
pub fn test_config(extra: &[(&str, &str)]) -> Config {
    let mut raw = RawConfig::new()
        .with("DISCORD_BOT_TOKEN", "bot")
        .with("OPENAI_API_KEY", "sk")
        .with("JOB_TEAM_CHANNEL_IDS", "art:1,dev:2,game_design:3,others:4")
        .with("RESPONSE_TIMEOUT", "120");
    for (k, v) in extra {
        raw.set(k, v);
    }
    Config::parse(&raw).unwrap().0
}

impl World {
    pub fn new() -> World {
        World::with_config(test_config(&[]))
    }

    pub fn with_config(config: Config) -> World {
        World::with_store(config, new_store(), START_MS)
    }

    /// A world over an existing store (a database written by older code), its clock at
    /// `now_ms`.
    pub fn with_store(config: Config, store: Store<Sqlite>, now_ms: u64) -> World {
        let clock = Clock::new(now_ms);
        let discord = FakeDiscord::default();
        discord.add_channel("1", GUILD, "art-jobs");
        discord.add_channel("2", GUILD, "dev-jobs");
        World {
            pages: FakePages::new(clock.clone()),
            openai: FakeOpenAi::default(),
            discord,
            store: FakeStore::over(clock.clone(), store),
            queues: FakeQueues::new(clock.clone()),
            logs: Logs::default(),
            isolate: Rc::default(),
            config: Rc::new(config),
            clock,
            next_seq: Cell::new(1),
            deliveries: RefCell::default(),
        }
    }

    pub fn ctx(&self) -> Ctx<TestRt> {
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

    /// A snowflake created now.
    pub fn snowflake(&self) -> String {
        let seq = self.next_seq.get();
        self.next_seq.set(seq + 1);
        (((self.clock.now() - DISCORD_EPOCH_MS) << 22) | seq).to_string()
    }

    /// An interaction payload.
    pub fn interaction(
        &self,
        sub: &str,
        reference: Option<&str>,
        user: &str,
        permissions: &str,
    ) -> Value {
        let options = match reference {
            Some(r) => json!([{"name": "reference", "type": 3, "value": r}]),
            None => json!([]),
        };
        json!({
            "id": self.snowflake(), "application_id": APP, "type": 2, "token": "itok",
            "guild_id": GUILD,
            "member": {"user": {"id": user, "username": format!("user{user}"), "discriminator": "0"}, "permissions": permissions},
            "data": {"name": "jobbot", "options": [{"type": 1, "name": sub, "options": options}]}
        })
    }

    /// Sends an interaction; runs its continuation, if any.
    pub fn send(&self, payload: &Value) -> InteractionReply {
        let ctx = self.ctx();
        let raw = payload.to_string();
        let received = self.clock.now();
        let mut reply = run(
            &self.clock,
            admission::handle_interaction(&ctx, raw.as_bytes(), received),
        );
        if let Some(cont) = reply.continuation.take() {
            run(&self.clock, cont);
        }
        reply
    }

    /// The reply body as JSON.
    pub fn reply_json(reply: &InteractionReply) -> Value {
        serde_json::from_str(&reply.reply.body).unwrap()
    }

    /// `/jobbot post` by a regular member; returns the interaction id and the reply.
    pub fn post(&self, reference: &str) -> (String, Value) {
        let payload = self.interaction("post", Some(reference), "42", "2048");
        let id = payload["id"].as_str().unwrap().to_string();
        let reply = self.send(&payload);
        (id, World::reply_json(&reply))
    }

    /// `/jobbot preview` by a regular member.
    pub fn preview(&self, reference: &str) -> (String, Value) {
        let payload = self.interaction("preview", Some(reference), "42", "2048");
        let id = payload["id"].as_str().unwrap().to_string();
        let reply = self.send(&payload);
        (id, World::reply_json(&reply))
    }

    /// Delivers one queued message (the earliest due); `None` when nothing is queued.
    pub fn step(&self) -> Option<(Queued, Disposition)> {
        let next = {
            let mut pending = self.queues.pending.borrow_mut();
            let idx = pending
                .iter()
                .enumerate()
                .min_by_key(|(i, q)| (q.due_ms, *i))
                .map(|(i, _)| i)?;
            pending.remove(idx)?
        };
        self.clock.set(next.due_ms);
        let mut msg = next.clone();
        msg.attempts += 1;
        let queue = if msg.dlq {
            ConsumerQueue::Dlq
        } else {
            match msg.queue {
                QueueName::Sources => ConsumerQueue::Sources,
                QueueName::Dispatch => ConsumerQueue::Dispatch,
                QueueName::Timers => ConsumerQueue::Timers,
            }
        };
        let meta = MessageMeta {
            id: msg.id.clone(),
            attempts: msg.attempts,
        };
        self.deliveries
            .borrow_mut()
            .push((msg.id.clone(), msg.attempts));
        let ctx = self.ctx();
        let disposition = run(&self.clock, flow::consume(&ctx, queue, &msg.body, &meta));
        if let Disposition::Retry { delay_s } = disposition {
            let max = if msg.dlq { 2 } else { 4 };
            let mut again = msg.clone();
            if msg.attempts > max {
                if !msg.dlq {
                    again.dlq = true;
                    again.attempts = 0;
                    again.due_ms = self.clock.now();
                    self.queues.pending.borrow_mut().push_back(again);
                }
            } else {
                again.due_ms = self.clock.now() + u64::from(delay_s) * 1000;
                self.queues.pending.borrow_mut().push_back(again);
            }
        }
        Some((msg, disposition))
    }

    /// Delivers messages until none is due before `until_ms` (or none is left).
    pub fn drain_until(&self, until_ms: u64) -> usize {
        let mut n = 0;
        loop {
            let due = self.queues.pending.borrow().iter().map(|q| q.due_ms).min();
            match due {
                Some(d) if d <= until_ms => {
                    self.step();
                    n += 1;
                    assert!(n < 10_000, "message loop");
                }
                _ => break,
            }
        }
        self.clock.set(until_ms);
        n
    }

    /// Delivers every message, timers included (the clock stops at the last delivery).
    pub fn drain(&self) -> usize {
        let mut n = 0;
        while self.step().is_some() {
            n += 1;
            assert!(n < 10_000, "message loop");
        }
        n
    }

    /// Delivers the messages due within the next `ms`.
    pub fn drain_for(&self, ms: u64) -> usize {
        self.drain_until(self.clock.now() + ms)
    }

    /// The request row's state.
    pub fn state(&self, rid: &str) -> String {
        self.store
            .query(&format!("SELECT state FROM requests WHERE id = '{rid}'"))
            .first()
            .and_then(|r| r[0].as_str().map(str::to_string))
            .unwrap_or_default()
    }

    /// The last PATCH @original body's first embed (or the content of a fallback).
    pub fn last_patch(&self) -> Option<Value> {
        self.discord.patches().last().cloned()
    }

    /// History keys with state 1.
    pub fn posted_keys(&self) -> Vec<String> {
        self.store
            .query("SELECT key FROM history WHERE state = 1 ORDER BY key")
            .iter()
            .map(|r| r[0].as_str().unwrap().to_string())
            .collect()
    }

    /// Serves a simple HTML page.
    pub fn serve_html(&self, url: &str, body: &str) {
        self.pages.serve(url, html(body));
    }
}

impl Default for World {
    fn default() -> Self {
        World::new()
    }
}
