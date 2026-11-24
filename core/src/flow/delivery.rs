//! F8: delivering a result with `PATCH /webhooks/{app}/{token}/messages/@original` (FOLLOW-1 in
//! HTTP mode, spec §3.2). F6, F7 and the interim message (F9) all go through [`deliver`].

use crate::discord_http::DiscordClient;
use crate::embeds::{self, Embed};
use crate::io::{DiscordTransport, Logger, Timer};
use crate::messages;
use crate::snowflake::Deadlines;

/// What is being delivered (for the "not delivered" log line).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Report {
    /// A post summary or a post error card.
    Summary { posted: usize, issues: usize },
    /// A preview embed or a preview error card.
    Preview { jobs: usize, issues: usize },
    /// The interim message.
    Interim,
}

/// The interaction a result goes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target<'a> {
    pub interaction_id: &'a str,
    pub app_id: &'a str,
    pub token: &'a str,
    /// T0 (ms).
    pub created_ms: u64,
}

const EXPIRED: &str = "⚠️ Interaction expired before followup could be sent";

/// Delivers `embed` (design F8). Returns whether Discord accepted a message (the embed or the
/// fallback). `settle` waits until T0 + 3 s so the deferred response exists.
pub async fn deliver<T, Tm, L>(
    client: &DiscordClient<'_, T, Tm, L>,
    timer: &Tm,
    log: &L,
    target: Target<'_>,
    embed: &Embed,
    report: Report,
    settle: bool,
) -> bool
where
    T: DiscordTransport,
    Tm: Timer,
    L: Logger,
{
    let deadlines = Deadlines::new(target.created_ms);
    let now = timer.now_ms();
    if settle && now < deadlines.settle_at() {
        timer.sleep(deadlines.settle_at() - now).await;
    }
    if timer.now_ms() >= deadlines.token_until() || target.token.is_empty() {
        log.warn(EXPIRED);
        match report {
            Report::Summary { posted, issues } => log.info(&format!(
                "🧾 Summary for interaction {} not delivered: posted={posted} issues={issues}",
                target.interaction_id
            )),
            Report::Preview { jobs, issues } => log.info(&format!(
                "🧾 Summary for interaction {} not delivered: jobs={jobs} issues={issues}",
                target.interaction_id
            )),
            Report::Interim => {}
        }
        return false;
    }
    let error = match client
        .edit_original(target.app_id, target.token, embeds::edit_original(embed))
        .await
    {
        Ok(_) => return true,
        Err(e) => e,
    };
    if error.is_expired_token() {
        log.warn(EXPIRED);
        return false;
    }
    log.warn(&format!("⚠️ Discord rejected the followup embed: {error}"));
    let fallback = messages::followup_fallback(embed.title.as_deref(), &error.status_text());
    match client
        .edit_original(
            target.app_id,
            target.token,
            embeds::edit_original_fallback(&fallback),
        )
        .await
    {
        Ok(_) => true,
        Err(e) => {
            log.error(&format!("🚫 Fallback followup failed too: {e}"));
            false
        }
    }
}
