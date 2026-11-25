//! Every user-visible string (spec §4, STR-01..41, and design 8.2, the new and changed strings),
//! verbatim. Lengths are counted in code points wherever Discord limits apply (`pystr::char_len`).

/// STR-01: no guild (GUILD-1).
pub const RUN_IN_SERVER: &str = "Run this command inside a Discord server.";

/// STR-02: the rate-limit notice (LIMIT-2). `window` is `hour` or `day`.
pub fn rate_limited(limit: i64, window: &str, unix: i64) -> String {
    format!(
        "⏳ You've reached the limit of {limit} /jobbot requests per {window}. You can try again <t:{unix}:R> (<t:{unix}:t>)."
    )
}

/// The legacy name of the bot, used by STR-03 when an embed has no title.
pub const LEGACY_TITLE: &str = "Job Caster";

/// STR-03: the content-only fallback of FOLLOW-1 (trimmed to 2000 code points by the caller).
pub fn followup_fallback(title: Option<&str>, status: &str) -> String {
    let title = match title {
        Some(t) if !t.is_empty() => t,
        _ => LEGACY_TITLE,
    };
    format!(
        "{title}: the full response could not be displayed (Discord error {status}). Check the bot logs for details."
    )
}

/// STR-04: the per-request URL cap.
pub fn url_cap(max_urls: usize, ignored: usize) -> String {
    format!("Only the first {max_urls} URLs were processed; {ignored} extra URL(s) were ignored.")
}

/// STR-05: a truncated OpenAI response (also shown by preview, Q9).
pub fn openai_truncated(error_type: &str, url: &str) -> String {
    format!("OpenAI response was truncated ({error_type}) for {url}; nothing was posted from it.")
}

/// STR-06: an OpenAI call that failed (no final period).
pub fn openai_failed(error_type: &str, url: &str) -> String {
    format!("OpenAI request failed ({error_type}) for {url}")
}

/// STR-07: the reference has no URL.
pub const NO_URLS: &str = "No URLs detected in reference text.";

/// STR-08 (Python, restart-based retries). Kept for reference; replaced by [`OPENAI_UNAVAILABLE`].
pub const RETRY_QUEUED_NOTE: &str = "OpenAI was unavailable for part of this request: it stays queued and will be retried automatically the next time the bot restarts.";

/// STR-08b: a source exhausted its OpenAI retries (design 8.2).
pub const OPENAI_UNAVAILABLE: &str = "OpenAI was unavailable for part of this request (3 attempts per link): run /jobbot post again later for the links above.";

/// STR-09: the page could not be fetched (or had no text).
pub fn fetch_failed(url: &str) -> String {
    format!("Couldn't fetch content from {url}")
}

/// STR-10: the text parse returned no job.
pub fn parse_failed_page(url: &str) -> String {
    format!("Couldn't parse job details from {url}")
}

/// STR-11: the image parse returned no job.
pub fn parse_failed_image(url: &str) -> String {
    format!("Couldn't parse job details from the image {url}")
}

/// STR-12: a duplicate job (`unknown origin` when there is no origin, Q21).
pub fn duplicate(job_title: &str, origin: &str) -> String {
    let origin = if origin.is_empty() {
        "unknown origin"
    } else {
        origin
    };
    format!("Skipped duplicate `{job_title}` ({origin}).")
}

/// STR-13: no channel for the routed team (`unknown` when there is no origin, Q21).
pub fn no_channel(team_key: &str, origin: &str) -> String {
    let origin = if origin.is_empty() { "unknown" } else { origin };
    format!("No destination channel mapped for team `{team_key}` (origin: {origin}).")
}

/// STR-14: the channel post failed; `exc` is the discord.py error text (design 4.3).
pub fn post_failed(job_title: &str, channel_name: &str, exc: &str) -> String {
    format!("Failed to post `{job_title}` to #{channel_name}: {exc}")
}

/// STR-15: error-card details when there is no issue.
pub const INSPECT_REFERENCE: &str = "Inspect the provided reference and try again.";

/// STR-16: error-card description.
pub const NO_LISTINGS: &str = "No job listings were detected.";

/// STR-17: error-card titles (shown with the STR-29 prefix).
pub const POST_FAILED_TITLE: &str = "Post failed";
pub const PREVIEW_FAILED_TITLE: &str = "Preview failed";

/// STR-18: the post summary title.
pub const SUMMARY_TITLE: &str = "📬 Job posting summary";

/// STR-19: one posted job in the summary.
pub fn summary_line(job_title: &str, company_name: &str, channel_id: &str) -> String {
    format!("• {job_title} @ {company_name} → <#{channel_id}>")
}

/// STR-20: the summary when nothing was posted (also when every job was a duplicate, Q5).
pub const ROUTING_ERRORS: &str = "No jobs were posted because of routing errors.";

