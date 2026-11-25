//! The code deployed before this version (b85eb3d, schema v2) leaves data behind: its Store
//! database (the imported history, requests in every state, stall counts kept at the cursor,
//! busy copies in flight, a dead-letter record of counted answers) and queue messages in flight
//! during a redeploy. `fixtures/store-b85eb3d.sql` and `fixtures/wire-b85eb3d.json` were
//! written by that code itself; this code must upgrade the database in place (additive,
//! idempotent, no row rewritten) and carry every request and message on to its normal end.

mod common;

use common::world::*;
use la_commu_core::io::{HttpMethod, QueueName, Sql, SqlValue};
use la_commu_core::queue_msg::Message;
use la_commu_core::store::{Store, ADDED_REQUEST_COLUMNS, SCHEMA_VERSION};
use serde_json::{json, Value};

const DUMP: &str = include_str!("fixtures/store-b85eb3d.sql");
const WIRE: &str = include_str!("fixtures/wire-b85eb3d.json");

/// The `requests` columns of schema v2, as b85eb3d wrote them.
const V2_REQUEST_COLUMNS: &str = "id, kind, guild_id, user_id, app_id, token, created_ms, stamp_id, pre_issues, sources_total, sources_ended, state, jobs_found, jobs_total, cursor, outcomes, lease_id, lease_until, plan_open, plan_cursor, cursor_crashes, interim_sent, dlq_finalizes, closed_ms, lease_prev, dlq_last, died_cursor, stalls, stall_cursor, admitted_ms";

fn wire() -> Value {
    serde_json::from_str(WIRE).unwrap()
}

fn named(key: &str) -> Value {
    wire()["named"][key].clone()
}

fn rows(sql: &Sqlite, query: &str) -> Vec<String> {
    let mut out: Vec<String> = sql
        .exec(query, &[])
        .unwrap()
        .rows
        .iter()
        .map(|r| format!("{r:?}"))
        .collect();
    out.sort();
    out
}

/// Every row b85eb3d wrote, through the columns it knew.
fn v2_snapshot(sql: &Sqlite) -> Vec<Vec<String>> {
    vec![
        rows(sql, "SELECT * FROM history"),
        rows(sql, "SELECT * FROM rate_stamps"),
        rows(sql, &format!("SELECT {V2_REQUEST_COLUMNS} FROM requests")),
        rows(sql, "SELECT * FROM sources"),
        rows(sql, "SELECT * FROM pages"),
        rows(sql, "SELECT * FROM channels"),
        rows(sql, "SELECT * FROM budget"),
        rows(sql, "SELECT * FROM meta WHERE k != 'schema_version'"),
    ]
}

fn column_names(sql: &Sqlite) -> Vec<String> {
    sql.exec("PRAGMA table_info(requests)", &[])
        .unwrap()
        .rows
        .iter()
        .map(|r| r[1].as_str().unwrap().to_string())
        .collect()
}

fn version(sql: &Sqlite) -> SqlValue {
    sql.exec("SELECT v FROM meta WHERE k = 'schema_version'", &[])
        .unwrap()
        .rows[0][0]
        .clone()
}

/// A world over the upgraded b85eb3d database, its clock where the recording stopped.
fn world() -> World {
    let (store, warnings) = Store::open(sqlite_from_dump(DUMP)).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    World::with_store(
        test_config(&[("MAX_JOBS_PER_SOURCE", "80")]),
        store,
        dump_now_ms(DUMP),
    )
}

/// Queues a recorded message (`{id, body}`), due now.
fn enqueue(w: &World, message: &Value) {
    w.queues.pending.borrow_mut().push_back(Queued {
        queue: QueueName::Dispatch,
        body: message["body"].as_str().unwrap().to_string(),
        due_ms: w.clock.now(),
        id: message["id"].as_str().unwrap().to_string(),
        attempts: 0,
        dlq: false,
    });
}

/// The summary PATCHes sent with the token of `rid`.
fn summaries(w: &World, rid: &str) -> Vec<Value> {
    w.discord
        .requests
        .borrow()
        .iter()
        .filter(|r| r.method == HttpMethod::Patch && r.path.contains(&format!("/tok-{rid}/")))
        .map(|r| serde_json::from_str(r.body.as_deref().unwrap()).unwrap())
        .collect()
}

