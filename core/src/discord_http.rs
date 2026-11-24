//! The Discord REST client (design 4): discord.py 2.6.3's retry policies for bot routes
//! (`HTTPClient.request`) and webhook routes (`AsyncWebhookAdapter.request`), its error text
//! (`HTTPException.__str__`), bucket pacing, a per-invocation subrequest budget and the breakers
//! that replace repeated failing calls. The transport (`io::DiscordTransport`) only sends.

use std::cell::{Cell, RefCell};
use std::fmt;

use rustc_hash::FxHashMap;
use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};

use crate::io::{
    DiscordHttpRequest, DiscordHttpResponse, DiscordTransport, HttpMethod, Logger, Timer,
    TransportError, TransportErrorKind,
};
use crate::jobs::py_number;

/// The API base the transport prefixes to every path.
pub const API_BASE: &str = "https://discord.com/api/v10";
/// The `User-Agent` Discord requires (PD §3.1).
pub const USER_AGENT: &str = "DiscordBot (https://github.com/Aleqsd/la-commu-discord-bot, 2.0.0)";
/// discord.py's attempts per request.
pub const MAX_ATTEMPTS: u32 = 5;
/// Per-attempt timeout (design 4.1).
pub const ATTEMPT_TIMEOUT_MS: u64 = 10_000;
/// Waits longer than this are not slept inside an invocation (design 4.2).
pub const MAX_SLEEP_MS: u64 = 10_000;

/// Bot routes (`Authorization: Bot`) or webhook routes (interaction token).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteKind {
    Bot,
    Webhook,
}

/// One logical request (several attempts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub method: HttpMethod,
    pub path: String,
    pub body: Option<String>,
    pub kind: RouteKind,
    pub max_attempts: u32,
    pub timeout_ms: u64,
}

impl Call {
    pub fn bot(method: HttpMethod, path: String, body: Option<String>) -> Call {
        Call {
            method,
            path,
            body,
            kind: RouteKind::Bot,
            max_attempts: MAX_ATTEMPTS,
            timeout_ms: ATTEMPT_TIMEOUT_MS,
        }
    }

    pub fn webhook(method: HttpMethod, path: String, body: Option<String>) -> Call {
        Call {
            kind: RouteKind::Webhook,
            ..Call::bot(method, path, body)
        }
    }

    /// The pacing bucket: the route with its major id (the path holds it).
    pub fn bucket(&self) -> String {
        format!("{} {}", self.method.as_str(), self.path)
    }
}

/// A JSON value that keeps object key order (Python dict order matters in error flattening).
#[derive(Debug, Clone, PartialEq)]
pub enum OJson {
    Null,
    Bool(bool),
    Num(serde_json::Number),
    Str(String),
    Arr(Vec<OJson>),
    Obj(Vec<(String, OJson)>),
}

impl<'de> Deserialize<'de> for OJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = OJson;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("any JSON value")
            }
            fn visit_unit<E>(self) -> Result<OJson, E> {
                Ok(OJson::Null)
            }
            fn visit_none<E>(self) -> Result<OJson, E> {
                Ok(OJson::Null)
            }
            fn visit_bool<E>(self, v: bool) -> Result<OJson, E> {
                Ok(OJson::Bool(v))
            }
            fn visit_i64<E>(self, v: i64) -> Result<OJson, E> {
                Ok(OJson::Num(v.into()))
            }
            fn visit_u64<E>(self, v: u64) -> Result<OJson, E> {
                Ok(OJson::Num(v.into()))
            }
            fn visit_f64<E>(self, v: f64) -> Result<OJson, E> {
                Ok(serde_json::Number::from_f64(v).map_or(OJson::Null, OJson::Num))
            }
            fn visit_str<E>(self, v: &str) -> Result<OJson, E> {
                Ok(OJson::Str(v.to_string()))
            }
            fn visit_string<E>(self, v: String) -> Result<OJson, E> {
                Ok(OJson::Str(v))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<OJson, A::Error> {
                let mut out = Vec::new();
                while let Some(item) = seq.next_element::<OJson>()? {
                    out.push(item);
                }
                Ok(OJson::Arr(out))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<OJson, A::Error> {
                let mut out: Vec<(String, OJson)> = Vec::new();
                while let Some((k, v)) = map.next_entry::<String, OJson>()? {
                    // A duplicated key keeps its first position and takes the last value.
                    match out.iter_mut().find(|(key, _)| *key == k) {
                        Some(slot) => slot.1 = v,
                        None => out.push((k, v)),
                    }
                }
                Ok(OJson::Obj(out))
            }
        }
        deserializer.deserialize_any(V)
    }
}

