//! Ports (design 7.3): the traits that `src/glue` implements with `worker` types and that the
//! tests implement with fakes. All behaviour lives in `core::flow` and `core::store`, generic over
//! these traits (static dispatch, no `Send` bounds: the Worker is single-threaded).
//!
//! The async traits use `async fn` in traits on purpose: the futures are never sent across
//! threads, so the auto-trait bounds the `async_fn_in_trait` lint asks about are not wanted.
#![allow(async_fn_in_trait)]

use std::fmt;

/// Log levels (`LOG_LEVEL`: `DEBUG`, `INFO`, `WARNING`, `ERROR`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    Debug,
    Info,
    Warning,
    Error,
}

impl Level {
    /// The Python level name.
    pub fn as_str(self) -> &'static str {
        match self {
            Level::Debug => "DEBUG",
            Level::Info => "INFO",
            Level::Warning => "WARNING",
            Level::Error => "ERROR",
        }
    }
}

/// Where log lines go (`console.log/warn/error/debug` in the Worker, a recorder in tests).
pub trait Logger {
    /// Whether a line at `level` would be written (lets callers skip formatting DEBUG lines).
    fn enabled(&self, level: Level) -> bool {
        let _ = level;
        true
    }

    /// Writes one line.
    fn log(&self, level: Level, message: &str);

    fn debug(&self, message: &str) {
        if self.enabled(Level::Debug) {
            self.log(Level::Debug, message);
        }
    }

    fn info(&self, message: &str) {
        if self.enabled(Level::Info) {
            self.log(Level::Info, message);
        }
    }

    fn warn(&self, message: &str) {
        if self.enabled(Level::Warning) {
            self.log(Level::Warning, message);
        }
    }

    fn error(&self, message: &str) {
        if self.enabled(Level::Error) {
            self.log(Level::Error, message);
        }
    }
}

/// Wall clock and sleeping (`Date::now` and `Delay` in the Worker; virtual time in tests).
pub trait Timer {
    /// Milliseconds since the Unix epoch.
    fn now_ms(&self) -> u64;

    /// Waits `ms` milliseconds (costs no CPU in the Worker).
    async fn sleep(&self, ms: u64);
}

/// Why an outbound HTTP call failed before a response was available.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportErrorKind {
    /// The per-attempt timeout fired (the glue aborted the request).
    Timeout,
    /// `fetch` threw: DNS, TLS, connection reset, refused.
    Connection,
    /// The request was aborted by the caller (the total fetch deadline).
    Aborted,
}

/// An outbound HTTP call that produced no response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransportError {
    pub kind: TransportErrorKind,
    pub message: String,
}

impl TransportError {
    pub fn timeout(message: impl Into<String>) -> Self {
        TransportError {
            kind: TransportErrorKind::Timeout,
            message: message.into(),
        }
    }

    pub fn connection(message: impl Into<String>) -> Self {
        TransportError {
            kind: TransportErrorKind::Connection,
            message: message.into(),
        }
    }

    pub fn aborted(message: impl Into<String>) -> Self {
        TransportError {
            kind: TransportErrorKind::Aborted,
            message: message.into(),
        }
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

// ---------------------------------------------------------------------------------------------
// Page fetching (design 5.1)
// ---------------------------------------------------------------------------------------------

/// One hop of a page fetch: `GET` with `redirect: manual`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageRequest {
    /// The hop URL (WHATWG serialization).
    pub url: String,
    /// The `User-Agent` header (`la-commu-discord-bot/1.0 (+https://github.com/la-commu)`).
    pub user_agent: &'static str,
    /// The `Cookie` header replayed from earlier hops of this fetch.
    pub cookie: Option<String>,
    /// `Accept-Encoding: identity` (`FETCH_ACCEPT_ENCODING=identity`); otherwise the runtime
    /// chooses and decompresses.
    pub identity_encoding: bool,
}

/// The status line and the headers the fetch algorithm reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PageHead {
    pub status: u16,
    /// The status text (may be empty on Workers).
    pub status_text: String,
    pub content_type: Option<String>,
    pub content_length: Option<String>,
    pub location: Option<String>,
    /// Every `Set-Cookie` header (`Headers::get_all("set-cookie")`).
    pub set_cookie: Vec<String>,
}

