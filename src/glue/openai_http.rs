//! `core::io::OpenAiTransport` (design 6.2): `POST {url}` with the API key, one attempt per call
//! (`core::openai` owns the retry policy), the per-attempt timeout raced against the request and
//! its body, and the body read up to `openai::MAX_RESPONSE_BYTES`.

use std::rc::Rc;

use futures_util::future::{select, Either};
use futures_util::pin_mut;
use la_commu_core::config::Config;
use la_commu_core::io::{
    OpenAiHttpRequest, OpenAiHttpResponse, OpenAiTransport, Timer, TransportError,
};
use la_commu_core::openai::MAX_RESPONSE_BYTES;

use super::outbound::{self, Outgoing};
use super::timer::WorkerTimer;

/// The OpenAI transport of one invocation.
pub struct WorkerOpenAi {
    config: Rc<Config>,
}

impl WorkerOpenAi {
    pub fn new(config: Rc<Config>) -> Self {
        WorkerOpenAi { config }
    }
}

impl OpenAiTransport for WorkerOpenAi {
    async fn send(
        &self,
        request: &OpenAiHttpRequest,
    ) -> Result<OpenAiHttpResponse, TransportError> {
        let controller = outbound::controller()?;
        let signal = controller.signal();
        let authorization = format!("Bearer {}", self.config.openai.api_key);
        let headers = [
            ("Authorization", authorization.as_str()),
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ];
        let work = async {
            let response = outbound::send(
                &Outgoing {
                    method: "POST",
                    url: &request.url,
                    headers: &headers,
                    body: Some(&request.body),
                    manual_redirect: false,
                },
                &signal,
            )
            .await?;
            let (body, body_too_large) =
                outbound::read_capped(&response, MAX_RESPONSE_BYTES, &signal).await?;
            Ok(OpenAiHttpResponse {
                status: response.status(),
                content_type: outbound::header(&response, "content-type"),
                x_should_retry: outbound::header(&response, "x-should-retry"),
                retry_after: outbound::header(&response, "retry-after"),
                retry_after_ms: outbound::header(&response, "retry-after-ms"),
                body,
                body_too_large,
            })
        };
        let deadline = WorkerTimer.sleep(request.timeout_ms);
        pin_mut!(work);
        pin_mut!(deadline);
        match select(work, deadline).await {
            Either::Left((result, _)) => result,
            Either::Right(((), _)) => {
                controller.abort();
                Err(TransportError::timeout(format!(
                    "no response within {} ms",
                    request.timeout_ms
                )))
            }
        }
    }
}