impl OJson {
    fn get(&self, key: &str) -> Option<&OJson> {
        match self {
            OJson::Obj(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }

    /// Python `repr(value)` (dict key order kept).
    pub fn repr(&self) -> String {
        match self {
            OJson::Null => "None".to_string(),
            OJson::Bool(true) => "True".to_string(),
            OJson::Bool(false) => "False".to_string(),
            OJson::Num(n) => py_number(n),
            OJson::Str(s) => crate::jobs::py_repr(&serde_json::Value::String(s.clone())),
            OJson::Arr(items) => format!(
                "[{}]",
                items.iter().map(OJson::repr).collect::<Vec<_>>().join(", ")
            ),
            OJson::Obj(items) => format!(
                "{{{}}}",
                items
                    .iter()
                    .map(|(k, v)| format!(
                        "{}: {}",
                        crate::jobs::py_repr(&serde_json::Value::String(k.clone())),
                        v.repr()
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    /// Python `str(value)`.
    pub fn py_str(&self) -> String {
        match self {
            OJson::Str(s) => s.clone(),
            other => other.repr(),
        }
    }

    fn truthy(&self) -> bool {
        match self {
            OJson::Null => false,
            OJson::Bool(b) => *b,
            OJson::Num(n) => n.as_f64().is_some_and(|f| f != 0.0),
            OJson::Str(s) => !s.is_empty(),
            OJson::Arr(a) => !a.is_empty(),
            OJson::Obj(o) => !o.is_empty(),
        }
    }
}

/// An error response body: JSON when `Content-Type` is exactly `application/json`
/// (`json_or_text`). Only error and 429 bodies are parsed this way, since the error text needs
/// Python's key order; successful bodies stay raw ([`Success`]).
#[derive(Debug, Clone, PartialEq)]
pub enum Data {
    Json(OJson),
    Text(String),
}

impl Data {
    pub fn from_response(response: &DiscordHttpResponse) -> Data {
        if is_json(response) && !response.body.is_empty() {
            if let Ok(v) = serde_json::from_str::<OJson>(&response.body) {
                return Data::Json(v);
            }
        }
        Data::Text(response.body.clone())
    }
}

/// `json_or_text`: only an exact `application/json` is JSON.
fn is_json(response: &DiscordHttpResponse) -> bool {
    response.content_type.as_deref() == Some("application/json")
}

/// `_flatten_error_dict`: dotted paths, `_errors` messages joined by spaces.
fn flatten_errors(d: &[(String, OJson)], prefix: &str, out: &mut Vec<(String, String)>) {
    for (k, v) in d {
        let key = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match v {
            OJson::Obj(inner) => match v.get("_errors") {
                Some(OJson::Arr(errors)) => {
                    let msgs: Vec<String> = errors
                        .iter()
                        .map(|e| e.get("message").map_or(String::new(), OJson::py_str))
                        .collect();
                    out.push((key, msgs.join(" ")));
                }
                Some(other) => out.push((key, other.py_str())),
                None => flatten_errors(inner, &key, out),
            },
            other => out.push((key, other.py_str())),
        }
    }
}

/// The canonical reason phrase of a status (Python `http.HTTPStatus`), or `""`.
pub fn reason_phrase(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        101 => "Switching Protocols",
        102 => "Processing",
        103 => "Early Hints",
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        203 => "Non-Authoritative Information",
        204 => "No Content",
        205 => "Reset Content",
        206 => "Partial Content",
        207 => "Multi-Status",
        208 => "Already Reported",
        226 => "IM Used",
        300 => "Multiple Choices",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        305 => "Use Proxy",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        406 => "Not Acceptable",
        407 => "Proxy Authentication Required",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        412 => "Precondition Failed",
        413 => "Content Too Large",
        414 => "URI Too Long",
        415 => "Unsupported Media Type",
        416 => "Range Not Satisfiable",
        417 => "Expectation Failed",
        418 => "I'm a Teapot",
        421 => "Misdirected Request",
        422 => "Unprocessable Content",
        423 => "Locked",
        424 => "Failed Dependency",
        425 => "Too Early",
        426 => "Upgrade Required",
        428 => "Precondition Required",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        451 => "Unavailable For Legal Reasons",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        505 => "HTTP Version Not Supported",
        506 => "Variant Also Negotiates",
        507 => "Insufficient Storage",
        508 => "Loop Detected",
        510 => "Not Extended",
        511 => "Network Authentication Required",
        _ => "",
    }
}

/// `discord.HTTPException` (design 4.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpError {
    pub status: u16,
    pub reason: String,
    /// `str(code)` (0 when absent).
    pub code: String,
    /// The JSON `code` when it is an integer (50027 detection).
    pub json_code: Option<i64>,
    pub text: String,
}

impl HttpError {
    /// Builds the exception of a response (`HTTPException.__init__`).
    pub fn from_response(response: &DiscordHttpResponse, data: &Data) -> HttpError {
        let reason = if response.status_text.is_empty() {
            reason_phrase(response.status).to_string()
        } else {
            response.status_text.clone()
        };
        let (code, json_code, text) = match data {
            Data::Json(obj @ OJson::Obj(_)) => {
                let code_value = obj.get("code");
                let code = code_value.map_or("0".to_string(), OJson::py_str);
                let json_code = match code_value {
                    Some(OJson::Num(n)) => n.as_i64(),
                    _ => None,
                };
                let base = obj.get("message").map_or(String::new(), OJson::py_str);
                let text = match obj.get("errors") {
                    Some(errors @ OJson::Obj(items)) if errors.truthy() => {
                        let mut flat = Vec::new();
                        flatten_errors(items, "", &mut flat);
                        let helpful: Vec<String> =
                            flat.iter().map(|(k, v)| format!("In {k}: {v}")).collect();
                        format!("{base}\n{}", helpful.join("\n"))
                    }
                    _ => base,
                };
                (code, json_code, text)
            }
            Data::Json(other) => ("0".to_string(), None, other.py_str()),
            Data::Text(t) => ("0".to_string(), None, t.clone()),
        };
        HttpError {
            status: response.status,
            reason,
            code,
            json_code,
            text,
        }
    }
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} (error code: {})",
            self.status, self.reason, self.code
        )?;
        if !self.text.is_empty() {
            write!(f, ": {}", self.text)?;
        }
        Ok(())
    }
}

/// Why a Discord call failed.
#[derive(Debug, Clone, PartialEq)]
pub enum DiscordError {
    /// An HTTP error (`Forbidden`, `NotFound`, `DiscordServerError`, `HTTPException`), possibly
    /// replayed by a breaker without a call.
    Http(HttpError),
    /// A JSON 429 with `Via` whose `retry_after` is over 10 s: not slept (design 4.2).
    RateLimited {
        retry_after_s: f64,
        error: HttpError,
    },
    /// No response after the last attempt (timeouts and `fetch` exceptions).
    Transport(TransportError),
    /// The invocation's external-subrequest budget is spent; nothing was sent.
    Budget,
}

impl DiscordError {
    /// The HTTP status, when there was a response.
    pub fn status(&self) -> Option<u16> {
        match self {
            DiscordError::Http(e) | DiscordError::RateLimited { error: e, .. } => Some(e.status),
            _ => None,
        }
    }

    /// The status for STR-03 (`Discord error {status}`).
    pub fn status_text(&self) -> String {
        match self {
            DiscordError::Http(e) | DiscordError::RateLimited { error: e, .. } => {
                e.status.to_string()
            }
            DiscordError::Transport(t) if t.kind == TransportErrorKind::Timeout => {
                "timeout".to_string()
            }
            DiscordError::Transport(_) => "network".to_string(),
            DiscordError::Budget => "budget".to_string(),
        }
    }

    /// A 404, or a 401 with code 50027 (an expired interaction token, design F8).
    pub fn is_expired_token(&self) -> bool {
        match self {
            DiscordError::Http(e) => {
                e.status == 404 || (e.status == 401 && e.json_code == Some(50027))
            }
            _ => false,
        }
    }
}

impl fmt::Display for DiscordError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DiscordError::Http(e) | DiscordError::RateLimited { error: e, .. } => e.fmt(f),
            DiscordError::Transport(t) => write!(f, "Discord request failed: {t}"),
            DiscordError::Budget => f.write_str("subrequest budget exhausted"),
        }
    }
}

