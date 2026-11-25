//! The flows of design 3 (F1-F12), generic over the ports in `core::io`.
//!
//! - F1 (after the signature check), F2 `status` and F3 `post`/`preview` admission are in
//!   [`admission`].
//! - F4, source phase 1 (fetch and extraction), is in [`fetch_phase`].
//! - F5, source phase 2 (OpenAI and post-processing), is in [`parse_phase`].
//! - F6, the dispatch of a `post` (and the `probe` finalize), is in [`finalize_post`].
//! - F7 is in [`finalize_preview`].
//! - F8, `PATCH @original` with the fallback, is in [`delivery`].
//! - F9 is in [`timers`], F10 in [`dlq`] and F12 in [`admin`] (F11 health is
//!   `core::http::health`).
//!
//! [`consume`] dispatches one queue message (design 1.2 `consumer.rs`).

pub mod admin;
pub mod admission;
pub mod delivery;
pub mod dlq;
pub mod fetch_phase;
pub mod finalize_post;
pub mod finalize_preview;
pub mod parse_phase;
pub mod timers;

use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;

use rustc_hash::FxHashMap;

use crate::config::Config;
use crate::io::{
    DiscordTransport, Logger, OpenAiTransport, PageClient, QueueApi, QueueError, QueueName,
    StoreApi, StoreError, Timer,
};
use crate::queue_msg::{Message, ProbeOptions, SourceKind};
use crate::store_api::{Claimed, StoreClient};

/// The port types of one runtime (the Worker glue, or the test fakes).
pub trait Runtime: 'static {
    type Page: PageClient;
    type OpenAi: OpenAiTransport;
    type Discord: DiscordTransport;
    type Store: StoreApi + Clone + 'static;
    type Queues: QueueApi + Clone + 'static;
    type Timer: Timer + Clone + 'static;
    type Log: Logger + Clone + 'static;
}

/// A remembered rate-limit refusal (m4): the user is answered STR-02 without a Store call
/// until `until_ms`.
#[derive(Debug, Clone, PartialEq)]
pub struct BlockedMemo {
    pub until_ms: u64,
    pub unix: i64,
    pub limit: i64,
    pub window: String,
}

/// Per-isolate state.
#[derive(Debug, Default)]
pub struct IsolateState {
    pub blocked: RefCell<FxHashMap<String, BlockedMemo>>,
}

/// Everything a flow uses.
pub struct Ctx<R: Runtime> {
    pub config: Rc<Config>,
    pub page: R::Page,
    pub openai: R::OpenAi,
    pub discord: R::Discord,
    pub store: R::Store,
    pub queues: R::Queues,
    pub timer: R::Timer,
    pub log: R::Log,
    pub isolate: Rc<IsolateState>,
}

impl<R: Runtime> Ctx<R> {
    pub fn store(&self) -> StoreClient<'_, R::Store> {
        StoreClient::new(&self.store)
    }

    pub fn lanes(&self) -> u32 {
        self.config.source_lanes
    }

    pub fn jobs_max(&self) -> u32 {
        u32::try_from(self.config.max_jobs_per_request).unwrap_or(u32::MAX)
    }
}

/// A delivered queue message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageMeta {
    /// The Queues message id (stable across redeliveries).
    pub id: String,
    /// Delivery attempts so far (1 on the first delivery).
    pub attempts: u32,
}

/// What the consumer does with the message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disposition {
    Ack,
    Retry { delay_s: u32 },
}

/// The retry delay of transient errors (design F4).
pub const TRANSIENT_RETRY_S: u32 = 15;

/// Retry delays, by delivery, of a message that arrives while the configuration is invalid on
/// `lacommu-sources`, `lacommu-dispatch` and `lacommu-timers` (`max_retries` 4: the fifth
/// delivery goes to the DLQ). About 1 h 40 min in all, for an operator to fix a secret.
pub const CONFIG_RETRY_S: [u32; 4] = [120, 600, 1_800, 3_600];
/// The same on `lacommu-dlq` (`max_retries` 2, no DLQ behind it): 1 h 30 min more.
pub const CONFIG_RETRY_DLQ_S: [u32; 2] = [1_800, 3_600];

/// How long a message waits before its next delivery while the configuration is invalid.
/// `attempts` is the delivery count (1 on the first delivery). Nothing can run without a
/// configuration, and a short delay would spend every retry (DLQ included) in about 90 s; these
/// stay far below the queues' 24 h retention.
pub fn config_retry_delay_s(queue: ConsumerQueue, attempts: u32) -> u32 {
    let table: &[u32] = if queue == ConsumerQueue::Dlq {
        &CONFIG_RETRY_DLQ_S
    } else {
        &CONFIG_RETRY_S
    };
    let i = usize::try_from(attempts.saturating_sub(1)).unwrap_or(usize::MAX);
    table
        .get(i)
        .or(table.last())
        .copied()
        .unwrap_or(TRANSIENT_RETRY_S)
}

