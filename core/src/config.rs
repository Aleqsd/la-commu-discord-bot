//! Configuration (spec §2 and design 1.6): vars and secrets parsed with Python's semantics and
//! the verbatim error messages of `bot/config.py`, plus the Worker's new vars.
//!
//! The glue reads every name in [`ALL_NAMES`] from the `Env` (vars and secrets) into a
//! [`RawConfig`], then calls [`Config::parse`] once per isolate.

use std::collections::BTreeMap;

use rustc_hash::FxHashSet;

use crate::extract::Limits;
use crate::io::Level;
use crate::pystr;

/// Every variable and secret the Worker reads (`PORT` and `MAX_IMAGE_BYTES` are dropped,
/// spec §17 D7/D8).
pub const ALL_NAMES: [&str; 30] = [
    "DISCORD_BOT_TOKEN",
    "OPENAI_API_KEY",
    "DISCORD_PUBLIC_KEY",
    "JOB_TEAM_CHANNEL_IDS",
    "JOBBOT_TRUSTED_USER_IDS",
    "JOBBOT_GUILD_IDS",
    "ADMIN_TOKEN",
    "LOG_LEVEL",
    "OPENAI_MODEL",
    "OPENAI_IMAGE_MODEL",
    "OPENAI_TEMPERATURE",
    "OPENAI_REASONING_EFFORT",
    "MAX_SCRAPE_BYTES",
    "REQUEST_TIMEOUT",
    "RESPONSE_TIMEOUT",
    "JOBBOT_MAX_REQUESTS_PER_HOUR",
    "JOBBOT_MAX_REQUESTS_PER_DAY",
    "SOURCE_LANES",
    "MAX_JOBS_PER_SOURCE",
    "MAX_JOBS_PER_REQUEST",
    "DAILY_SOURCES_MAX",
    "DAILY_ROWS_MAX",
    "EXTRACT_MAX_TAGS",
    "EXTRACT_MAX_SCANNED_TAGS",
    "EXTRACT_MAX_LINKS",
    "EXTRACT_MAX_HREFS",
    "FETCH_ACCEPT_ENCODING",
    "DEV_MODE",
    "OPENAI_BASE_URL",
    "DISCORD_DRY_RUN",
];

/// Default OpenAI endpoint.
pub const OPENAI_DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
/// Default model (`OpenAIConfig.model`).
pub const DEFAULT_MODEL: &str = "gpt-6.1-terra";

/// The raw values, by name (absent when unset).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawConfig(pub BTreeMap<String, String>);

impl RawConfig {
    pub fn new() -> Self {
        RawConfig::default()
    }

    /// Builder used by tests and the glue.
    pub fn with(mut self, name: &str, value: &str) -> Self {
        self.0.insert(name.to_string(), value.to_string());
        self
    }

    pub fn set(&mut self, name: &str, value: &str) {
        self.0.insert(name.to_string(), value.to_string());
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.get(name).map(String::as_str)
    }
}

/// `FETCH_ACCEPT_ENCODING`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptEncoding {
    /// The runtime negotiates and decompresses (httpx parity).
    Default,
    /// `Accept-Encoding: identity`.
    Identity,
}

/// OpenAI settings.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenAiConfig {
    pub api_key: String,
    pub model: String,
    /// `OPENAI_IMAGE_MODEL`, falling back to `model` when unset or empty.
    pub image_model: String,
    pub temperature: Option<f64>,
    pub reasoning_effort: Option<String>,
    /// `{base}/responses` is the endpoint.
    pub base_url: String,
}

/// The parsed configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub discord_token: String,
    pub openai: OpenAiConfig,
    /// Team → channel id, in configuration order (art, game_design, dev, others, then extras).
    pub team_channels: Vec<(String, u64)>,
    pub trusted_user_ids: FxHashSet<u64>,
    /// `JOBBOT_GUILD_IDS`; `None` means every guild.
    pub guild_ids: Option<FxHashSet<u64>>,
    pub max_scrape_bytes: usize,
    pub request_timeout_s: f64,
    pub response_timeout_s: f64,
    pub max_requests_per_hour: i64,
    pub max_requests_per_day: i64,
    pub source_lanes: u32,
    pub max_jobs_per_source: usize,
    pub max_jobs_per_request: usize,
    pub daily_sources_max: i64,
    pub daily_rows_max: i64,
    pub extract_limits: Limits,
    pub accept_encoding: AcceptEncoding,
    pub log_level: Level,
    /// `ADMIN_TOKEN`; `None` disables `/admin/*`.
    pub admin_token: Option<String>,
    pub dev_mode: bool,
    pub discord_dry_run: bool,
}