/// A successful response. The body stays raw: each caller parses only the fields it needs
/// (design F2: the guild channel list keeps only `id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Success {
    pub status: u16,
    pub body: String,
    /// `Content-Type` is exactly `application/json` (`json_or_text`).
    pub json: bool,
}

impl Success {
    /// The body as `T` when it is JSON; `None` for a text body or a body `T` does not fit.
    pub fn parse<T: serde::de::DeserializeOwned>(&self) -> Option<T> {
        if !self.json {
            return None;
        }
        serde_json::from_str(&self.body).ok()
    }
}

/// `X-RateLimit-Reset-After`, else `Reset − now` (`_parse_ratelimit_header`), capped at 10 s.
fn pacing_delay_ms(response: &DiscordHttpResponse, now_ms: u64) -> u64 {
    let seconds = match response
        .ratelimit_reset_after
        .as_deref()
        .and_then(|v| v.trim().parse::<f64>().ok())
    {
        Some(s) => s,
        None => match response
            .ratelimit_reset
            .as_deref()
            .and_then(|v| v.trim().parse::<f64>().ok())
        {
            Some(reset) => reset - now_ms as f64 / 1000.0,
            None => 0.0,
        },
    };
    if seconds.is_nan() || seconds <= 0.0 {
        0
    } else {
        ((seconds * 1000.0).ceil() as u64).min(MAX_SLEEP_MS)
    }
}