/// The consumer queues.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumerQueue {
    Sources,
    Dispatch,
    Timers,
    Dlq,
}

impl ConsumerQueue {
    /// From `MessageBatch::queue()`.
    pub fn from_name(name: &str) -> Option<ConsumerQueue> {
        match name {
            "lacommu-sources" => Some(ConsumerQueue::Sources),
            "lacommu-dispatch" => Some(ConsumerQueue::Dispatch),
            "lacommu-timers" => Some(ConsumerQueue::Timers),
            "lacommu-dlq" => Some(ConsumerQueue::Dlq),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            ConsumerQueue::Sources => "lacommu-sources",
            ConsumerQueue::Dispatch => "lacommu-dispatch",
            ConsumerQueue::Timers => "lacommu-timers",
            ConsumerQueue::Dlq => "lacommu-dlq",
        }
    }
}

/// A transient failure inside a flow: the message is retried.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlowError {
    Store(StoreError),
    Queue(QueueError),
    Internal(String),
}

impl std::fmt::Display for FlowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FlowError::Store(e) => write!(f, "store: {e}"),
            FlowError::Queue(e) => write!(f, "queue: {e}"),
            FlowError::Internal(e) => f.write_str(e),
        }
    }
}

impl From<StoreError> for FlowError {
    fn from(e: StoreError) -> Self {
        FlowError::Store(e)
    }
}

impl From<QueueError> for FlowError {
    fn from(e: QueueError) -> Self {
        FlowError::Queue(e)
    }
}

/// Maps a flow result to the message disposition, logging transient errors.
pub fn settle<L: Logger>(
    log: &L,
    what: &str,
    rid: &str,
    result: Result<Disposition, FlowError>,
) -> Disposition {
    match result {
        Ok(d) => d,
        Err(e) => {
            log.warn(&format!(
                "⚠️ Transient error in {what} for request {rid}: {e}; retrying in {TRANSIENT_RETRY_S}s"
            ));
            Disposition::Retry {
                delay_s: TRANSIENT_RETRY_S,
            }
        }
    }
}

/// Sends messages, one producer call per queue (`send` or `send_batch`).
pub async fn send_messages<Q: QueueApi>(
    queues: &Q,
    messages: &[(Message, u32)],
) -> Result<(), QueueError> {
    for queue in [QueueName::Timers, QueueName::Sources, QueueName::Dispatch] {
        let batch: Vec<_> = messages
            .iter()
            .filter(|(m, _)| m.queue() == queue)
            .map(|(m, delay)| m.outgoing(*delay))
            .collect();
        if !batch.is_empty() {
            queues.send(queue, batch).await?;
        }
    }
    Ok(())
}

/// The message that starts a claimed source: `fetch` for a page, `parse` (try 1) for an image.
pub fn claim_message(rid: &str, claimed: &Claimed, probe: Option<&ProbeOptions>) -> Message {
    match claimed.kind {
        SourceKind::Page => Message::fetch(rid, claimed.idx, &claimed.url, probe.cloned()),
        SourceKind::Image => Message::parse(
            rid,
            claimed.idx,
            &claimed.url,
            SourceKind::Image,
            1,
            probe.cloned(),
        ),
    }
}

/// Sends the claimed sources' messages, then `finalize` when collection completed.
pub async fn hand_off<R: Runtime>(
    ctx: &Ctx<R>,
    rid: &str,
    claimed: &[Claimed],
    finalize: bool,
    probe: Option<&ProbeOptions>,
) -> Result<(), QueueError> {
    let mut messages: Vec<(Message, u32)> = claimed
        .iter()
        .map(|c| (claim_message(rid, c, probe), 0))
        .collect();
    if finalize {
        messages.push((Message::finalize(rid), 0));
    }
    send_messages(&ctx.queues, &messages).await
}

/// A flow's future behind a `dyn Future` vtable that the optimizer cannot see through.
type FlowFuture<'a> = Pin<Box<dyn Future<Output = Disposition> + 'a>>;

