//! CLI-04: the registered `/jobbot` command is guild-only and open to every member
//! (`scripts/commands.json`, design 9.2), and matches `core::discord::command_definition`.

use la_commu_core::discord::command_definition;
use serde_json::Value;

fn commands_json() -> Value {
    let path = format!("{}/../scripts/commands.json", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap()
}

#[test]
fn payload_is_guild_only_and_open() {
    let commands = commands_json();
    assert_eq!(commands, command_definition());
    let list = commands.as_array().unwrap();
    assert_eq!(list.len(), 1);
    let jobbot = &list[0];
    assert_eq!(jobbot["name"], "jobbot");
    assert_eq!(
        jobbot["description"],
        "Manage and debug la-commu-discord-bot"
    );
    assert_eq!(jobbot["contexts"], serde_json::json!([0]));
    assert_eq!(jobbot["integration_types"], serde_json::json!([0]));
    assert!(jobbot["default_member_permissions"].is_null());
    assert_eq!(jobbot["nsfw"], false);
    let subs: Vec<&str> = jobbot["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["name"].as_str().unwrap())
        .collect();
    assert_eq!(subs, ["status", "post", "preview"]);
    for sub in jobbot["options"].as_array().unwrap() {
        assert_eq!(sub["type"], 1);
        assert!(sub.get("default_member_permissions").is_none());
        assert!(sub.get("contexts").is_none());
        assert!(sub.get("dm_permission").is_none());
        for opt in sub
            .get("options")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            assert_eq!(opt["name"], "reference");
            assert_eq!(opt["type"], 3);
            assert_eq!(opt["required"], true);
            assert!(opt.get("max_length").is_none());
            assert_eq!(
                opt["description"],
                "Paste the job URL or text containing job links (use 'image: https://...' for posters)"
            );
        }
    }
}