/// A fatal configuration error (logged as `🛑 Invalid configuration: {error}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Python `repr(str)` for error messages.
fn py_repr(s: &str) -> String {
    crate::jobs::py_repr(&serde_json::Value::String(s.to_string()))
}

/// Digits with single `_` separators between them (Python's numeric-literal rule).
fn digits_with_underscores(s: &str) -> Option<String> {
    if s.is_empty() || s.starts_with('_') || s.ends_with('_') || s.contains("__") {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '0'..='9' => out.push(c),
            '_' => {}
            _ => return None,
        }
    }
    Some(out)
}

/// Python `int(s)` (base 10): whitespace, a sign and `_` separators are accepted.
pub fn py_int(s: &str) -> Result<i128, String> {
    let fail = || format!("invalid literal for int() with base 10: {}", py_repr(s));
    let t = pystr::strip(s);
    let (negative, body) = match t.as_bytes().first() {
        Some(b'+') => (false, t.get(1..).unwrap_or("")),
        Some(b'-') => (true, t.get(1..).unwrap_or("")),
        _ => (false, t),
    };
    let digits = digits_with_underscores(body).ok_or_else(fail)?;
    let value: i128 = digits.parse().map_err(|_| fail())?;
    Ok(if negative { -value } else { value })
}

/// Python `float(s)`: whitespace, a sign, `inf`/`infinity`/`nan`, exponents and `_` separators.
pub fn py_float(s: &str) -> Result<f64, String> {
    let fail = || format!("could not convert string to float: {}", py_repr(s));
    let t = pystr::strip(s);
    let (negative, body) = match t.as_bytes().first() {
        Some(b'+') => (false, t.get(1..).unwrap_or("")),
        Some(b'-') => (true, t.get(1..).unwrap_or("")),
        _ => (false, t),
    };
    let lower = body.to_ascii_lowercase();
    let value = match lower.as_str() {
        "inf" | "infinity" => f64::INFINITY,
        "nan" => f64::NAN,
        _ => {
            let (mantissa, exponent) = match lower.find('e') {
                Some(i) => (
                    lower.get(..i).unwrap_or(""),
                    Some(lower.get(i + 1..).unwrap_or("")),
                ),
                None => (lower.as_str(), None),
            };
            let (int_part, frac_part) = match mantissa.find('.') {
                Some(i) => (
                    mantissa.get(..i).unwrap_or(""),
                    Some(mantissa.get(i + 1..).unwrap_or("")),
                ),
                None => (mantissa, None),
            };
            let int_digits = if int_part.is_empty() {
                String::new()
            } else {
                digits_with_underscores(int_part).ok_or_else(fail)?
            };
            let frac_digits = match frac_part {
                Some(f) if !f.is_empty() => digits_with_underscores(f).ok_or_else(fail)?,
                _ => String::new(),
            };
            if int_digits.is_empty() && frac_digits.is_empty() {
                return Err(fail());
            }
            let mut text = format!(
                "{}.{}",
                if int_digits.is_empty() {
                    "0"
                } else {
                    &int_digits
                },
                if frac_digits.is_empty() {
                    "0"
                } else {
                    &frac_digits
                }
            );
            if let Some(e) = exponent {
                let (sign, digits) = match e.as_bytes().first() {
                    Some(b'+') => ("", e.get(1..).unwrap_or("")),
                    Some(b'-') => ("-", e.get(1..).unwrap_or("")),
                    _ => ("", e),
                };
                let digits = digits_with_underscores(digits).ok_or_else(fail)?;
                text.push('e');
                text.push_str(sign);
                text.push_str(&digits);
            }
            text.parse::<f64>().map_err(|_| fail())?
        }
    };
    Ok(if negative { -value } else { value })
}