/// The per-invocation Discord client.
pub struct DiscordClient<'a, T, Tm, L> {
    transport: &'a T,
    timer: &'a Tm,
    log: &'a L,
    budget: Cell<u32>,
    dispatch_breaker: RefCell<Option<HttpError>>,
    channel_breakers: RefCell<FxHashMap<String, HttpError>>,
    buckets: RefCell<FxHashMap<String, u64>>,
}

impl<'a, T: DiscordTransport, Tm: Timer, L: Logger> DiscordClient<'a, T, Tm, L> {
    /// A client allowed `budget` attempts (external subrequests) in this invocation.
    pub fn new(transport: &'a T, timer: &'a Tm, log: &'a L, budget: u32) -> Self {
        DiscordClient {
            transport,
            timer,
            log,
            budget: Cell::new(budget),
            dispatch_breaker: RefCell::new(None),
            channel_breakers: RefCell::new(FxHashMap::default()),
            buckets: RefCell::new(FxHashMap::default()),
        }
    }

    /// Attempts left.
    pub fn remaining_budget(&self) -> u32 {
        self.budget.get()
    }

    /// Whether bot routes are cut off (401 or Cloudflare-level 429 seen).
    pub fn dispatch_breaker(&self) -> Option<HttpError> {
        self.dispatch_breaker.borrow().clone()
    }

    fn open_dispatch_breaker(&self, error: &HttpError) {
        if self.dispatch_breaker.borrow().is_none() {
            self.log.error(&format!(
                "🔌 Discord refused the bot ({}); no more calls in this dispatch",
                error.status
            ));
            *self.dispatch_breaker.borrow_mut() = Some(error.clone());
        }
    }

