//! `core::io::DiscordTransport` (design 4.1): `https://discord.com/api/v10{path}` with the
//! required `User-Agent`, `Authorization: Bot …` on bot routes only, a JSON body when there is
//! one, and the per-attempt timeout raced against the request and its body. `core::discord_http`
//! owns the retry policies, pacing, breakers and error texts.
//!
//! With `DEV_MODE=1` and `DISCORD_DRY_RUN=1` nothing reaches Discord: every call is logged at
//! DEBUG as `🧪 Dry run: {method} {path} {payload}` (webhook tokens redacted) and answered with a
//! synthetic 200 shaped like Discord's.

use std::rc::Rc;

use futures_util::future::{select, Either};
use futures_util::pin_mut;
use la_commu_core::config::Config;
use la_commu_core::discord_http::{redact_path, API_BASE, USER_AGENT};
use la_commu_core::io::{
    DiscordHttpRequest, DiscordHttpResponse, DiscordTransport, HttpMethod, Logger, Timer,
    TransportError,
};
use la_commu_core::snowflake::DISCORD_EPOCH_MS;
use serde_json::json;

use super::log::WorkerLog;
use super::outbound::{self, Outgoing};
use super::timer::WorkerTimer;

/// The guild the dry run reports the configured channels in when `JOBBOT_GUILD_IDS` is unset:
/// the default guild of `scripts/dev-interaction.mjs`.
pub const DRY_RUN_GUILD_ID: u64 = 100_000_000_000_000_001;

/// The Discord transport of one invocation.
pub struct WorkerDiscord {
    config: Rc<Config>,
    log: WorkerLog,
}

impl WorkerDiscord {
    pub fn new(config: Rc<Config>, log: WorkerLog) -> Self {
        WorkerDiscord { config, log }
    }

    async fn send_real(
        &self,
        request: &DiscordHttpRequest,
    ) -> Result<DiscordHttpResponse, TransportError> {
        let url = format!("{API_BASE}{}", request.path);
        let authorization;
        let mut headers: Vec<(&str, &str)> = vec![("User-Agent", USER_AGENT)];
        if request.bot_auth {
            authorization = format!("Bot {}", self.config.discord_token);
            headers.push(("Authorization", authorization.as_str()));
        }
        if request.body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        let controller = outbound::controller()?;
        let signal = controller.signal();
        let work = async {
            let response = outbound::send(
                &Outgoing {
                    method: request.method.as_str(),
                    url: &url,
                    headers: &headers,
                    body: request.body.as_deref(),
                    manual_redirect: false,
                },
                &signal,
            )
            .await?;
            let body = outbound::read_text(&response).await?;
            Ok(DiscordHttpResponse {
                status: response.status(),
                status_text: response.status_text(),
                content_type: outbound::header(&response, "content-type"),
                via: outbound::header(&response, "via"),
                ratelimit_remaining: outbound::header(&response, "x-ratelimit-remaining"),
                ratelimit_reset_after: outbound::header(&response, "x-ratelimit-reset-after"),
                ratelimit_reset: outbound::header(&response, "x-ratelimit-reset"),
                body,
            })
        };
        let deadline = WorkerTimer.sleep(request.timeout_ms);
        pin_mut!(work);
        pin_mut!(deadline);
        match select(work, deadline).await {
            // Error texts end up in logs and STR-03; a webhook path holds the interaction token.
            Either::Left((result, _)) => result.map_err(|mut e: TransportError| {
                e.message = e
                    .message
                    .replace(&request.path, &redact_path(&request.path));
                e
            }),
            Either::Right(((), _)) => {
                controller.abort();
                Err(TransportError::timeout(format!(
                    "no response within {} ms",
                    request.timeout_ms
                )))
            }
        }
    }

    /// The dry run: log the call and answer like Discord would on success.
    fn dry_run(&self, request: &DiscordHttpRequest) -> DiscordHttpResponse {
        let path = redact_path(&request.path);
        match request.body.as_deref() {
            Some(payload) => self.log.debug(&format!(
                "🧪 Dry run: {} {path} {payload}",
                request.method.as_str()
            )),
            None => self
                .log
                .debug(&format!("🧪 Dry run: {} {path}", request.method.as_str())),
        }
        let body = dry_run_body(&self.config, request.method, &request.path);
        DiscordHttpResponse {
            status: 200,
            status_text: "OK".to_string(),
            content_type: Some("application/json".to_string()),
            body,
            ..DiscordHttpResponse::default()
        }
    }
}