/// A response body read in one piece by [`PageBody::read`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BodyBytes {
    /// The whole body, or its first `limit` bytes when it is at least that long.
    pub bytes: Vec<u8>,
    /// Reads made on the response stream to collect the bytes. In the Worker these are the reads
    /// of the reader on the runtime's side, after which the bytes cross into wasm in one copy,
    /// whatever this count (design 5.1, M1); in the tests, the fake chunks consumed.
    pub reads: usize,
}

/// A response body.
pub trait PageBody {
    /// Reads the body to its end or to `limit` bytes, whichever comes first, and returns it in
    /// one piece. At `limit` bytes the rest of the stream is cancelled: nothing past `limit` is
    /// read or kept. `size_hint` (the declared length, or a default) only sizes the first buffer.
    /// An error mid-body is an error, and so is a body that ends before `limit` once
    /// [`PageClient::abort`] has fired: a short body is trusted only when it was not aborted.
    async fn read(self, limit: usize, size_hint: usize) -> Result<BodyBytes, TransportError>;

    /// Drops the body unread (redirects, refused responses): cancels the underlying stream.
    fn cancel(self);
}

/// Sends page requests (`worker::Fetch` with an `AbortController` in the Worker).
pub trait PageClient {
    type Body: PageBody;

    /// Sends one hop and returns its head and body.
    async fn get(&self, request: &PageRequest) -> Result<(PageHead, Self::Body), TransportError>;

    /// Aborts every request in flight (the total deadline of the fetch fired).
    fn abort(&self);
}

// ---------------------------------------------------------------------------------------------
// OpenAI (design 6.2)
// ---------------------------------------------------------------------------------------------

/// One OpenAI attempt: `POST {url}` with the JSON body; the transport adds `Authorization`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiHttpRequest {
    pub url: String,
    pub body: String,
    /// The per-attempt timeout; the transport aborts the request when it fires.
    pub timeout_ms: u64,
}

/// An OpenAI HTTP response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpenAiHttpResponse {
    pub status: u16,
    pub content_type: Option<String>,
    pub x_should_retry: Option<String>,
    pub retry_after: Option<String>,
    pub retry_after_ms: Option<String>,
    /// The body, read up to [`crate::openai::MAX_RESPONSE_BYTES`] bytes.
    pub body: Vec<u8>,
    /// The body was longer than the size guard and was not read to the end.
    pub body_too_large: bool,
}

/// Sends OpenAI requests.
pub trait OpenAiTransport {
    async fn send(&self, request: &OpenAiHttpRequest)
        -> Result<OpenAiHttpResponse, TransportError>;
}

// ---------------------------------------------------------------------------------------------
// Discord REST (design 4)
// ---------------------------------------------------------------------------------------------

/// HTTP methods used toward Discord and the Store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpMethod {
    Get,
    Head,
    Post,
    Put,
    Patch,
    Delete,
}

impl HttpMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            HttpMethod::Get => "GET",
            HttpMethod::Head => "HEAD",
            HttpMethod::Post => "POST",
            HttpMethod::Put => "PUT",
            HttpMethod::Patch => "PATCH",
            HttpMethod::Delete => "DELETE",
        }
    }

    /// Parses an HTTP method name (upper case, as the runtime gives it).
    pub fn parse(name: &str) -> Option<HttpMethod> {
        match name {
            "GET" => Some(HttpMethod::Get),
            "HEAD" => Some(HttpMethod::Head),
            "POST" => Some(HttpMethod::Post),
            "PUT" => Some(HttpMethod::Put),
            "PATCH" => Some(HttpMethod::Patch),
            "DELETE" => Some(HttpMethod::Delete),
            _ => None,
        }
    }
}

/// One Discord attempt against `https://discord.com/api/v10{path}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordHttpRequest {
    pub method: HttpMethod,
    /// The path after `/api/v10`, starting with `/`.
    pub path: String,
    /// The JSON body (`Content-Type: application/json` is added when set).
    pub body: Option<String>,
    /// `Authorization: Bot {token}` (bot routes); webhook routes send none.
    pub bot_auth: bool,
    /// The per-attempt timeout.
    pub timeout_ms: u64,
}

/// A Discord response: the status, the headers the client reads, and the body text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscordHttpResponse {
    pub status: u16,
    pub status_text: String,
    pub content_type: Option<String>,
    pub via: Option<String>,
    pub ratelimit_remaining: Option<String>,
    pub ratelimit_reset_after: Option<String>,
    pub ratelimit_reset: Option<String>,
    pub body: String,
}