    /// The error a channel answered to a post (403/404) in this invocation.
    pub fn channel_breaker(&self, channel_id: &str) -> Option<HttpError> {
        self.channel_breakers.borrow().get(channel_id).cloned()
    }

    /// Stops further posts to a channel that answered 403 or 404.
    pub fn open_channel_breaker(&self, channel_id: &str, error: &HttpError) {
        self.channel_breakers
            .borrow_mut()
            .insert(channel_id.to_string(), error.clone());
    }

    async fn pace(&self, bucket: &str) {
        let ready = self.buckets.borrow().get(bucket).copied();
        if let Some(ready) = ready {
            let now = self.timer.now_ms();
            if ready > now {
                self.timer.sleep((ready - now).min(MAX_SLEEP_MS)).await;
            }
        }
    }

    /// Sends `call` with its route's retry policy (design 4.2).
    pub async fn request(&self, call: &Call) -> Result<Success, DiscordError> {
        if call.kind == RouteKind::Bot {
            if let Some(e) = self.dispatch_breaker() {
                return Err(DiscordError::Http(e));
            }
        }
        let bucket = call.bucket();
        let request = DiscordHttpRequest {
            method: call.method,
            path: call.path.clone(),
            body: call.body.clone(),
            bot_auth: call.kind == RouteKind::Bot,
            timeout_ms: call.timeout_ms,
        };
        let attempts = call.max_attempts.max(1);
        let mut last: Option<(DiscordHttpResponse, Data)> = None;
        for attempt in 0..attempts {
            let backoff = u64::from(1 + 2 * attempt) * 1000;
            let is_last = attempt + 1 == attempts;
            if self.budget.get() == 0 {
                return Err(DiscordError::Budget);
            }
            self.budget.set(self.budget.get() - 1);
            self.pace(&bucket).await;
            let response = match self.transport.send(&request).await {
                Ok(r) => r,
                Err(e) => {
                    // Timeouts and fetch exceptions count as connection resets (retried).
                    if is_last {
                        return Err(DiscordError::Transport(e));
                    }
                    self.timer.sleep(backoff).await;
                    continue;
                }
            };
            if response.ratelimit_remaining.as_deref() == Some("0") && response.status != 429 {
                let delay = pacing_delay_ms(&response, self.timer.now_ms());
                if delay > 0 {
                    let until = self.timer.now_ms() + delay;
                    self.buckets.borrow_mut().insert(bucket.clone(), until);
                }
            }
            if (200..300).contains(&response.status) {
                return Ok(Success {
                    status: response.status,
                    json: is_json(&response),
                    body: response.body,
                });
            }
            let data = Data::from_response(&response);
            let error = HttpError::from_response(&response, &data);
            if response.status == 429 {
                let via = response.via.as_deref().is_some_and(|v| !v.is_empty());
                let retry_after = match &data {
                    Data::Json(obj) => match obj.get("retry_after") {
                        Some(OJson::Num(n)) => n.as_f64(),
                        _ => None,
                    },
                    Data::Text(_) => None,
                };
                let cloudflare = !via || matches!(data, Data::Text(_));
                if cloudflare {
                    // Banned by Cloudflare more than likely: no retry.
                    if call.kind == RouteKind::Bot {
                        self.open_dispatch_breaker(&error);
                    }
                    return Err(DiscordError::Http(error));
                }
                let Some(retry_after) = retry_after else {
                    return Err(DiscordError::Http(error));
                };
                if retry_after * 1000.0 > MAX_SLEEP_MS as f64 {
                    return Err(DiscordError::RateLimited {
                        retry_after_s: retry_after,
                        error,
                    });
                }
                if !is_last {
                    self.timer
                        .sleep((retry_after.max(0.0) * 1000.0).ceil() as u64)
                        .await;
                }
                last = Some((response, data));
                continue;
            }
            let retry_5xx = match call.kind {
                RouteKind::Bot => matches!(response.status, 500 | 502 | 504 | 524),
                RouteKind::Webhook => response.status >= 500,
            };
            if retry_5xx {
                if !is_last {
                    self.timer.sleep(backoff).await;
                }
                last = Some((response, data));
                continue;
            }
            if call.kind == RouteKind::Bot && response.status == 401 {
                self.open_dispatch_breaker(&error);
            }
            return Err(DiscordError::Http(error));
        }
        match last {
            Some((response, data)) => Err(DiscordError::Http(HttpError::from_response(
                &response, &data,
            ))),
            None => Err(DiscordError::Budget),
        }
    }

