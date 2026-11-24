//! Discord interactions (spec §3, design F1): the typed payload, the invoking user, permissions,
//! the `/jobbot` subcommand, signature-header shape checks and the slash-command definition.

use serde::Deserialize;
use serde_json::Value;

/// `PING`.
pub const INTERACTION_PING: u8 = 1;
/// `APPLICATION_COMMAND`.
pub const INTERACTION_COMMAND: u8 = 2;

/// The user (`member.user` in guilds, `user` in DMs).
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct User {
    pub id: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub discriminator: Option<String>,
}

impl User {
    /// `str(discord.User)`: the username, or `name#discriminator` when the discriminator is not
    /// `"0"`.
    pub fn label(&self) -> String {
        match self.discriminator.as_deref() {
            None | Some("0") | Some("") => self.username.clone(),
            Some(d) => format!("{}#{}", self.username, d),
        }
    }
}

/// The guild member.
#[derive(Debug, Clone, Default, Deserialize, PartialEq, Eq)]
pub struct Member {
    #[serde(default)]
    pub user: Option<User>,
    /// Total permissions in the channel, including overwrites (a decimal string).
    #[serde(default)]
    pub permissions: Option<String>,
}

/// A command option (subcommands nest their options).
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct CommandOption {
    pub name: String,
    #[serde(rename = "type", default)]
    pub kind: u8,
    #[serde(default)]
    pub value: Option<Value>,
    #[serde(default)]
    pub options: Vec<CommandOption>,
}

/// The command data.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct CommandData {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub options: Vec<CommandOption>,
}

/// The interaction payload, with the fields the bot reads.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct Interaction {
    pub id: String,
    #[serde(default)]
    pub application_id: String,
    #[serde(rename = "type")]
    pub kind: u8,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub member: Option<Member>,
    #[serde(default)]
    pub user: Option<User>,
    #[serde(default)]
    pub data: Option<CommandData>,
}

/// The `/jobbot` subcommands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Status,
    Post { reference: String },
    Preview { reference: String },
    Unknown,
}

impl Command {
    /// `post` or `preview` (log and card wording).
    pub fn name(&self) -> &'static str {
        match self {
            Command::Status => "status",
            Command::Post { .. } => "post",
            Command::Preview { .. } => "preview",
            Command::Unknown => "unknown",
        }
    }
}

impl Interaction {
    /// Parses the raw body.
    pub fn parse(raw: &[u8]) -> Result<Interaction, String> {
        serde_json::from_slice(raw).map_err(|e| e.to_string())
    }

    /// The invoking user.
    pub fn invoker(&self) -> User {
        self.member
            .as_ref()
            .and_then(|m| m.user.clone())
            .or_else(|| self.user.clone())
            .unwrap_or_default()
    }

    /// `member.permissions` as a bit set (`None` when missing or not a number).
    pub fn permissions(&self) -> Option<u64> {
        self.member
            .as_ref()
            .and_then(|m| m.permissions.as_deref())
            .and_then(|p| p.parse::<u64>().ok())
    }

    /// The guild id, when the interaction comes from a guild (GUILD-1).
    pub fn guild(&self) -> Option<&str> {
        self.guild_id.as_deref().filter(|g| !g.is_empty())
    }

    /// The `/jobbot` subcommand (`data.options[0].name`), with its `reference` option.
    pub fn command(&self) -> Command {
        let Some(data) = self.data.as_ref().filter(|d| d.name == "jobbot") else {
            return Command::Unknown;
        };
        let Some(sub) = data.options.first() else {
            return Command::Unknown;
        };
        let reference = || {
            sub.options
                .iter()
                .find(|o| o.name == "reference")
                .and_then(|o| o.value.as_ref())
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        };
        match sub.name.as_str() {
            "status" => Command::Status,
            "post" => Command::Post {
                reference: reference(),
            },
            "preview" => Command::Preview {
                reference: reference(),
            },
            _ => Command::Unknown,
        }
    }
}

fn is_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// F1 step 2: both signature headers present and the signature 128 hex characters; otherwise
/// the reason to log (`🔐 Rejected interaction: {reason}`).
pub fn check_signature_headers(
    signature: Option<&str>,
    timestamp: Option<&str>,
) -> Result<[u8; 64], &'static str> {
    let Some(signature) = signature else {
        return Err("missing X-Signature-Ed25519");
    };
    if timestamp.is_none() {
        return Err("missing X-Signature-Timestamp");
    }
    if !is_hex(signature, 128) {
        return Err("malformed signature");
    }
    let mut out = [0u8; 64];
    for (slot, pair) in out.iter_mut().zip(signature.as_bytes().chunks_exact(2)) {
        let text = std::str::from_utf8(pair).map_err(|_| "malformed signature")?;
        *slot = u8::from_str_radix(text, 16).map_err(|_| "malformed signature")?;
    }
    Ok(out)
}

/// The bytes Discord signs: `timestamp ‖ raw body`.
pub fn signed_message(timestamp: &str, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(timestamp.len() + body.len());
    out.extend_from_slice(timestamp.as_bytes());
    out.extend_from_slice(body);
    out
}

/// The `/jobbot` command definition registered at cutover (`scripts/commands.json`, spec §3.1
/// with `contexts`/`integration_types` replacing `dm_permission`).
pub fn command_definition() -> Value {
    let reference = serde_json::json!({
        "type": 3, "name": "reference", "required": true,
        "description": "Paste the job URL or text containing job links (use 'image: https://...' for posters)"
    });
    serde_json::json!([{
        "name": "jobbot", "type": 1, "description": "Manage and debug la-commu-discord-bot",
        "contexts": [0], "integration_types": [0], "default_member_permissions": null, "nsfw": false,
        "options": [
            {"name": "status", "description": "Show bot configuration for this server", "type": 1},
            {"name": "post", "description": "Parse and distribute job offers", "type": 1, "options": [reference.clone()]},
            {"name": "preview", "description": "Preview channel routing for a job reference", "type": 1, "options": [reference]}
        ]
    }])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_command() {
        let raw = br#"{"id":"1011","application_id":"77","type":2,"token":"tok","guild_id":"123",
            "member":{"user":{"id":"42","username":"alice","discriminator":"0"},"permissions":"2048"},
            "data":{"name":"jobbot","options":[{"type":1,"name":"post","options":[{"name":"reference","type":3,"value":"https://a.com/x"}]}]}}"#;
        let i = Interaction::parse(raw).unwrap();
        assert_eq!(
            i.command(),
            Command::Post {
                reference: "https://a.com/x".into()
            }
        );
        assert_eq!(i.invoker().label(), "alice");
        assert_eq!(i.permissions(), Some(2048));
        assert_eq!(i.guild(), Some("123"));
        let legacy = User {
            id: "1".into(),
            username: "bob".into(),
            discriminator: Some("1234".into()),
        };
        assert_eq!(legacy.label(), "bob#1234");
    }

    #[test]
    fn signature_header_shapes() {
        assert!(check_signature_headers(None, Some("1")).is_err());
        assert!(check_signature_headers(Some(&"a".repeat(128)), None).is_err());
        assert!(check_signature_headers(Some("abc"), Some("1")).is_err());
        assert!(check_signature_headers(Some(&"g".repeat(128)), Some("1")).is_err());
        assert_eq!(
            check_signature_headers(Some(&"0f".repeat(64)), Some("1")),
            Ok([15u8; 64])
        );
        assert_eq!(signed_message("12", b"{}"), b"12{}");
    }
}
