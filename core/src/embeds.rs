//! Embeds and message payloads (`bot/formatter.py`, spec §5): `trim`, `add_field`, `fit_embed`,
//! the job, summary, preview, status, error and interim embeds, and the JSON bodies sent to
//! Discord. Every message payload carries `"allowed_mentions":{"parse":[]}` (CLI-05). Lengths
//! are code points.

use serde::Serialize;

use crate::jobs::JobPosting;
use crate::messages;
use crate::pystr;

pub const TITLE_LIMIT: usize = 256;
pub const DESCRIPTION_LIMIT: usize = 4096;
pub const AUTHOR_NAME_LIMIT: usize = 256;
pub const FIELD_NAME_LIMIT: usize = 256;
pub const FIELD_VALUE_LIMIT: usize = 1024;
pub const FOOTER_TEXT_LIMIT: usize = 2048;
pub const EMBED_TOTAL_LIMIT: usize = 6000;
pub const MESSAGE_CONTENT_LIMIT: usize = 2000;
pub const ELLIPSIS: char = '…';

/// Colours (spec §5.7).
pub const BLURPLE: u32 = 0x5865F2;
pub const GREEN: u32 = 0x2ECC71;
pub const ORANGE: u32 = 0xE67E22;
pub const RED: u32 = 0xE74C3C;

/// The interaction callback flag `EPHEMERAL`.
pub const EPHEMERAL: u32 = 64;

/// `formatter.trim(value, limit)`: at most `limit` code points, a cut marked with `…`.
pub fn trim(text: &str, limit: usize) -> String {
    if pystr::char_len(text) <= limit {
        return text.to_string();
    }
    if limit <= 1 {
        return pystr::prefix_chars(text, limit).to_string();
    }
    let mut out = pystr::prefix_chars(text, limit - 1).to_string();
    out.push(ELLIPSIS);
    out
}

/// One embed field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Field {
    pub name: String,
    pub value: String,
    pub inline: bool,
}

/// `discord.Embed`, with the parts this bot uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Embed {
    pub title: Option<String>,
    pub url: Option<String>,
    pub description: Option<String>,
    pub color: Option<u32>,
    /// `author.name`.
    pub author: Option<String>,
    /// `footer.text`.
    pub footer: Option<String>,
    pub fields: Vec<Field>,
}

#[derive(Serialize)]
struct NameJson<'a> {
    name: &'a str,
}

#[derive(Serialize)]
struct TextJson<'a> {
    text: &'a str,
}

#[derive(Serialize)]
struct EmbedJson<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    title: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    color: Option<u32>,
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    author: Option<NameJson<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    footer: Option<TextJson<'a>>,
    #[serde(skip_serializing_if = "<[Field]>::is_empty")]
    fields: &'a [Field],
}

fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

impl Serialize for Embed {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // discord.py omits an empty title, description or URL (spec §5.1).
        EmbedJson {
            title: non_empty(&self.title),
            url: non_empty(&self.url),
            color: self.color,
            kind: "rich",
            description: non_empty(&self.description),
            author: self.author.as_deref().map(|name| NameJson { name }),
            footer: self.footer.as_deref().map(|text| TextJson { text }),
            fields: &self.fields,
        }
        .serialize(serializer)
    }
}

impl Embed {
    pub fn new(title: &str, description: Option<String>, color: u32) -> Embed {
        Embed {
            title: Some(title.to_string()),
            description,
            color: Some(color),
            ..Embed::default()
        }
    }