    /// `GET /channels/{id}` (bot route).
    pub async fn get_channel(&self, channel_id: &str) -> Result<Success, DiscordError> {
        self.request(&Call::bot(
            HttpMethod::Get,
            format!("/channels/{channel_id}"),
            None,
        ))
        .await
    }

    /// `GET /guilds/{id}/channels` (bot route) with `attempts` and a per-attempt timeout.
    pub async fn guild_channels(
        &self,
        guild_id: &str,
        attempts: u32,
        timeout_ms: u64,
    ) -> Result<Success, DiscordError> {
        self.request(&Call {
            max_attempts: attempts,
            timeout_ms,
            ..Call::bot(
                HttpMethod::Get,
                format!("/guilds/{guild_id}/channels"),
                None,
            )
        })
        .await
    }

    /// `POST /channels/{id}/messages` (bot route), skipped while the channel breaker is open.
    pub async fn post_message(
        &self,
        channel_id: &str,
        body: String,
    ) -> Result<Success, DiscordError> {
        if let Some(e) = self.channel_breaker(channel_id) {
            return Err(DiscordError::Http(e));
        }
        let result = self
            .request(&Call::bot(
                HttpMethod::Post,
                format!("/channels/{channel_id}/messages"),
                Some(body),
            ))
            .await;
        if let Err(DiscordError::Http(e)) = &result {
            if e.status == 403 || e.status == 404 {
                self.open_channel_breaker(channel_id, e);
            }
        }
        result
    }

    /// `PATCH /webhooks/{app}/{token}/messages/@original` (webhook route).
    pub async fn edit_original(
        &self,
        app_id: &str,
        token: &str,
        body: String,
    ) -> Result<Success, DiscordError> {
        self.request(&Call::webhook(
            HttpMethod::Patch,
            format!("/webhooks/{app_id}/{token}/messages/@original"),
            Some(body),
        ))
        .await
    }
}

/// The path with a webhook token redacted, for dry-run logs (`/webhooks/{app}/[redacted]/…`).
pub fn redact_path(path: &str) -> String {
    let mut parts: Vec<&str> = path.split('/').collect();
    if parts.get(1) == Some(&"webhooks") && parts.len() > 3 {
        if let Some(slot) = parts.get_mut(3) {
            *slot = "[redacted]";
        }
    }
    parts.join("/")
}