/// STR-21: field names.
pub const FIELD_JOBS_POSTED: &str = "Jobs Posted";
pub const FIELD_JOBS_FOUND: &str = "Jobs Found";
pub const FIELD_NOTES: &str = "Notes";
pub const FIELD_DETAILS: &str = "Details";

/// STR-22: the preview title.
pub const PREVIEW_TITLE: &str = "🧪 Job preview";

/// STR-23: one previewed job (two lines; the second starts with two spaces).
pub fn preview_line(job_title: &str, company_name: &str, target: &str, origin: &str) -> String {
    format!("• {job_title} @ {company_name} → {target}\n  Source: {origin}")
}

/// STR-24: preview targets.
pub fn preview_unmapped(team: &str) -> String {
    format!("{team} (unmapped)")
}

pub fn preview_channel_id(channel_id: u64) -> String {
    format!("id:{channel_id}")
}

/// A channel mention (`channel.mention`).
pub fn channel_mention(channel_id: &str) -> String {
    format!("<#{channel_id}>")
}

/// STR-25: the status title.
pub const STATUS_TITLE: &str = "📊 la-commu-discord-bot status";

/// STR-26: status lines.
pub fn status_found(team: &str, channel_id: u64) -> String {
    format!("✅ `{team}` → <#{channel_id}>")
}

pub fn status_missing(team: &str, channel_id: u64) -> String {
    format!("⚠️ `{team}` → id:{channel_id}")
}

/// STR-27: status with an empty map (unreachable: four teams are mandatory).
pub const NO_TEAM_CHANNELS: &str = "No team channels configured.";

/// STR-28: the status footer.
pub fn cached_routes(n: usize) -> String {
    format!("Cached routes: {n}")
}

/// STR-29: the error-card title prefix (U+26A0 U+FE0F and a space).
pub fn error_title(title: &str) -> String {
    format!("⚠️ {title}")
}

/// STR-30..36: job-embed field names.
pub const FIELD_WORK_MODEL: &str = "🏡 Work Model";
pub const FIELD_LOCATION: &str = "📍 Location";
pub const FIELD_SENIORITY: &str = "📈 Seniority";
pub const FIELD_CONTRACT: &str = "📜 Contract";
pub const FIELD_COMPENSATION: &str = "💰 Compensation";
pub const FIELD_SKILLS: &str = "🛠️ Skills";
pub const FIELD_KNOWN_TITLES: &str = "🎮 Known Titles";

/// STR-37: the work model derived from `remote_friendly`.
pub const REMOTE: &str = "Remote";
pub const ONSITE: &str = "Onsite";

/// STR-38: the job-embed footer (raw team, Q3).
pub fn team_footer(team: &str) -> String {
    format!("Team: {team}")
}

/// STR-39: the job-embed title emoji of a (raw) team.
pub fn team_emoji(team: &str) -> &'static str {
    match team {
        "art" => "🎨",
        "game_design" => "🧠",
        "dev" => "💻",
        "others" => "🧩",
        _ => "🎯",
    }
}

/// STR-40: defaults.
pub const UNKNOWN_ROLE: &str = "Unknown Role";
pub const UNKNOWN_STUDIO: &str = "Unknown Studio";

/// STR-41: separator of skills and known titles.
pub const LIST_SEPARATOR: &str = ", ";

/// STR-N2: a post source abandoned at the 2-hour hard stop.
pub fn abandoned_post(url: &str) -> String {
    format!("Processing did not finish in time for {url}; nothing was posted from it.")
}

/// STR-N2p: a preview source abandoned at the 13-minute summary stage.
pub fn abandoned_preview(url: &str) -> String {
    format!("Processing did not finish in time for {url}.")
}

/// STR-N3: a source dead-lettered, or its page record went missing.
pub fn internal_error(url: &str) -> String {
    format!("Couldn't process {url} because of an internal error.")
}

/// STR-N3b: a poison job skipped after 2 crashed deliveries.
pub fn poison_job(url: &str) -> String {
    format!("Couldn't post a job from {url} because of an internal error.")
}

/// STR-N4: ERR-1 description when admission failed.
pub const NOT_STARTED: &str = "The request could not be started.";

/// STR-N5: ERR-1 details when admission failed.
pub const TRY_AGAIN_LATER: &str = "Cloudflare did not accept the request; try again in a minute.";

/// STR-N6: any command while the configuration does not parse.
pub const MISCONFIGURED: &str = "⚠️ The bot is misconfigured; check the Worker logs.";

/// STR-N7: an unknown command name.
pub const UNKNOWN_COMMAND: &str = "Unknown command.";

/// STR-N8: the daily account guard; `unix` is the next 00:00 UTC.
pub fn daily_capacity(unix: i64) -> String {
    format!(
        "⏳ The job bot has reached its daily capacity. You can try again <t:{unix}:R> (<t:{unix}:t>)."
    )
}

/// STR-N9: the guild is not in `JOBBOT_GUILD_IDS`.
pub const GUILD_NOT_ENABLED: &str = "This bot is not enabled in this server.";

