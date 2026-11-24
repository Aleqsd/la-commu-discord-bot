//! `core::io::QueueApi` over the producer bindings (design 1.3, 1.7). Bodies are the JSON text
//! built by `core::queue_msg`, sent with content type `text` so the consumer reads them back
//! byte for byte (and the dashboard can preview them); one message goes through `send`, several
//! through `send_batch`, each with its own delay.

use la_commu_core::io::{OutgoingMessage, QueueApi, QueueError, QueueName};
use wasm_bindgen::JsValue;
use worker::{Env, QueueContentType, RawMessageBuilder, SendMessage};

/// The producers of one invocation.
#[derive(Clone)]
pub struct WorkerQueues {
    env: Env,
}

impl WorkerQueues {
    pub fn new(env: Env) -> Self {
        WorkerQueues { env }
    }
}

/// The binding of a producer (`wrangler.jsonc`).
pub fn binding(queue: QueueName) -> &'static str {
    match queue {
        QueueName::Sources => "SOURCES",
        QueueName::Dispatch => "DISPATCH",
        QueueName::Timers => "TIMERS",
    }
}

fn raw(message: &OutgoingMessage) -> SendMessage<JsValue> {
    RawMessageBuilder::new(JsValue::from_str(&message.body))
        .delay_seconds(message.delay_s)
        .build_with_content_type(QueueContentType::Text)
}

impl QueueApi for WorkerQueues {
    async fn send(
        &self,
        queue: QueueName,
        messages: Vec<OutgoingMessage>,
    ) -> Result<(), QueueError> {
        let producer = self
            .env
            .queue(binding(queue))
            .map_err(|e| QueueError(format!("{}: {e}", queue.as_str())))?;
        let result = match messages.as_slice() {
            [] => return Ok(()),
            [one] => producer.send_raw(raw(one)).await,
            many => {
                producer
                    .send_raw_batch(many.iter().map(raw).collect::<Vec<_>>())
                    .await
            }
        };
        result.map_err(|e| QueueError(format!("{}: {e}", queue.as_str())))
    }
}