    /// `len(embed)` (discord.py): title, description, fields, footer and author name.
    pub fn len(&self) -> usize {
        let opt = |s: &Option<String>| s.as_deref().map_or(0, pystr::char_len);
        opt(&self.title)
            + opt(&self.description)
            + self
                .fields
                .iter()
                .map(|f| pystr::char_len(&f.name) + pystr::char_len(&f.value))
                .sum::<usize>()
            + opt(&self.footer)
            + opt(&self.author)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `formatter.add_field`: trim then strip both; skipped when either is empty.
    pub fn add_field(&mut self, name: &str, value: Option<&str>, inline: bool) {
        let name = trim(name, FIELD_NAME_LIMIT);
        let value = trim(value.unwrap_or(""), FIELD_VALUE_LIMIT);
        let name = pystr::strip(&name);
        let value = pystr::strip(&value);
        if name.is_empty() || value.is_empty() {
            return;
        }
        self.fields.push(Field {
            name: name.to_string(),
            value: value.to_string(),
            inline,
        });
    }

    /// `formatter.fit_embed`: shorten the description, then drop trailing fields, to stay within
    /// 6000 code points.
    pub fn fit(mut self) -> Embed {
        let total = |e: &Embed| e.len() as i64 - EMBED_TOTAL_LIMIT as i64;
        let mut overflow = total(&self);
        if overflow > 0 {
            if let Some(desc) = self.description.as_deref().filter(|d| !d.is_empty()) {
                let len = pystr::char_len(desc) as i64;
                let keep = usize::try_from((len - overflow).max(0)).unwrap_or(0);
                let cut = trim(desc, keep);
                self.description = if cut.is_empty() { None } else { Some(cut) };
                overflow = total(&self);
            }
        }
        while overflow > 0 && !self.fields.is_empty() {
            self.fields.pop();
            overflow = total(&self);
        }
        self
    }

    /// The embed as a JSON value.
    pub fn to_value(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

/// `create_job_embed(job)` (spec §5.2): raw-team emoji and footer (Q3).
pub fn job_embed(job: &JobPosting) -> Embed {
    let title = format!("{} {}", messages::team_emoji(&job.team), job.job_title);
    let mut embed = Embed {
        title: Some(trim(&title, TITLE_LIMIT)),
        url: (!job.job_url.is_empty()).then(|| job.job_url.clone()),
        color: Some(BLURPLE),
        description: Some(trim(
            job.description_summary.as_deref().unwrap_or(""),
            DESCRIPTION_LIMIT,
        )),
        author: Some(trim(&job.company_name, AUTHOR_NAME_LIMIT)),
        ..Embed::default()
    };
    if job.work_model.is_some() || job.remote_friendly.is_some() {
        let work_model = match &job.work_model {
            Some(w) => w.as_str(),
            None if job.remote_friendly == Some(true) => messages::REMOTE,
            None => messages::ONSITE,
        };
        embed.add_field(messages::FIELD_WORK_MODEL, Some(work_model), true);
    }
    embed.add_field(messages::FIELD_LOCATION, job.location.as_deref(), true);
    embed.add_field(messages::FIELD_SENIORITY, job.seniority.as_deref(), true);
    embed.add_field(messages::FIELD_CONTRACT, job.contract_type.as_deref(), true);
    embed.add_field(
        messages::FIELD_COMPENSATION,
        job.compensation.as_deref(),
        true,
    );
    let skills = job.skills.join(messages::LIST_SEPARATOR);
    embed.add_field(messages::FIELD_SKILLS, Some(&skills), false);
    let titles = job.known_titles.join(messages::LIST_SEPARATOR);
    embed.add_field(messages::FIELD_KNOWN_TITLES, Some(&titles), false);
    embed.footer = Some(trim(&messages::team_footer(&job.team), FOOTER_TEXT_LIMIT));
    embed.fit()
}

/// `create_error_embed(title, description, details)` (ERR-1, spec §5.6).
pub fn error_embed(title: &str, description: &str, details: Option<&str>) -> Embed {
    let mut embed = Embed {
        title: Some(trim(&messages::error_title(title), TITLE_LIMIT)),
        description: Some(trim(description, DESCRIPTION_LIMIT)),
        color: Some(RED),
        ..Embed::default()
    };
    if let Some(details) = details.filter(|d| !d.is_empty()) {
        embed.add_field(messages::FIELD_DETAILS, Some(details), false);
    }
    embed.fit()
}

/// The "no jobs" card of `post` and `preview`: STR-16, details = the issues or STR-15.
pub fn no_jobs_card(title: &str, issues: &[String]) -> Embed {
    let details = if issues.is_empty() {
        messages::INSPECT_REFERENCE.to_string()
    } else {
        issues.join("\n")
    };
    error_embed(title, messages::NO_LISTINGS, Some(&details))
}

/// The card sent when admission failed (STR-N4/N5).
pub fn not_started_card(title: &str) -> Embed {
    error_embed(
        title,
        messages::NOT_STARTED,
        Some(messages::TRY_AGAIN_LATER),
    )
}

/// `_build_post_summary_embed(posted, issues)` (spec §5.3). `posted` holds STR-19 lines.
pub fn summary_embed(posted_lines: &[String], issues: &[String]) -> Embed {
    let description = if posted_lines.is_empty() {
        messages::ROUTING_ERRORS.to_string()
    } else {
        posted_lines.join("\n")
    };
    let color = if posted_lines.is_empty() {
        ORANGE
    } else {
        GREEN
    };
    let mut embed = Embed::new(
        messages::SUMMARY_TITLE,
        Some(trim(&description, DESCRIPTION_LIMIT)),
        color,
    );
    let count = posted_lines.len().to_string();
    embed.add_field(messages::FIELD_JOBS_POSTED, Some(&count), true);
    if !issues.is_empty() {
        embed.add_field(messages::FIELD_NOTES, Some(&issues.join("\n")), false);
    }
    embed.fit()
}

/// The preview embed (spec §3.5): `lines` are STR-23 entries, `jobs_found` is the total found.
pub fn preview_embed(lines: &[String], jobs_found: usize, issues: &[String]) -> Embed {
    let mut embed = Embed::new(
        messages::PREVIEW_TITLE,
        Some(trim(&lines.join("\n"), DESCRIPTION_LIMIT)),
        BLURPLE,
    );
    let count = jobs_found.to_string();
    embed.add_field(messages::FIELD_JOBS_FOUND, Some(&count), true);
    if !issues.is_empty() {
        embed.add_field(messages::FIELD_NOTES, Some(&issues.join("\n")), false);
    }
    embed.fit()
}

/// The status embed (spec §3.3; Python does not call `fit_embed` here).
pub fn status_embed(lines: &[String], cached_routes: usize) -> Embed {
    let description = trim(&lines.join("\n"), DESCRIPTION_LIMIT);
    let description = if description.is_empty() {
        messages::NO_TEAM_CHANNELS.to_string()
    } else {
        description
    };
    let mut embed = Embed::new(messages::STATUS_TITLE, Some(description), BLURPLE);
    embed.footer = Some(messages::cached_routes(cached_routes));
    embed
}

/// The interim embed (F9): `⏳ Job posting in progress`, STR-N14, blurple.
pub fn interim_embed(pending: usize, total: usize) -> Embed {
    Embed::new(
        messages::INTERIM_TITLE,
        Some(messages::interim(pending, total)),
        BLURPLE,
    )
    .fit()
}

#[derive(Serialize)]
struct AllowedMentions {
    parse: [&'static str; 0],
}

const NO_MENTIONS: AllowedMentions = AllowedMentions { parse: [] };

#[derive(Serialize)]
struct MessageData<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    embeds: Option<&'a [Embed]>,
    flags: u32,
    allowed_mentions: AllowedMentions,
}

#[derive(Serialize)]
struct Callback<'a> {
    #[serde(rename = "type")]
    kind: u8,
    data: MessageData<'a>,
}

fn to_json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// The PING answer: `{"type":1}`.
pub fn pong() -> String {
    "{\"type\":1}".to_string()
}

/// A deferred ephemeral answer: `{"type":5,"data":{"flags":64}}`.
pub fn deferred() -> String {
    "{\"type\":5,\"data\":{\"flags\":64}}".to_string()
}

/// An immediate ephemeral message with plain content (type 4).
pub fn ephemeral_content(content: &str) -> String {
    to_json(&Callback {
        kind: 4,
        data: MessageData {
            content: Some(content),
            embeds: None,
            flags: EPHEMERAL,
            allowed_mentions: NO_MENTIONS,
        },
    })
}

/// An immediate ephemeral message with one embed (type 4).
pub fn ephemeral_embed(embed: &Embed) -> String {
    to_json(&Callback {
        kind: 4,
        data: MessageData {
            content: None,
            embeds: Some(std::slice::from_ref(embed)),
            flags: EPHEMERAL,
            allowed_mentions: NO_MENTIONS,
        },
    })
}

#[derive(Serialize)]
struct EditOriginal<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<&'a str>,
    embeds: &'a [Embed],
    allowed_mentions: AllowedMentions,
}

/// `PATCH @original` with one embed (F8).
pub fn edit_original(embed: &Embed) -> String {
    to_json(&EditOriginal {
        content: None,
        embeds: std::slice::from_ref(embed),
        allowed_mentions: NO_MENTIONS,
    })
}

/// `PATCH @original` with the STR-03 fallback (trimmed to 2000) and no embed (F8).
pub fn edit_original_fallback(content: &str) -> String {
    let content = trim(content, MESSAGE_CONTENT_LIMIT);
    to_json(&EditOriginal {
        content: Some(&content),
        embeds: &[],
        allowed_mentions: NO_MENTIONS,
    })
}

#[derive(Serialize)]
struct ChannelPost<'a> {
    embeds: &'a [Embed],
    allowed_mentions: AllowedMentions,
    nonce: &'a str,
    enforce_nonce: bool,
}