/// Boxes one flow for `consume`, so that each flow stays a wasm function of its own (D4: each
/// invocation touches only its part of the code).
///
/// V8 compiles a wasm function whole, on its first call. Awaited directly, each flow's state
/// machine has a single caller, and LTO and `wasm-opt` inline them all into `consume`: one
/// function of about 165 KB in the shipped module, which the first message of every isolate
/// compiled (5-6 ms of Liftoff on the reference desktop) whatever the message. Polled through
/// this vtable, the first `fetch` of an isolate compiles the phase-1 flow (about 42 KB), the
/// first `parse` the phase-2 flow (about 38 KB) and the first `finalize` the dispatch flow
/// (about 48 KB), about 1 ms each.
fn boxed<'a, F>(flow: F) -> FlowFuture<'a>
where
    F: Future<Output = Disposition> + 'a,
{
    std::hint::black_box(Box::pin(flow))
}

/// Dispatches one queue message (design 1.2): `fetch`/`parse`/`cpu_probe` on sources, `finalize`
/// on dispatch, `timer` on timers, anything on the DLQ. An unparseable body or an unknown `v`
/// is logged at ERROR and acked. Each flow runs boxed (`boxed`), compiled on its own.
pub async fn consume<R: Runtime>(
    ctx: &Ctx<R>,
    queue: ConsumerQueue,
    body: &str,
    meta: &MessageMeta,
) -> Disposition {
    if queue == ConsumerQueue::Dlq {
        return boxed(dlq::run(ctx, body, meta)).await;
    }
    let message = match Message::decode(body) {
        Ok(m) => m,
        Err(e) => {
            ctx.log
                .error(&format!("🛑 Unreadable message on {}: {e}", queue.as_str()));
            return Disposition::Ack;
        }
    };
    match message {
        Message::Fetch {
            rid,
            idx,
            url,
            probe,
            ..
        } => boxed(fetch_phase::run(ctx, &rid, idx, &url, probe.as_ref())).await,
        Message::Parse {
            rid,
            idx,
            url,
            kind,
            attempt,
            probe,
            ..
        } => {
            boxed(parse_phase::run(
                ctx,
                &rid,
                idx,
                &url,
                kind,
                attempt,
                probe.as_ref(),
            ))
            .await
        }
        Message::CpuProbe { iterations, .. } => {
            crate::http::cpu_burn(iterations);
            ctx.log
                .info(&format!("🧪 CPU probe of {iterations} iterations done"));
            Disposition::Ack
        }
        Message::Finalize {
            rid,
            lease,
            stalls,
            cursor_at_send,
            ..
        } => {
            let args = finalize_post::FinalizeArgs {
                lease: lease.as_deref(),
                stalls,
                cursor_at_send,
            };
            boxed(finalize_post::run(ctx, &rid, args, meta)).await
        }
        Message::Timer { rid, stage, .. } => boxed(timers::run(ctx, &rid, stage, meta)).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_boxed_flow_resolves_to_the_flow_disposition() {
        for disposition in [Disposition::Ack, Disposition::Retry { delay_s: 15 }] {
            let flow: FlowFuture<'_> = boxed(async move { disposition });
            assert_eq!(futures_executor::block_on(flow), disposition);
        }
        // A flow borrows the decoded message's fields, which outlive the boxed future.
        let rid = String::from("r1");
        let flow = boxed(async {
            if rid.is_empty() {
                Disposition::Ack
            } else {
                Disposition::Retry { delay_s: 1 }
            }
        });
        assert_eq!(
            futures_executor::block_on(flow),
            Disposition::Retry { delay_s: 1 }
        );
    }

    #[test]
    fn invalid_configuration_retries_last_hours_not_seconds() {
        // `max_retries` 4 on the main queues: deliveries 1-4 wait, the fifth goes to the DLQ.
        let main: Vec<u32> = (1..=4)
            .map(|n| config_retry_delay_s(ConsumerQueue::Dispatch, n))
            .collect();
        assert_eq!(main, [120, 600, 1_800, 3_600]);
        assert_eq!(main.iter().sum::<u32>(), 6_120);
        for queue in [ConsumerQueue::Sources, ConsumerQueue::Timers] {
            assert_eq!(config_retry_delay_s(queue, 1), 120);
        }
        // `max_retries` 2 on the DLQ, which has nothing behind it.
        assert_eq!(config_retry_delay_s(ConsumerQueue::Dlq, 1), 1_800);
        assert_eq!(config_retry_delay_s(ConsumerQueue::Dlq, 2), 3_600);
        // Out of range (attempts 0, or more deliveries than configured): the last delay.
        assert_eq!(config_retry_delay_s(ConsumerQueue::Sources, 0), 120);
        assert_eq!(config_retry_delay_s(ConsumerQueue::Sources, 9), 3_600);
        assert_eq!(config_retry_delay_s(ConsumerQueue::Dlq, 7), 3_600);
        // Always within the 24 h of a queue message's retention and of a retry delay.
        assert!((0..20).all(|n| config_retry_delay_s(ConsumerQueue::Dlq, n) < 86_400));
    }
}
