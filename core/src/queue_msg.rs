//! Queue message bodies (design 1.7): JSON tagged by `t`, with `v: 1`. Later versions add fields
//! with `#[serde(default)]`, so a consumer and a producer can differ by one release.

use serde::{Deserialize, Serialize};

use crate::io::{OutgoingMessage, QueueName};

/// The only message version.
pub const VERSION: u8 = 1;

/// A source kind on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    Page,
    Image,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Page => "page",
            SourceKind::Image => "image",
        }
    }

    pub fn parse(s: &str) -> Option<SourceKind> {
        match s {
            "page" => Some(SourceKind::Page),
            "image" => Some(SourceKind::Image),
            _ => None,
        }
    }
}

impl From<crate::reference::SourceKind> for SourceKind {
    fn from(k: crate::reference::SourceKind) -> Self {
        match k {
            crate::reference::SourceKind::Page => SourceKind::Page,
            crate::reference::SourceKind::Image => SourceKind::Image,
        }
    }
}

/// The timer stages (design 2.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimerStage {
    /// T0 + 13 min.
    Summary,
    /// T0 + 120 min.
    Hard,
}

impl TimerStage {
    pub fn as_str(self) -> &'static str {
        match self {
            TimerStage::Summary => "summary",
            TimerStage::Hard => "hard",
        }
    }
}

/// Probe options carried by the `fetch` and `parse` messages of a `probe` request (F12).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeOptions {
    /// `canned` replaces the OpenAI call with an embedded 3-job answer.
    #[serde(default)]
    pub canned_openai: bool,
    /// `Some("identity")` or `Some("default")` overrides `FETCH_ACCEPT_ENCODING`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_encoding: Option<String>,
}

/// Every message body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Message {
    /// Source phase 1 (F4).
    Fetch {
        v: u8,
        rid: String,
        idx: u32,
        url: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        probe: Option<ProbeOptions>,
    },
    /// Source phase 2 (F5).
    Parse {
        v: u8,
        rid: String,
        idx: u32,
        url: String,
        kind: SourceKind,
        #[serde(rename = "try")]
        attempt: u8,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        probe: Option<ProbeOptions>,
    },
    /// A CPU probe (design 5.7.4a).
    CpuProbe { v: u8, iterations: u64 },
    /// Finalize a request (F6, F7). A `cursor_at_send` field from an older sender is ignored.
    /// `stalls` is the stall count a continuation carries when the Store does not count the
    /// stalls (an older Store, or a continuation sent by an older version); this version's
    /// continuations carry 0 when the Store counts them.
    Finalize {
        v: u8,
        rid: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lease: Option<String>,
        #[serde(default)]
        stalls: u8,
    },
    /// A deadline (F9).
    Timer {
        v: u8,
        rid: String,
        stage: TimerStage,
    },
}

impl Message {
    pub fn fetch(rid: &str, idx: u32, url: &str, probe: Option<ProbeOptions>) -> Message {
        Message::Fetch {
            v: VERSION,
            rid: rid.to_string(),
            idx,
            url: url.to_string(),
            probe,
        }
    }

    pub fn parse(
        rid: &str,
        idx: u32,
        url: &str,
        kind: SourceKind,
        attempt: u8,
        probe: Option<ProbeOptions>,
    ) -> Message {
        Message::Parse {
            v: VERSION,
            rid: rid.to_string(),
            idx,
            url: url.to_string(),
            kind,
            attempt,
            probe,
        }
    }

    pub fn finalize(rid: &str) -> Message {
        Message::Finalize {
            v: VERSION,
            rid: rid.to_string(),
            lease: None,
            stalls: 0,
        }
    }

    pub fn timer(rid: &str, stage: TimerStage) -> Message {
        Message::Timer {
            v: VERSION,
            rid: rid.to_string(),
            stage,
        }
    }