/// `_parse_team_channel_ids(raw)` (spec §2.1): the default map, updated in env order; a
/// duplicated team keeps its first position and takes the last value.
pub fn parse_team_channel_ids(raw: Option<&str>) -> Result<Vec<(String, u64)>, ConfigError> {
    let mut base: Vec<(String, i128)> = ["art", "game_design", "dev", "others"]
        .iter()
        .map(|t| (t.to_string(), 0))
        .collect();
    let Some(raw) = raw.filter(|r| !r.is_empty()) else {
        return finish_team_channels(base);
    };
    for item in raw.split(',') {
        if pystr::strip(item).is_empty() {
            continue;
        }
        let (team, id) = item.split_once(':').unwrap_or((item, ""));
        let team_key = pystr::lower(pystr::strip(team)).replace(' ', "_");
        let id = pystr::strip(id);
        if team_key.is_empty() || id.is_empty() {
            continue;
        }
        let channel_id = py_int(id).map_err(|_| {
            ConfigError(format!("Invalid channel ID '{id}' for team '{team_key}'."))
        })?;
        if channel_id <= 0 {
            return Err(ConfigError(format!(
                "Channel ID for team '{team_key}' must be a positive integer."
            )));
        }
        match base.iter_mut().find(|(t, _)| *t == team_key) {
            Some(entry) => entry.1 = channel_id,
            None => base.push((team_key, channel_id)),
        }
    }
    finish_team_channels(base)
}

fn finish_team_channels(base: Vec<(String, i128)>) -> Result<Vec<(String, u64)>, ConfigError> {
    let missing: Vec<&str> = base
        .iter()
        .filter(|(_, id)| *id <= 0)
        .map(|(t, _)| t.as_str())
        .collect();
    if !missing.is_empty() {
        return Err(ConfigError(format!(
            "Provide numeric IDs for all team channels via JOB_TEAM_CHANNEL_IDS. Missing: {}",
            missing.join(", ")
        )));
    }
    base.into_iter()
        .map(|(team, id)| match u64::try_from(id) {
            Ok(v) => Ok((team, v)),
            Err(_) => Err(ConfigError(format!(
                "Invalid channel ID '{id}' for team '{team}'."
            ))),
        })
        .collect()
}

/// `_parse_user_ids(raw)` (spec §2.2).
pub fn parse_user_ids(raw: Option<&str>) -> Result<FxHashSet<u64>, ConfigError> {
    parse_id_list(raw, "user", "JOBBOT_TRUSTED_USER_IDS")
}