/// The ids of a `GET /guilds/{id}/channels` answer: a typed parse of the raw body that keeps
/// only `id` and skips every other field (design F2). A body that is not a channel list gives
/// no id.
pub fn channel_ids(success: &Success) -> Vec<String> {
    #[derive(serde::Deserialize)]
    struct Channel {
        #[serde(default)]
        id: Option<String>,
    }
    serde_json::from_str::<Vec<Channel>>(&success.body)
        .map(|list| list.into_iter().filter_map(|c| c.id).collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resp(status: u16, ct: Option<&str>, body: &str) -> DiscordHttpResponse {
        DiscordHttpResponse {
            status,
            content_type: ct.map(str::to_string),
            body: body.to_string(),
            ..DiscordHttpResponse::default()
        }
    }

    #[test]
    fn error_text() {
        let r = resp(
            403,
            Some("application/json"),
            r#"{"message": "Missing Permissions", "code": 50013}"#,
        );
        let e = HttpError::from_response(&r, &Data::from_response(&r));
        assert_eq!(
            e.to_string(),
            "403 Forbidden (error code: 50013): Missing Permissions"
        );
        // Non-JSON body; empty status text gives the canonical phrase.
        let r = resp(502, Some("text/html"), "<html>bad</html>");
        let e = HttpError::from_response(&r, &Data::from_response(&r));
        assert_eq!(
            e.to_string(),
            "502 Bad Gateway (error code: 0): <html>bad</html>"
        );
        // Nested errors keep their key order.
        let r = resp(
            400,
            Some("application/json"),
            r#"{"code": 50035, "errors": {"embeds": {"0": {"title": {"_errors": [{"code": "BASE_TYPE_MAX_LENGTH", "message": "Must be 256 or fewer in length."}]}, "description": {"_errors": [{"message": "a"}, {"message": "b"}]}}}, "content": "x"}, "message": "Invalid Form Body"}"#,
        );
        let e = HttpError::from_response(&r, &Data::from_response(&r));
        assert_eq!(
            e.to_string(),
            "400 Bad Request (error code: 50035): Invalid Form Body\nIn embeds.0.title: Must be 256 or fewer in length.\nIn embeds.0.description: a b\nIn content: x"
        );
        let mut r = resp(404, None, "");
        r.status_text = "Not Here".into();
        let e = HttpError::from_response(&r, &Data::from_response(&r));
        assert_eq!(e.to_string(), "404 Not Here (error code: 0)");
        assert!(DiscordError::Http(e).is_expired_token());
        let r = resp(
            401,
            Some("application/json"),
            r#"{"message": "Invalid Webhook Token", "code": 50027}"#,
        );
        let e = HttpError::from_response(&r, &Data::from_response(&r));
        assert!(DiscordError::Http(e).is_expired_token());
        // json_or_text: only an exact `application/json` is JSON.
        let r = resp(
            400,
            Some("application/json; charset=utf-8"),
            r#"{"message":"m","code":1}"#,
        );
        assert!(matches!(Data::from_response(&r), Data::Text(_)));
    }

    #[test]
    fn redaction_and_ids() {
        assert_eq!(
            redact_path("/webhooks/77/secret-token/messages/@original"),
            "/webhooks/77/[redacted]/messages/@original"
        );
        assert_eq!(redact_path("/channels/1/messages"), "/channels/1/messages");
        let list = |body: &str, json: bool| Success {
            status: 200,
            body: body.to_string(),
            json,
        };
        // Only `id` is read; every other field, nested or not, is skipped.
        let body = r#"[{"id":"1","name":"a","permission_overwrites":[{"id":"9","allow":"0"}]},{"id":"2"},{"x":1}]"#;
        assert_eq!(channel_ids(&list(body, true)), ["1", "2"]);
        // The same body with a non-exact content type is still read; a non-list gives nothing.
        assert_eq!(channel_ids(&list(body, false)), ["1", "2"]);
        assert!(channel_ids(&list(r#"{"message": "x"}"#, true)).is_empty());
        assert!(channel_ids(&list("", true)).is_empty());
        // `parse` reads JSON bodies only.
        let one = list(r#"{"id":"1","guild_id":"5"}"#, true);
        let value: serde_json::Value = one.parse().unwrap();
        assert_eq!(value["guild_id"], "5");
        let text = list(r#"{"id":"1"}"#, false);
        assert!(text.parse::<serde_json::Value>().is_none());
    }

    #[test]
    fn pacing_header() {
        let mut r = resp(200, None, "");
        r.ratelimit_reset_after = Some("1.5".into());
        assert_eq!(pacing_delay_ms(&r, 0), 1500);
        r.ratelimit_reset_after = Some("60".into());
        assert_eq!(pacing_delay_ms(&r, 0), MAX_SLEEP_MS);
        r.ratelimit_reset_after = None;
        r.ratelimit_reset = Some("12.25".into());
        assert_eq!(pacing_delay_ms(&r, 10_000), 2250);
    }
}