impl DiscordTransport for WorkerDiscord {
    async fn send(
        &self,
        request: &DiscordHttpRequest,
    ) -> Result<DiscordHttpResponse, TransportError> {
        if self.config.discord_dry_run {
            return Ok(self.dry_run(request));
        }
        self.send_real(request).await
    }
}

/// The guild of the dry run: the smallest id of `JOBBOT_GUILD_IDS`, else [`DRY_RUN_GUILD_ID`].
fn dry_run_guild(config: &Config) -> String {
    config
        .guild_ids
        .as_ref()
        .and_then(|ids| ids.iter().min().copied())
        .unwrap_or(DRY_RUN_GUILD_ID)
        .to_string()
}

/// A snowflake for "now" (synthetic message ids).
fn synthetic_id() -> String {
    let now = WorkerTimer.now_ms().saturating_sub(DISCORD_EPOCH_MS);
    (now << 22).to_string()
}

/// The synthetic answer of a dry-run call.
fn dry_run_body(config: &Config, method: HttpMethod, path: &str) -> String {
    let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let team_of = |id: &str| {
        config
            .team_channels
            .iter()
            .find(|(_, channel)| channel.to_string() == id)
            .map(|(team, _)| team.clone())
    };
    match (method, segments.as_slice()) {
        // Every configured team channel exists in the asking guild.
        (HttpMethod::Get, ["guilds", guild, "channels"]) => json!(config
            .team_channels
            .iter()
            .map(|(team, id)| json!({
                "id": id.to_string(), "type": 0, "name": team, "guild_id": guild
            }))
            .collect::<Vec<_>>())
        .to_string(),
        // A configured channel belongs to the dry-run guild.
        (HttpMethod::Get, ["channels", id]) => json!({
            "id": id,
            "type": 0,
            "name": team_of(id).unwrap_or_else(|| format!("dry-run-{id}")),
            "guild_id": dry_run_guild(config),
        })
        .to_string(),
        (HttpMethod::Post, ["channels", id, "messages"]) => json!({
            "id": synthetic_id(), "channel_id": id, "type": 0
        })
        .to_string(),
        _ => json!({ "id": synthetic_id() }).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use la_commu_core::config::test_raw_config;
    use serde_json::Value;

    use super::*;

    fn dry_config(extra: &[(&str, &str)]) -> Config {
        let mut raw = test_raw_config()
            .with("DEV_MODE", "1")
            .with("DISCORD_DRY_RUN", "1");
        for (name, value) in extra {
            raw.set(name, value);
        }
        Config::parse(&raw).map(|(c, _)| c).unwrap()
    }

    fn body(config: &Config, method: HttpMethod, path: &str) -> Value {
        serde_json::from_str(&dry_run_body(config, method, path)).unwrap()
    }

    #[test]
    fn dry_run_lists_every_configured_channel_in_the_asking_guild() {
        let config = dry_config(&[]);
        assert!(config.discord_dry_run);
        let list = body(&config, HttpMethod::Get, "/guilds/42/channels");
        let ids: Vec<&str> = list
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["1", "3", "2", "4"]);
        assert!(list
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["guild_id"] == "42"));
    }

    #[test]
    fn dry_run_channels_belong_to_the_dev_or_allowlisted_guild() {
        let channel = body(&dry_config(&[]), HttpMethod::Get, "/channels/2");
        assert_eq!(channel["name"], "dev");
        assert_eq!(channel["guild_id"], DRY_RUN_GUILD_ID.to_string());
        let unknown = body(&dry_config(&[]), HttpMethod::Get, "/channels/99");
        assert_eq!(unknown["name"], "dry-run-99");
        let allowlisted = dry_config(&[("JOBBOT_GUILD_IDS", "900, 700")]);
        let channel = body(&allowlisted, HttpMethod::Get, "/channels/1");
        assert_eq!(channel["name"], "art");
        assert_eq!(channel["guild_id"], "700");
    }
}