fn parse_id_list(raw: Option<&str>, what: &str, name: &str) -> Result<FxHashSet<u64>, ConfigError> {
    let mut out = FxHashSet::default();
    let Some(raw) = raw.filter(|r| !r.is_empty()) else {
        return Ok(out);
    };
    for item in raw.split(',') {
        let value = pystr::strip(item);
        if value.is_empty() {
            continue;
        }
        let id = py_int(value)
            .map_err(|_| ConfigError(format!("Invalid {what} ID '{value}' in {name}.")))?;
        if id <= 0 {
            return Err(ConfigError(format!(
                "{} ID '{value}' in {name} must be positive.",
                capitalize(what)
            )));
        }
        let id = u64::try_from(id)
            .map_err(|_| ConfigError(format!("Invalid {what} ID '{value}' in {name}.")))?;
        out.insert(id);
    }
    Ok(out)
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(first) => first.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// `DISCORD_PUBLIC_KEY`: 64 hex characters (the app's Ed25519 `verify_key`).
pub fn parse_public_key(raw: Option<&str>) -> Option<[u8; 32]> {
    let hex = pystr::strip(raw?);
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (slot, pair) in out.iter_mut().zip(hex.as_bytes().chunks_exact(2)) {
        let hi = hex_digit(*pair.first()?)?;
        let lo = hex_digit(*pair.get(1)?)?;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// `LOG_LEVEL`: the level and, for an unknown value, the WARNING to log.
pub fn parse_log_level(raw: Option<&str>) -> (Level, Option<String>) {
    let Some(raw) = raw else {
        return (Level::Info, None);
    };
    let upper = pystr::strip(raw).to_ascii_uppercase();
    match upper.as_str() {
        "DEBUG" => (Level::Debug, None),
        "INFO" | "" => (Level::Info, None),
        "WARNING" | "WARN" => (Level::Warning, None),
        "ERROR" | "CRITICAL" | "FATAL" => (Level::Error, None),
        _ => (
            Level::Info,
            Some(format!("⚠️ Invalid LOG_LEVEL '{raw}'; using INFO")),
        ),
    }
}

fn int_var(raw: &RawConfig, name: &str, default: i128) -> Result<i128, ConfigError> {
    match raw.get(name) {
        None => Ok(default),
        Some(v) => py_int(v).map_err(ConfigError),
    }
}

fn float_var(raw: &RawConfig, name: &str, default: f64) -> Result<f64, ConfigError> {
    match raw.get(name) {
        None => Ok(default),
        Some(v) => py_float(v).map_err(ConfigError),
    }
}

fn bounded(
    raw: &RawConfig,
    name: &str,
    default: i128,
    min: i128,
    max: i128,
) -> Result<i128, ConfigError> {
    let v = int_var(raw, name, default)?;
    if v < min || v > max {
        return Err(ConfigError(format!(
            "{name} must be between {min} and {max}."
        )));
    }
    Ok(v)
}

fn to_usize(v: i128) -> usize {
    usize::try_from(v.max(0)).unwrap_or(usize::MAX)
}

fn is_loopback_url(url: &str) -> bool {
    match url::Url::parse(url) {
        Ok(u) => matches!(
            u.host_str(),
            Some("127.0.0.1") | Some("localhost") | Some("[::1]")
        ),
        Err(_) => false,
    }
}

impl Config {
    /// Parses the configuration. Returns the WARNING lines to log once per isolate (ignored
    /// dev overrides, an invalid `LOG_LEVEL`, an ignored weak `ADMIN_TOKEN`).
    pub fn parse(raw: &RawConfig) -> Result<(Config, Vec<String>), ConfigError> {
        let mut warnings = Vec::new();
        // The order of the checks is Python's (`load_config`).
        let discord_token = raw.get("DISCORD_BOT_TOKEN").unwrap_or("").to_string();
        if discord_token.is_empty() {
            return Err(ConfigError("DISCORD_BOT_TOKEN is required".into()));
        }
        let api_key = raw.get("OPENAI_API_KEY").unwrap_or("").to_string();
        if api_key.is_empty() {
            return Err(ConfigError("OPENAI_API_KEY is required".into()));
        }
        let team_channels = parse_team_channel_ids(raw.get("JOB_TEAM_CHANNEL_IDS"))?;
        let model = raw.get("OPENAI_MODEL").unwrap_or(DEFAULT_MODEL).to_string();
        let temperature = match raw.get("OPENAI_TEMPERATURE") {
            Some(v) if !pystr::strip(v).is_empty() => Some(py_float(v).map_err(ConfigError)?),
            _ => None,
        };
        let image_model = match raw.get("OPENAI_IMAGE_MODEL") {
            Some(m) if !m.is_empty() => m.to_string(),
            _ => model.clone(),
        };
        let max_scrape_bytes = int_var(raw, "MAX_SCRAPE_BYTES", 3_000_000)?;
        if max_scrape_bytes < 0 {
            return Err(ConfigError(
                "MAX_SCRAPE_BYTES must be a non-negative integer.".into(),
            ));
        }
        let request_timeout_s = float_var(raw, "REQUEST_TIMEOUT", 30.0)?;
        let response_timeout_s = float_var(raw, "RESPONSE_TIMEOUT", 60.0)?;
        let trusted_user_ids = parse_user_ids(raw.get("JOBBOT_TRUSTED_USER_IDS"))?;
        let max_requests_per_hour = int_var(raw, "JOBBOT_MAX_REQUESTS_PER_HOUR", 20)?;
        let max_requests_per_day = int_var(raw, "JOBBOT_MAX_REQUESTS_PER_DAY", 100)?;

        // New vars (design 1.6).
        let guild_ids = match raw.get("JOBBOT_GUILD_IDS") {
            Some(v) if !pystr::strip(v).is_empty() => {
                Some(parse_id_list(Some(v), "guild", "JOBBOT_GUILD_IDS")?)
            }
            _ => None,
        };
        let source_lanes = bounded(raw, "SOURCE_LANES", 2, 1, 5)?;
        let max_jobs_per_source = bounded(raw, "MAX_JOBS_PER_SOURCE", 50, 1, 1_000_000)?;
        let max_jobs_per_request = bounded(raw, "MAX_JOBS_PER_REQUEST", 100, 1, 1_000_000)?;
        let daily_sources_max = bounded(raw, "DAILY_SOURCES_MAX", 400, 1, i128::from(i64::MAX))?;
        let daily_rows_max = bounded(raw, "DAILY_ROWS_MAX", 20_000, 1, i128::from(i64::MAX))?;
        let max = i128::from(u32::MAX);
        let extract_limits = Limits {
            max_kept_tags: to_usize(bounded(raw, "EXTRACT_MAX_TAGS", 25_000, 1, max)?),
            max_scanned_tags: to_usize(bounded(raw, "EXTRACT_MAX_SCANNED_TAGS", 60_000, 1, max)?),
            max_links: to_usize(bounded(raw, "EXTRACT_MAX_LINKS", 500, 1, max)?),
            max_hrefs: to_usize(bounded(raw, "EXTRACT_MAX_HREFS", 1_500, 1, max)?),
            ..Limits::DEFAULT
        };
        let accept_encoding = match raw.get("FETCH_ACCEPT_ENCODING").map(pystr::strip) {
            None | Some("default") | Some("") => AcceptEncoding::Default,
            Some("identity") => AcceptEncoding::Identity,
            Some(_) => {
                return Err(ConfigError(
                    "FETCH_ACCEPT_ENCODING must be 'default' or 'identity'.".into(),
                ))
            }
        };
        let (log_level, level_warning) = parse_log_level(raw.get("LOG_LEVEL"));
        warnings.extend(level_warning);
        let reasoning_effort = raw
            .get("OPENAI_REASONING_EFFORT")
            .map(pystr::strip)
            .filter(|e| !e.is_empty())
            .map(str::to_string);

        // Dev-only overrides (m14): honoured only with DEV_MODE=1.
        let dev_mode = raw.get("DEV_MODE").map(pystr::strip) == Some("1");
        let mut base_url = OPENAI_DEFAULT_BASE_URL.to_string();
        let mut discord_dry_run = false;
        if dev_mode {
            if let Some(url) = raw.get("OPENAI_BASE_URL").filter(|u| !u.is_empty()) {
                if is_loopback_url(url) {
                    base_url = url.trim_end_matches('/').to_string();
                } else {
                    warnings.push(
                        "⚠️ Ignoring OPENAI_BASE_URL: its host must be 127.0.0.1 or localhost"
                            .to_string(),
                    );
                }
            }
            discord_dry_run = raw.get("DISCORD_DRY_RUN").map(pystr::strip) == Some("1");
        } else {
            for name in ["OPENAI_BASE_URL", "DISCORD_DRY_RUN"] {
                if raw.get(name).is_some_and(|v| !v.is_empty()) {
                    warnings.push(format!("⚠️ Ignoring {name} outside DEV_MODE"));
                }
            }
        }
        let admin_token = match raw.get("ADMIN_TOKEN").map(pystr::strip) {
            Some(t) if !t.is_empty() => {
                if dev_mode || t.len() >= 32 {
                    Some(t.to_string())
                } else {
                    warnings.push(
                        "⚠️ Ignoring ADMIN_TOKEN: it must be at least 32 characters".to_string(),
                    );
                    None
                }
            }
            _ => None,
        };

        let config = Config {
            discord_token,
            openai: OpenAiConfig {
                api_key,
                model,
                image_model,
                temperature,
                reasoning_effort,
                base_url,
            },
            team_channels,
            trusted_user_ids,
            guild_ids,
            max_scrape_bytes: to_usize(max_scrape_bytes),
            request_timeout_s,
            response_timeout_s,
            max_requests_per_hour: i64::try_from(max_requests_per_hour).unwrap_or(i64::MAX),
            max_requests_per_day: i64::try_from(max_requests_per_day).unwrap_or(i64::MAX),
            source_lanes: u32::try_from(source_lanes).unwrap_or(2),
            max_jobs_per_source: to_usize(max_jobs_per_source),
            max_jobs_per_request: to_usize(max_jobs_per_request),
            daily_sources_max: i64::try_from(daily_sources_max).unwrap_or(i64::MAX),
            daily_rows_max: i64::try_from(daily_rows_max).unwrap_or(i64::MAX),
            extract_limits,
            accept_encoding,
            log_level,
            admin_token,
            dev_mode,
            discord_dry_run,
        };
        Ok((config, warnings))
    }

    /// The configured channel of `team` (`config.team_channels.get(team)`).
    pub fn channel_for(&self, team: &str) -> Option<u64> {
        self.team_channels
            .iter()
            .find(|(t, _)| t == team)
            .map(|(_, id)| *id)
    }

    /// Seconds to milliseconds for a configured timeout (negative or NaN gives 0).
    pub fn seconds_to_ms(seconds: f64) -> u64 {
        if seconds.is_nan() || seconds <= 0.0 {
            0
        } else if seconds >= 1.0e12 {
            u64::MAX / 4
        } else {
            (seconds * 1000.0).round() as u64
        }
    }

    pub fn request_timeout_ms(&self) -> u64 {
        Config::seconds_to_ms(self.request_timeout_s)
    }

    pub fn response_timeout_ms(&self) -> u64 {
        Config::seconds_to_ms(self.response_timeout_s)
    }
}

/// A minimal valid configuration for tests (`make_bot` uses `{art:1, dev:2}`, which does not
/// load without the other two teams, so tests map all four).
pub fn test_raw_config() -> RawConfig {
    RawConfig::new()
        .with("DISCORD_BOT_TOKEN", "bot-token")
        .with("OPENAI_API_KEY", "sk-test")
        .with("JOB_TEAM_CHANNEL_IDS", "art:1,game_design:3,dev:2,others:4")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(raw: &RawConfig) -> String {
        Config::parse(raw).map(|_| ()).unwrap_err().0
    }

    #[test]
    fn verbatim_errors() {
        assert_eq!(err(&RawConfig::new()), "DISCORD_BOT_TOKEN is required");
        assert_eq!(
            err(&RawConfig::new().with("DISCORD_BOT_TOKEN", "t")),
            "OPENAI_API_KEY is required"
        );
        let base = RawConfig::new()
            .with("DISCORD_BOT_TOKEN", "t")
            .with("OPENAI_API_KEY", "k");
        assert_eq!(
            err(&base),
            "Provide numeric IDs for all team channels via JOB_TEAM_CHANNEL_IDS. Missing: art, game_design, dev, others"
        );
        assert_eq!(
            err(&base.clone().with("JOB_TEAM_CHANNEL_IDS", "art:x")),
            "Invalid channel ID 'x' for team 'art'."
        );
        assert_eq!(
            err(&base.clone().with("JOB_TEAM_CHANNEL_IDS", "Art Team:0")),
            "Channel ID for team 'art_team' must be a positive integer."
        );
        assert_eq!(
            err(&base.clone().with("JOB_TEAM_CHANNEL_IDS", "art:1,dev:2")),
            "Provide numeric IDs for all team channels via JOB_TEAM_CHANNEL_IDS. Missing: game_design, others"
        );
        let full = base.with("JOB_TEAM_CHANNEL_IDS", "art:1,game_design:2,dev:3,others:4");
        // OAI-24.
        assert_eq!(
            err(&full.clone().with("JOBBOT_TRUSTED_USER_IDS", "123,abc")),
            "Invalid user ID 'abc' in JOBBOT_TRUSTED_USER_IDS."
        );
        assert_eq!(
            err(&full.clone().with("JOBBOT_TRUSTED_USER_IDS", "-3")),
            "User ID '-3' in JOBBOT_TRUSTED_USER_IDS must be positive."
        );
        assert_eq!(
            err(&full.clone().with("MAX_SCRAPE_BYTES", "abc")),
            "invalid literal for int() with base 10: 'abc'"
        );
        assert_eq!(
            err(&full.clone().with("OPENAI_TEMPERATURE", "warm")),
            "could not convert string to float: 'warm'"
        );
        assert_eq!(
            err(&full.clone().with("SOURCE_LANES", "6")),
            "SOURCE_LANES must be between 1 and 5."
        );
    }

    #[test]
    fn team_order_and_duplicates() {
        // A duplicated team keeps its first position and takes the last value (P15).
        let t = parse_team_channel_ids(Some(
            "dev:3, art :1,Game Design:2,others:4,extra:9,art:7,game-design:5, :8,nocolon",
        ))
        .unwrap();
        assert_eq!(
            t,
            [
                ("art".to_string(), 7),
                ("game_design".to_string(), 2),
                ("dev".to_string(), 3),
                ("others".to_string(), 4),
                ("extra".to_string(), 9),
                ("game-design".to_string(), 5),
            ]
        );
    }

    #[test]
    fn oai_22_and_23() {
        // OAI-22 sets JOB_TEAM_CHANNEL_IDS explicitly (Q16).
        let (c, w) = Config::parse(&test_raw_config()).unwrap();
        assert!(w.is_empty());
        assert_eq!(c.openai.temperature, None);
        assert_eq!(c.openai.model, "gpt-6.1-terra");
        assert_eq!(c.openai.image_model, "gpt-6.1-terra");
        assert_eq!(c.response_timeout_s, 60.0);
        // OAI-23.
        let (c, _) = Config::parse(
            &test_raw_config()
                .with("JOBBOT_TRUSTED_USER_IDS", " 111, 222 ,")
                .with("JOBBOT_MAX_REQUESTS_PER_HOUR", "7"),
        )
        .unwrap();
        let mut ids: Vec<u64> = c.trusted_user_ids.iter().copied().collect();
        ids.sort_unstable();
        assert_eq!(ids, [111, 222]);
        assert_eq!(c.max_requests_per_hour, 7);
        assert_eq!(c.max_requests_per_day, 100);
    }

    #[test]
    fn python_number_parsing() {
        assert_eq!(py_int(" +3_000_000 "), Ok(3_000_000));
        assert_eq!(py_int("-5"), Ok(-5));
        assert!(py_int("1__0").is_err());
        assert!(py_int("_1").is_err());
        assert!(py_int("").is_err());
        assert_eq!(py_float(" 30 "), Ok(30.0));
        assert_eq!(py_float("1e3"), Ok(1000.0));
        assert_eq!(py_float(".5"), Ok(0.5));
        assert_eq!(py_float("5."), Ok(5.0));
        assert_eq!(py_float("-Infinity"), Ok(f64::NEG_INFINITY));
        assert!(py_float("nan").unwrap().is_nan());
        assert!(py_float("1e").is_err());
        assert!(py_float(".").is_err());
        assert_eq!(py_float("1_0.2_5"), Ok(10.25));
    }

    #[test]
    fn dev_overrides_and_extras() {
        let (c, w) = Config::parse(
            &test_raw_config()
                .with("OPENAI_BASE_URL", "http://127.0.0.1:8712/v1")
                .with("DISCORD_DRY_RUN", "1")
                .with("LOG_LEVEL", "verbose")
                .with("ADMIN_TOKEN", "short"),
        )
        .unwrap();
        assert_eq!(c.openai.base_url, OPENAI_DEFAULT_BASE_URL);
        assert!(!c.discord_dry_run);
        assert!(c.admin_token.is_none());
        assert_eq!(
            w,
            [
                "⚠️ Invalid LOG_LEVEL 'verbose'; using INFO",
                "⚠️ Ignoring OPENAI_BASE_URL outside DEV_MODE",
                "⚠️ Ignoring DISCORD_DRY_RUN outside DEV_MODE",
                "⚠️ Ignoring ADMIN_TOKEN: it must be at least 32 characters",
            ]
        );
        let (c, w) = Config::parse(
            &test_raw_config()
                .with("DEV_MODE", "1")
                .with("OPENAI_BASE_URL", "http://127.0.0.1:8712/v1/")
                .with("DISCORD_DRY_RUN", "1")
                .with("ADMIN_TOKEN", "dev-admin-token")
                .with("JOBBOT_GUILD_IDS", "5, 6")
                .with("FETCH_ACCEPT_ENCODING", "identity")
                .with("OPENAI_IMAGE_MODEL", ""),
        )
        .unwrap();
        assert!(w.is_empty());
        assert_eq!(c.openai.base_url, "http://127.0.0.1:8712/v1");
        assert!(c.discord_dry_run);
        assert_eq!(c.admin_token.as_deref(), Some("dev-admin-token"));
        assert_eq!(c.guild_ids.map(|g| g.len()), Some(2));
        assert_eq!(c.accept_encoding, AcceptEncoding::Identity);
        assert_eq!(c.openai.image_model, "gpt-6.1-terra");
        let (_, w) = Config::parse(
            &test_raw_config()
                .with("DEV_MODE", "1")
                .with("OPENAI_BASE_URL", "https://api.example.com/v1"),
        )
        .unwrap();
        assert_eq!(w.len(), 1);
    }

    #[test]
    fn public_key() {
        let hex = "ab".repeat(32);
        assert_eq!(parse_public_key(Some(&hex)), Some([0xab; 32]));
        assert_eq!(parse_public_key(Some("abc")), None);
        assert_eq!(parse_public_key(Some(&"zz".repeat(32))), None);
        assert_eq!(parse_public_key(None), None);
    }
}