/// `POST /channels/{id}/messages` with the job embed, a nonce and `enforce_nonce` (F6).
pub fn channel_post(embed: &Embed, nonce: &str) -> String {
    to_json(&ChannelPost {
        embeds: std::slice::from_ref(embed),
        allowed_mentions: NO_MENTIONS,
        nonce,
        enforce_nonce: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn lead_artist() -> JobPosting {
        JobPosting::from_dict(&json!({
            "job_title": "Lead Artist",
            "company_name": "Pixel Forge",
            "job_url": "https://jobs.example.com/artist",
            "team": "art",
            "location": "Paris",
            "seniority": "Lead",
            "contract_type": "Full-time",
            "remote_friendly": true,
            "compensation": "45-55k EUR",
            "description_summary": "Craft stylised worlds.",
            "skills": ["Photoshop", "Blender"],
            "known_titles": ["Skybound Saga"],
        }))
    }

    #[test]
    fn trim_matches_formatter() {
        // FMT-03.
        assert_eq!(trim("abcdef", 10), "abcdef");
        assert_eq!(trim("abcdef", 4), "abc…");
        assert_eq!(trim("", 5), "");
        assert_eq!(pystr::char_len(&trim(&"x".repeat(5000), 1024)), 1024);
        assert_eq!(trim("abcdef", 1), "a");
        assert_eq!(trim("abcdef", 0), "");
        assert_eq!(trim("éééé", 3), "éé…");
    }

    #[test]
    fn job_embed_probed_payload() {
        // spec §5.2 probed payload (FMT-01).
        let e = job_embed(&lead_artist());
        let v = e.to_value();
        assert_eq!(
            v,
            json!({"title":"🎨 Lead Artist","url":"https://jobs.example.com/artist","color":5793266,"type":"rich",
             "description":"Craft stylised worlds.","author":{"name":"Pixel Forge"},"footer":{"text":"Team: art"},
             "fields":[{"name":"🏡 Work Model","value":"Remote","inline":true},{"name":"📍 Location","value":"Paris","inline":true},
              {"name":"📈 Seniority","value":"Lead","inline":true},{"name":"📜 Contract","value":"Full-time","inline":true},
              {"name":"💰 Compensation","value":"45-55k EUR","inline":true},{"name":"🛠️ Skills","value":"Photoshop, Blender","inline":false},
              {"name":"🎮 Known Titles","value":"Skybound Saga","inline":false}]})
        );
        let producer = JobPosting::from_dict(&json!({"job_title": "Producer", "team": "design"}));
        let v = job_embed(&producer).to_value();
        assert_eq!(v["title"], "🎯 Producer");
        assert_eq!(v["footer"]["text"], "Team: design");
        assert!(v.get("url").is_none());
        assert!(v.get("description").is_none());
    }

    #[test]
    fn job_embed_respects_discord_limits() {
        // FMT-04.
        let big = "x".repeat(5000);
        let job = JobPosting::from_dict(&json!({
            "job_title": big, "company_name": big, "job_url": "https://e.com/x",
            "description_summary": big, "location": big, "seniority": "   ",
            "contract_type": big, "compensation": big, "work_model": big,
            "skills": [big, big], "known_titles": [big],
        }));
        let e = job_embed(&job);
        assert!(pystr::char_len(e.title.as_deref().unwrap()) <= 256);
        assert!(pystr::char_len(e.author.as_deref().unwrap()) <= 256);
        assert!(pystr::char_len(e.description.as_deref().unwrap_or("")) <= 4096);
        for f in &e.fields {
            assert!(!f.value.is_empty() && pystr::char_len(&f.value) <= 1024);
            assert!(!f.name.is_empty() && pystr::char_len(&f.name) <= 256);
            assert_ne!(f.name, messages::FIELD_SENIORITY);
        }
        assert!(e.len() <= 6000);
    }

    #[test]
    fn fit_embed_drops_trailing_fields() {
        // FMT-05.
        let mut e = Embed::new("t", None, BLURPLE);
        for i in 0..8 {
            e.add_field(&format!("f{i}"), Some(&"v".repeat(1024)), false);
        }
        let e = e.fit();
        assert!(e.len() <= 6000);
        assert_eq!(e.fields[0].name, "f0");
    }

    #[test]
    fn error_embed_details() {
        // FMT-02, FMT-06.
        let e = error_embed("Post failed", "No job listings were detected.", Some("d"));
        let v = e.to_value();
        assert_eq!(
            v,
            json!({"title":"⚠️ Post failed","color":15158332,"type":"rich","description":"No job listings were detected.",
                   "fields":[{"name":"Details","value":"d","inline":false}]})
        );
        let long = "y".repeat(5000);
        let e = error_embed("T", &long, Some(&long));
        assert!(pystr::char_len(e.description.as_deref().unwrap()) <= 4096);
        assert!(pystr::char_len(&e.fields[0].value) <= 1024);
        assert!(e.len() <= 6000);
    }

    #[test]
    fn summary_within_limits() {
        // CLI-22.
        let posted: Vec<String> = (0..40)
            .map(|i| messages::summary_line(&"t".repeat(200), &"c".repeat(200), &i.to_string()))
            .collect();
        let issues: Vec<String> = (0..50).map(|_| "i".repeat(300)).collect();
        let e = summary_embed(&posted, &issues);
        assert!(pystr::char_len(e.description.as_deref().unwrap()) <= 4096);
        assert!(e.fields.iter().all(|f| pystr::char_len(&f.value) <= 1024));
        assert!(e.len() <= 6000);
        assert_eq!(e.color, Some(GREEN));
        let e = summary_embed(
            &[],
            &["Skipped duplicate `Animator` (https://cdn.example.com/p.png).".into()],
        );
        assert_eq!(e.description.as_deref(), Some(messages::ROUTING_ERRORS));
        assert_eq!(e.color, Some(ORANGE));
    }

    #[test]
    fn summary_probed_example() {
        let e = summary_embed(&[messages::summary_line("Animator", "S", "1")], &[]);
        assert_eq!(
            e.to_value(),
            json!({"title":"📬 Job posting summary","description":"• Animator @ S → <#1>","color":3066993,"type":"rich",
                   "fields":[{"name":"Jobs Posted","value":"1","inline":true}]})
        );
    }

    #[test]
    fn status_probed_example() {
        let e = status_embed(
            &[
                messages::status_found("art", 1),
                messages::status_found("dev", 2),
            ],
            2,
        );
        assert_eq!(
            e.to_value(),
            json!({"title":"📊 la-commu-discord-bot status","description":"✅ `art` → <#1>\n✅ `dev` → <#2>",
                   "color":5793266,"footer":{"text":"Cached routes: 2"},"type":"rich"})
        );
    }

    #[test]
    fn every_payload_has_parse_empty() {
        // CLI-05: type 4 (content and embed), PATCH, fallback, channel post, interim.
        let e = job_embed(&lead_artist());
        let payloads = [
            ephemeral_content(messages::RUN_IN_SERVER),
            ephemeral_embed(&e),
            edit_original(&e),
            edit_original_fallback("x"),
            channel_post(&e, "lc1-0"),
            edit_original(&interim_embed(1, 2)),
        ];
        for p in payloads {
            let v: Value = serde_json::from_str(&p).unwrap();
            let am = v
                .get("allowed_mentions")
                .or_else(|| v["data"].get("allowed_mentions"));
            assert_eq!(am, Some(&json!({"parse": []})), "{p}");
        }
        let v: Value = serde_json::from_str(&ephemeral_content("x")).unwrap();
        assert_eq!(v["type"], 4);
        assert_eq!(v["data"]["flags"], 64);
        let v: Value = serde_json::from_str(&channel_post(&e, "lcx-1")).unwrap();
        assert_eq!(v["nonce"], "lcx-1");
        assert_eq!(v["enforce_nonce"], true);
        let v: Value = serde_json::from_str(&edit_original_fallback(&"z".repeat(3000))).unwrap();
        assert_eq!(pystr::char_len(v["content"].as_str().unwrap()), 2000);
        assert_eq!(v["embeds"], json!([]));
        assert_eq!(deferred(), r#"{"type":5,"data":{"flags":64}}"#);
        assert_eq!(pong(), r#"{"type":1}"#);
    }
}
