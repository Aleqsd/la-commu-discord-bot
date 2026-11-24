//! The `queue` entrypoint (design 1.2, M3): dispatch on `batch.queue()`, read each body with
//! `raw_iter()` so one bad message cannot fail the batch, run `core::flow::consume`, and map its
//! disposition to `ack()` or `retry_with_options(delay)`.

use la_commu_core::flow::{self, ConsumerQueue, Disposition, MessageMeta};
use la_commu_core::io::Logger;
use wasm_bindgen::JsValue;
use worker::{Env, MessageBatch, MessageExt, QueueRetryOptions, QueueRetryOptionsBuilder};

use super::env;

fn retry_after(delay_s: u32) -> QueueRetryOptions {
    QueueRetryOptionsBuilder::new()
        .with_delay_seconds(delay_s)
        .build()
}

/// The JSON text of a body: bodies are sent as `text`; a `json` body (sent by hand from the
/// dashboard, for instance) is serialized back.
fn body_text(body: &JsValue) -> String {
    if let Some(text) = body.as_string() {
        return text;
    }
    js_sys::JSON::stringify(body)
        .ok()
        .and_then(|s| s.as_string())
        .unwrap_or_default()
}

/// Handles one batch (`max_batch_size` is 1, so normally one message).
pub async fn handle(batch: MessageBatch<()>, env: Env) {
    let isolate = env::isolate(&env);
    let log = isolate.log;
    let name = batch.queue();
    let Some(queue) = ConsumerQueue::from_name(&name) else {
        for message in batch.raw_iter() {
            log.error(&format!(
                "🛑 Message {} arrived on unknown queue {name}; acknowledged",
                message.id()
            ));
            message.ack();
        }
        return;
    };
    let config = match &isolate.config {
        Ok(config) => config,
        Err(_) => {
            // Nothing can run without a configuration; a fixed deploy picks the messages up.
            // The delays grow with each delivery so the retries, the DLQ's included, last
            // hours instead of minutes (`flow::config_retry_delay_s`).
            for message in batch.raw_iter() {
                let delay = flow::config_retry_delay_s(queue, message.attempts());
                log.warn(&format!(
                    "⚠️ Cannot process message {} on {name} while the configuration is invalid; retrying in {delay}s",
                    message.id()
                ));
                message.retry_with_options(&retry_after(delay));
            }
            return;
        }
    };
    let ctx = isolate.ctx(&env, config);
    for message in batch.raw_iter() {
        let body = body_text(&message.body());
        let meta = MessageMeta {
            id: message.id(),
            attempts: message.attempts(),
        };
        match flow::consume(&ctx, queue, &body, &meta).await {
            Disposition::Ack => message.ack(),
            Disposition::Retry { delay_s } => message.retry_with_options(&retry_after(delay_s)),
        }
    }
}