#[test]
fn a_database_written_by_b85eb3d_is_upgraded_in_place() {
    // Design 2.1: the schema only grows. The upgrade adds the version-3 columns with their
    // defaults and the version, and leaves every row b85eb3d wrote as it was (the imported
    // history above all). The database is a file here, so that the object can be started
    // again over it.
    let path = std::env::temp_dir().join(format!("lacommu-compat-v2-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(DUMP)
        .unwrap();
    let open = || Sqlite::new(rusqlite::Connection::open(&path).unwrap());
    let raw = open();
    let before = v2_snapshot(&raw);
    let columns_before = column_names(&raw);
    assert_eq!(columns_before.len(), 30);
    assert_eq!(version(&raw), SqlValue::Text("2".into()));
    assert!(before[0].len() > 30, "the history fixture is loaded");
    let (store, warnings) = Store::open(raw).unwrap();
    assert!(warnings.is_empty());
    let sql = store.sql();
    assert_eq!(v2_snapshot(sql), before);
    let mut expected = columns_before.clone();
    expected.extend(
        ADDED_REQUEST_COLUMNS
            .iter()
            .map(|(name, _)| name.to_string())
            .filter(|name| !columns_before.contains(name)),
    );
    assert_eq!(column_names(sql), expected);
    assert_eq!(expected.len(), 36);
    assert_eq!(version(sql), SqlValue::Text(SCHEMA_VERSION.to_string()));
    // The rows read the defaults.
    assert_eq!(
        rows(
            sql,
            "SELECT COUNT(*) FROM requests WHERE req_stalls = 0 AND stall_posts = -1 AND stall_until = 0 AND copy_lease IS NULL AND copy_prev IS NULL AND copy_due = 0"
        ),
        rows(sql, "SELECT COUNT(*) FROM requests")
    );
    drop(store);
    // The next start of the object finds everything in place: nothing is added twice.
    let (reopened, warnings) = Store::open(open()).unwrap();
    assert!(warnings.is_empty());
    assert_eq!(column_names(reopened.sql()), expected);
    assert_eq!(v2_snapshot(reopened.sql()), before);
    drop(reopened);
    let _ = std::fs::remove_file(&path);
    // A half-done upgrade (one column added, the version not yet bumped) is completed.
    let partial = sqlite_from_dump(DUMP);
    partial
        .exec(
            "ALTER TABLE requests ADD COLUMN req_stalls INTEGER NOT NULL DEFAULT 0",
            &[],
        )
        .unwrap();
    let (store, _) = Store::open(partial).unwrap();
    assert_eq!(column_names(store.sql()), expected);
    assert_eq!(
        version(store.sql()),
        SqlValue::Text(SCHEMA_VERSION.to_string())
    );
}

#[test]
fn requests_left_by_b85eb3d_run_to_their_end() {
    let w = world();
    // ba was handed over to cont-1 by b85eb3d. Its sender, delivered again, takes the lease
    // back (b85eb3d recorded it as the previous holder) and finishes the 40 jobs; the
    // continuation then finds the request closed.
    let ba = named("ba").as_str().unwrap().to_string();
    enqueue(&w, &named("ba_sender"));
    enqueue(&w, &named("ba_continuation"));
    w.drain();
    assert_eq!(w.state(&ba), "closed");
    assert_eq!(w.discord.patches().len(), 1);
    let summary = w.last_patch().unwrap();
    assert_eq!(summary["embeds"][0]["fields"][0]["value"], "40");
    // bs stalled three times at its first job, counted by b85eb3d at the cursor: this code
    // goes on from that count (the larger of its own and version 2's), so two more 429s end it.
    let bs = named("bs").as_str().unwrap().to_string();
    w.discord.script(
        HttpMethod::Post,
        "/channels/1/messages",
        (0..2)
            .map(|_| {
                discord_json(
                    429,
                    json!({"message": "You are being rate limited.", "retry_after": 30.0, "global": false}),
                )
            })
            .collect(),
    );
    enqueue(&w, &named("bs_continuation"));
    w.drain();
    assert_eq!(w.state(&bs), "closed");
    assert_eq!(w.discord.patches().len(), 2);
    let notes = w.last_patch().unwrap()["embeds"][0]["fields"].to_string();
    assert!(
        notes.contains("Discord kept rate-limiting the bot; 2 job(s) were not posted."),
        "{notes}"
    );
    assert!(w.logs.contains(&format!(
        "⏳ Request {bs} waits 30s for Discord's rate limit (4/5)"
    )));
    // bc: b85eb3d's three busy copies. Its holder's lease expired meanwhile: the first copy
    // takes over and posts both jobs; the others find the request closed.
    let bc = named("bc").as_str().unwrap().to_string();
    for copy in named("bc_copies").as_array().unwrap() {
        enqueue(&w, copy);
    }
    // bd: the latest retry of a dispatch whose finalizes died after each job, then br's
    // finalize: both run to their summary.
    let bd = named("bd").as_str().unwrap().to_string();
    enqueue(&w, &named("bd_retry"));
    let br = named("br").as_str().unwrap().to_string();
    enqueue(&w, &named("br_finalize"));
    w.drain();
    for (rid, posted) in [(&bc, "2"), (&bd, "12"), (&br, "1")] {
        assert_eq!(w.state(rid), "closed", "{rid}");
        let summary = summaries(&w, rid);
        assert_eq!(summary.len(), 1, "{rid}");
        assert_eq!(
            summary[0]["embeds"][0]["fields"][0]["value"], posted,
            "{rid}"
        );
    }
    // Each job went out once (bs's two rate-limited attempts at its first job share a nonce).
    let nonces: Vec<String> = w
        .discord
        .all_posts()
        .iter()
        .filter_map(|p| p["nonce"].as_str().map(str::to_string))
        .collect();
    let mut unique = nonces.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(nonces.len(), unique.len() + 1);
    assert!(!w.logs.contains("🛑"));
}

#[test]
fn queue_messages_of_b85eb3d_decode_to_the_same_bodies() {
    let named = wire()["named"].clone();
    let mut bodies = Vec::new();
    for (_, value) in named.as_object().unwrap() {
        match value {
            Value::Object(m) if m.contains_key("body") => bodies.push(value["body"].clone()),
            Value::Array(list) => bodies.extend(list.iter().map(|m| m["body"].clone())),
            _ => {}
        }
    }
    assert!(bodies.len() >= 8);
    for body in bodies {
        let body = body.as_str().unwrap();
        let message = Message::decode(body).unwrap();
        assert_eq!(message.outgoing(0).body, body);
    }
}