    /// The `t` tag.
    pub fn kind(&self) -> &'static str {
        match self {
            Message::Fetch { .. } => "fetch",
            Message::Parse { .. } => "parse",
            Message::CpuProbe { .. } => "cpu_probe",
            Message::Finalize { .. } => "finalize",
            Message::Timer { .. } => "timer",
        }
    }

    /// The request id, when the message has one.
    pub fn rid(&self) -> Option<&str> {
        match self {
            Message::Fetch { rid, .. }
            | Message::Parse { rid, .. }
            | Message::Finalize { rid, .. }
            | Message::Timer { rid, .. } => Some(rid),
            Message::CpuProbe { .. } => None,
        }
    }

    fn version(&self) -> u8 {
        match self {
            Message::Fetch { v, .. }
            | Message::Parse { v, .. }
            | Message::CpuProbe { v, .. }
            | Message::Finalize { v, .. }
            | Message::Timer { v, .. } => *v,
        }
    }

    /// The queue this message belongs to.
    pub fn queue(&self) -> QueueName {
        match self {
            Message::Fetch { .. } | Message::Parse { .. } | Message::CpuProbe { .. } => {
                QueueName::Sources
            }
            Message::Finalize { .. } => QueueName::Dispatch,
            Message::Timer { .. } => QueueName::Timers,
        }
    }

    /// Serializes for sending with a delay.
    pub fn outgoing(&self, delay_s: u32) -> OutgoingMessage {
        OutgoingMessage {
            body: serde_json::to_string(self).unwrap_or_default(),
            delay_s,
        }
    }

    /// Parses a body; an unknown `v` is an error too.
    pub fn decode(body: &str) -> Result<Message, String> {
        let message: Message = serde_json::from_str(body).map_err(|e| e.to_string())?;
        if message.version() != VERSION {
            return Err(format!("unknown message version {}", message.version()));
        }
        Ok(message)
    }
}

/// The longest delay Queues accepts (24 h).
pub const MAX_DELAY_S: u32 = 86_400;

/// A delay in seconds from a millisecond duration, rounded up and capped at 24 h.
pub fn delay_from_ms(ms: u64) -> u32 {
    let s = ms.div_ceil(1000);
    u32::try_from(s).unwrap_or(MAX_DELAY_S).min(MAX_DELAY_S)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format() {
        let m = Message::parse("1011", 2, "https://c/p.png", SourceKind::Image, 1, None);
        let json = serde_json::to_string(&m).unwrap();
        assert_eq!(
            json,
            r#"{"t":"parse","v":1,"rid":"1011","idx":2,"url":"https://c/p.png","kind":"image","try":1}"#
        );
        assert_eq!(Message::decode(&json).unwrap(), m);
        assert_eq!(
            serde_json::to_string(&Message::finalize("9")).unwrap(),
            r#"{"t":"finalize","v":1,"rid":"9","stalls":0}"#
        );
        let f = Message::decode(r#"{"t":"finalize","v":1,"rid":"9","extra":true}"#).unwrap();
        assert_eq!(f, Message::finalize("9"));
        // A continuation from an older sender (with `cursor_at_send`) still decodes.
        let old = r#"{"t":"finalize","v":1,"rid":"9","lease":"L","stalls":2,"cursor_at_send":28}"#;
        assert_eq!(
            Message::decode(old).unwrap(),
            Message::Finalize {
                v: 1,
                rid: "9".into(),
                lease: Some("L".into()),
                stalls: 2
            }
        );
        assert!(Message::decode(r#"{"t":"finalize","v":2,"rid":"9"}"#).is_err());
        assert!(Message::decode(r#"{"t":"nope","v":1}"#).is_err());
        assert!(Message::decode("not json").is_err());
        assert_eq!(
            serde_json::to_string(&Message::timer("9", TimerStage::Hard)).unwrap(),
            r#"{"t":"timer","v":1,"rid":"9","stage":"hard"}"#
        );
        assert_eq!(delay_from_ms(1), 1);
        assert_eq!(delay_from_ms(780_000), 780);
        assert_eq!(delay_from_ms(u64::MAX), MAX_DELAY_S);
    }
}