/// STR-N10: an extraction cap stopped the scan or dropped a preferred link.
pub fn partial_page(url: &str) -> String {
    format!("Only part of {url} could be read; jobs further down the page may be missing.")
}

/// STR-N11: `MAX_JOBS_PER_REQUEST` applied (post).
pub fn request_job_cap(max: usize, ignored: usize) -> String {
    format!("Only the first {max} jobs were processed; {ignored} extra job(s) were ignored.")
}

/// STR-N12: `MAX_JOBS_PER_SOURCE` applied.
pub fn source_job_cap(max: usize, url: &str, ignored: usize) -> String {
    format!(
        "Only the first {max} jobs from {url} were processed; {ignored} extra job(s) were ignored."
    )
}

/// Why the dispatch gave up after 5 continuations without progress (STR-N13, STR-N13b).
pub const RATE_LIMITED: &str = "Discord kept rate-limiting the bot";

/// STR-N13: dispatch gave up after 5 continuations without progress.
pub fn rate_limited_give_up(n: usize) -> String {
    format!("{RATE_LIMITED}; {n} job(s) were not posted.")
}

/// STR-N13b: the job at which the dispatch gave up, when a delivery that died there may have
/// posted it: reported as a failed post (STR-14), like a failed re-post after a crash.
pub fn rate_limited_job(job_title: &str, channel_name: &str) -> String {
    post_failed(job_title, channel_name, RATE_LIMITED)
}

/// The interim embed title (F9).
pub const INTERIM_TITLE: &str = "⏳ Job posting in progress";

/// STR-N14: the interim embed description.
pub fn interim(pending: usize, total: usize) -> String {
    format!(
        "Still processing {pending} of {total} link(s). Jobs found there will still be posted to the team channels, but this message may not be updated (Discord allows 15 minutes)."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pystr::char_len;

    #[test]
    fn emoji_code_points_are_exact() {
        // spec §4: variation selectors included.
        assert_eq!(char_len("⚠️"), 2);
        assert_eq!("⚠️".chars().collect::<Vec<_>>(), ['\u{26A0}', '\u{FE0F}']);
        assert_eq!(
            FIELD_SKILLS.chars().take(2).collect::<Vec<_>>(),
            ['\u{1F6E0}', '\u{FE0F}']
        );
        assert_eq!(FIELD_WORK_MODEL.chars().next(), Some('\u{1F3E1}'));
        assert_eq!(STATUS_TITLE.chars().next(), Some('\u{1F4CA}'));
        assert_eq!(status_found("a", 1).chars().next(), Some('\u{2705}'));
        assert_eq!(rate_limited(1, "hour", 5).chars().next(), Some('\u{23F3}'));
        assert!(summary_line("a", "b", "1").contains('\u{2192}'));
        assert!(summary_line("a", "b", "1").starts_with('\u{2022}'));
        assert_eq!(error_title("Post failed"), "\u{26A0}\u{FE0F} Post failed");
    }

    #[test]
    fn templates_are_verbatim() {
        assert_eq!(
            rate_limited(1, "hour", 1795525899),
            "⏳ You've reached the limit of 1 /jobbot requests per hour. You can try again <t:1795525899:R> (<t:1795525899:t>)."
        );
        assert_eq!(
            followup_fallback(Some(SUMMARY_TITLE), "400"),
            "📬 Job posting summary: the full response could not be displayed (Discord error 400). Check the bot logs for details."
        );
        assert_eq!(
            followup_fallback(None, "400"),
            "Job Caster: the full response could not be displayed (Discord error 400). Check the bot logs for details."
        );
        assert_eq!(
            url_cap(2, 1),
            "Only the first 2 URLs were processed; 1 extra URL(s) were ignored."
        );
        assert_eq!(
            duplicate("A", ""),
            "Skipped duplicate `A` (unknown origin)."
        );
        assert_eq!(
            no_channel("dev", ""),
            "No destination channel mapped for team `dev` (origin: unknown)."
        );
        assert_eq!(
            post_failed(
                "A",
                "jobs",
                "403 Forbidden (error code: 50013): Missing Permissions"
            ),
            "Failed to post `A` to #jobs: 403 Forbidden (error code: 50013): Missing Permissions"
        );
        assert_eq!(
            preview_line("Coder", "S", "<#2>", "https://cdn.example.com/p.png"),
            "• Coder @ S → <#2>\n  Source: https://cdn.example.com/p.png"
        );
        assert_eq!(status_missing("dev", 2), "⚠️ `dev` → id:2");
        assert_eq!(
            interim(2, 5),
            "Still processing 2 of 5 link(s). Jobs found there will still be posted to the team channels, but this message may not be updated (Discord allows 15 minutes)."
        );
        assert_eq!(
            daily_capacity(10),
            "⏳ The job bot has reached its daily capacity. You can try again <t:10:R> (<t:10:t>)."
        );
        assert_eq!(team_emoji("design"), "🎯");
    }
}