/// Sends Discord requests (the glue adds the base URL, `User-Agent` and the bot token).
pub trait DiscordTransport {
    async fn send(
        &self,
        request: &DiscordHttpRequest,
    ) -> Result<DiscordHttpResponse, TransportError>;
}

// ---------------------------------------------------------------------------------------------
// Store Durable Object (design 2.3)
// ---------------------------------------------------------------------------------------------

/// A call to the Store DO: `{method} https://store/v1/{route}?{query}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreHttpRequest {
    pub method: HttpMethod,
    /// The route after `/v1/` (`admit`, `source_start`, `page`, ...).
    pub route: String,
    pub query: Vec<(String, String)>,
    pub body: Vec<u8>,
}

/// The Store's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreHttpResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// The Store could not be reached, or answered something unexpected (a transient error: the
/// caller retries the queue message).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreError(pub String);

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The stub of the Store DO (`get_by_name("main")`).
pub trait StoreApi {
    async fn call(&self, request: StoreHttpRequest) -> Result<StoreHttpResponse, StoreError>;
}

// ---------------------------------------------------------------------------------------------
// Queues (design 1.7)
// ---------------------------------------------------------------------------------------------

/// The producer bindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QueueName {
    /// `lacommu-sources` (`SOURCES`).
    Sources,
    /// `lacommu-dispatch` (`DISPATCH`).
    Dispatch,
    /// `lacommu-timers` (`TIMERS`).
    Timers,
}

impl QueueName {
    pub fn as_str(self) -> &'static str {
        match self {
            QueueName::Sources => "lacommu-sources",
            QueueName::Dispatch => "lacommu-dispatch",
            QueueName::Timers => "lacommu-timers",
        }
    }
}

/// One message to send: its JSON body and its delivery delay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutgoingMessage {
    pub body: String,
    pub delay_s: u32,
}

/// A queue send failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueueError(pub String);

impl fmt::Display for QueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Queue producers (`send` for one message, `send_batch` for several).
pub trait QueueApi {
    async fn send(
        &self,
        queue: QueueName,
        messages: Vec<OutgoingMessage>,
    ) -> Result<(), QueueError>;
}

// ---------------------------------------------------------------------------------------------
// SQL (the DO's `state.storage().sql()`, or rusqlite in tests)
// ---------------------------------------------------------------------------------------------

/// A bound parameter or a column value.
#[derive(Debug, Clone, PartialEq)]
pub enum SqlValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl SqlValue {
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            SqlValue::Integer(v) => Some(*v),
            SqlValue::Real(v) if v.fract() == 0.0 => Some(*v as i64),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            SqlValue::Text(s) => Some(s),
            _ => None,
        }
    }

    pub fn into_string(self) -> Option<String> {
        match self {
            SqlValue::Text(s) => Some(s),
            SqlValue::Blob(b) => String::from_utf8(b).ok(),
            _ => None,
        }
    }

    pub fn into_bytes(self) -> Option<Vec<u8>> {
        match self {
            SqlValue::Blob(b) => Some(b),
            SqlValue::Text(s) => Some(s.into_bytes()),
            _ => None,
        }
    }
}

impl From<i64> for SqlValue {
    fn from(v: i64) -> Self {
        SqlValue::Integer(v)
    }
}

impl From<&str> for SqlValue {
    fn from(v: &str) -> Self {
        SqlValue::Text(v.to_string())
    }
}

impl From<String> for SqlValue {
    fn from(v: String) -> Self {
        SqlValue::Text(v)
    }
}

impl From<Option<String>> for SqlValue {
    fn from(v: Option<String>) -> Self {
        v.map_or(SqlValue::Null, SqlValue::Text)
    }
}

impl From<Option<i64>> for SqlValue {
    fn from(v: Option<i64>) -> Self {
        v.map_or(SqlValue::Null, SqlValue::Integer)
    }
}

impl From<Vec<u8>> for SqlValue {
    fn from(v: Vec<u8>) -> Self {
        SqlValue::Blob(v)
    }
}

/// The rows of one statement and the rows it wrote.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SqlOutput {
    pub rows: Vec<Vec<SqlValue>>,
    pub rows_written: u64,
}

/// A failed statement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlError(pub String);

impl fmt::Display for SqlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Synchronous SQL with `?` placeholders (one statement per call).
pub trait Sql {
    fn exec(&self, sql: &str, params: &[SqlValue]) -> Result<SqlOutput, SqlError>;
}
