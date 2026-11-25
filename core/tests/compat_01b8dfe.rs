//! The deployed code (01b8dfe) left data behind: its Store database (schema v1, the imported
//! history, requests in every state, rate stamps, leases) and queue messages in flight during a
//! redeploy. `fixtures/store-01b8dfe.sql`, `fixtures/store-01b8dfe-died.sql` and
//! `fixtures/wire-01b8dfe.json` were written by that code itself; this code must upgrade the
//! database in place (additive, idempotent, no row rewritten) and carry every request and
//! message on to its normal end.

mod common;

use std::collections::BTreeSet;

use common::world::*;
use la_commu_core::flow::Disposition;
use la_commu_core::io::{QueueName, Sql, SqlValue};
use la_commu_core::queue_msg::{Message, TimerStage};
use la_commu_core::store::{Store, ADDED_REQUEST_COLUMNS, SCHEMA_VERSION};
use la_commu_core::store_api::*;
use serde_json::{json, Value};

const DUMP: &str = include_str!("fixtures/store-01b8dfe.sql");
const DIED: &str = include_str!("fixtures/store-01b8dfe-died.sql");
const WIRE: &str = include_str!("fixtures/wire-01b8dfe.json");

/// The `requests` columns of schema v1, as 01b8dfe wrote them.
const V1_REQUEST_COLUMNS: &str = "id, kind, guild_id, user_id, app_id, token, created_ms, stamp_id, pre_issues, sources_total, sources_ended, state, jobs_found, jobs_total, cursor, outcomes, lease_id, lease_until, plan_open, plan_cursor, cursor_crashes, interim_sent, dlq_finalizes, closed_ms";

fn wire() -> Value {
    serde_json::from_str(WIRE).unwrap()
}

fn named(key: &str) -> String {
    wire()["named"][key].as_str().unwrap().to_string()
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

/// Every row 01b8dfe wrote, through the columns it knew.
fn v1_snapshot(sql: &Sqlite) -> Vec<Vec<String>> {
    vec![
        rows(sql, "SELECT * FROM history"),
        rows(sql, "SELECT * FROM rate_stamps"),
        rows(sql, &format!("SELECT {V1_REQUEST_COLUMNS} FROM requests")),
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

/// A world over the upgraded 01b8dfe database, its clock where the recording stopped.
fn world() -> World {
    let (store, warnings) = Store::open(sqlite_from_dump(DUMP)).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    World::with_store(
        test_config(&[("MAX_JOBS_PER_SOURCE", "80")]),
        store,
        dump_now_ms(DUMP),
    )
}

/// Queues a recorded body under its recorded message id, due now.
fn enqueue(w: &World, queue: QueueName, id: &str, body: &str) {
    w.queues.pending.borrow_mut().push_back(Queued {
        queue,
        body: body.to_string(),
        due_ms: w.clock.now(),
        id: id.to_string(),
        attempts: 0,
        dlq: false,
    });
}

fn state(w: &World, rid: &str) -> String {
    w.state(rid)
}

fn nonces_of(w: &World, rid: &str) -> Vec<String> {
    let prefix = la_commu_core::snowflake::nonce(rid, 0);
    let prefix = prefix.split('-').next().unwrap().to_string();
    w.discord
        .all_posts()
        .iter()
        .filter_map(|p| p["nonce"].as_str().map(str::to_string))
        .filter(|n| n.starts_with(&format!("{prefix}-")))
        .collect()
}

#[test]
fn a_database_written_by_01b8dfe_is_upgraded_in_place() {
    // Design 2.1: the schema only grows. The upgrade adds the new columns with their defaults
    // and the version, and leaves every row 01b8dfe wrote as it was: the imported history above
    // all. The database is a file here, so that the object can be started again over it.
    let path = std::env::temp_dir().join(format!("lacommu-compat-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(DUMP)
        .unwrap();
    let open = || Sqlite::new(rusqlite::Connection::open(&path).unwrap());
    let raw = open();
    let before = v1_snapshot(&raw);
    let columns_before = column_names(&raw);
    assert_eq!(columns_before.len(), 24);
    assert!(before[0].len() > 30, "the history fixture is loaded");
    let (store, warnings) = Store::open(raw).unwrap();
    assert!(warnings.is_empty());
    let sql = store.sql();
    assert_eq!(v1_snapshot(sql), before);
    let mut expected = columns_before.clone();
    expected.extend(
        ADDED_REQUEST_COLUMNS
            .iter()
            .map(|(name, _)| name.to_string()),
    );
    assert_eq!(column_names(sql), expected);
    let version = |sql: &Sqlite| {
        sql.exec("SELECT v FROM meta WHERE k = 'schema_version'", &[])
            .unwrap()
            .rows[0][0]
            .clone()
    };
    assert_eq!(version(sql), SqlValue::Text(SCHEMA_VERSION.to_string()));
    // The old rows read the defaults.
    assert_eq!(
        rows(
            sql,
            "SELECT COUNT(*) FROM requests WHERE lease_prev IS NULL AND dlq_last IS NULL AND died_cursor = -1 AND stalls = 0 AND stall_cursor = -1 AND admitted_ms IS NULL AND req_stalls = 0 AND stall_posts = -1"
        ),
        rows(sql, "SELECT COUNT(*) FROM requests")
    );
    drop(store);
    // The next start of the object finds everything in place: nothing is added twice.
    let (reopened, warnings) = Store::open(open()).unwrap();
    assert!(warnings.is_empty());
    assert_eq!(column_names(reopened.sql()), expected);
    assert_eq!(v1_snapshot(reopened.sql()), before);
    drop(reopened);
    let _ = std::fs::remove_file(&path);
    // A half-done upgrade (one column added, the version not yet bumped) is completed.
    let partial = sqlite_from_dump(DUMP);
    partial
        .exec("ALTER TABLE requests ADD COLUMN lease_prev TEXT", &[])
        .unwrap();
    let (store, _) = Store::open(partial).unwrap();
    assert_eq!(column_names(store.sql()), expected);
    assert_eq!(
        version(store.sql()),
        SqlValue::Text(SCHEMA_VERSION.to_string())
    );
}

#[test]
fn requests_left_by_01b8dfe_run_to_their_end() {
    let w = world();
    let ra = named("ra");
    let wire = wire();
    let sender = &wire["named"]["sender"];
    let continuation = &wire["named"]["continuation"];
    // ra was handed over to cont-1 by 01b8dfe. Its sender, delivered again, waits: a handover
    // recorded by the old code names no previous holder, so nothing can take the lease back.
    enqueue(
        &w,
        QueueName::Dispatch,
        sender["id"].as_str().unwrap(),
        sender["body"].as_str().unwrap(),
    );
    let (_, d) = w.step().unwrap();
    assert_eq!(d, Disposition::Ack);
    assert!(w
        .logs
        .contains(&format!("⏳ Request {ra} is being finalized elsewhere")));
    assert!(w.discord.all_posts().is_empty());
    // Its continuation, sent by 01b8dfe, posts the last 12 jobs and the summary of all 40.
    enqueue(
        &w,
        QueueName::Dispatch,
        continuation["id"].as_str().unwrap(),
        continuation["body"].as_str().unwrap(),
    );
    w.drain_for(1_000);
    let nonces = nonces_of(&w, &ra);
    let unique: BTreeSet<&String> = nonces.iter().collect();
    assert_eq!((nonces.len(), unique.len()), (12, 12));
    assert_eq!(state(&w, &ra), "closed");
    let summary = w.last_patch().unwrap()["embeds"][0].clone();
    assert_eq!(summary["fields"][0]["value"], "40");
    assert_eq!(summary["description"].as_str().unwrap().lines().count(), 40);
    let committed = (0..40)
        .filter(|i| {
            w.store.int(&format!(
                "SELECT COUNT(*) FROM history WHERE key = 'https://jobs.example.com/{i}' AND state = 1"
            )) == 1
        })
        .count();
    assert_eq!(committed, 40);
    w.drain();
    assert_eq!(nonces_of(&w, &ra).len(), 12);

    // re: dispatching under msg-777, job 0 reserved (maybe posted). Another finalize waits for
    // the lease, then takes over and posts job 0 again under the same nonce (Discord dedupes it).
    let re = named("re");
    run(
        &w.clock,
        la_commu_core::io::QueueApi::send(
            &w.queues,
            QueueName::Dispatch,
            vec![Message::finalize(&re).outgoing(0)],
        ),
    )
    .unwrap();
    w.drain();
    assert_eq!(state(&w, &re), "closed");
    let re_nonces = nonces_of(&w, &re);
    assert_eq!(re_nonces.len(), 3);
    assert!(re_nonces[0].ends_with("-0"));

    // rd (ready), rf (dispatching, its lease released by the DLQ) and rh (a ready preview) are
    // finalized; rg is closed and stays so.
    for rid in ["rd", "rf", "rh", "rg"] {
        let rid = named(rid);
        run(
            &w.clock,
            la_commu_core::io::QueueApi::send(
                &w.queues,
                QueueName::Dispatch,
                vec![Message::finalize(&rid).outgoing(0)],
            ),
        )
        .unwrap();
    }
    w.drain();
    for rid in ["rd", "rf", "rh", "rg"] {
        assert_eq!(state(&w, &named(rid)), "closed", "{rid}");
    }
    assert_eq!(nonces_of(&w, &named("rd")).len(), 2);
    assert_eq!(nonces_of(&w, &named("rf")).len(), 1);
    assert!(nonces_of(&w, &named("rg")).is_empty());
    assert!(w
        .discord
        .patches()
        .iter()
        .any(|p| p["embeds"][0]["title"] == "🧪 Job preview"));
}

#[test]
fn a_dead_letter_of_a_sender_of_01b8dfe_leaves_its_continuation_alone() {
    // ra was handed over to cont-1 by 01b8dfe, which recorded no previous holder. Its sender
    // (msg-10) is dead-lettered, with its own id, while cont-1 is queued: this Store cannot tell
    // it handed over, so it is a lease-less letter under a live lease and gets one more try,
    // not counted and recorded with its id (delivered again, it gets the same answer). The
    // continuation then posts the last 12 jobs and the summary of all 40; nothing is given up.
    let w = world();
    let ra = named("ra");
    let wire = wire();
    let sender = &wire["named"]["sender"];
    let continuation = &wire["named"]["continuation"];
    for _ in 0..2 {
        // First in line, before the retry the first delivery sent.
        w.queues.pending.borrow_mut().push_front(Queued {
            queue: QueueName::Dispatch,
            body: sender["body"].as_str().unwrap().to_string(),
            due_ms: w.clock.now(),
            id: sender["id"].as_str().unwrap().to_string(),
            attempts: 0,
            dlq: true,
        });
        let (q, d) = w.step().unwrap();
        assert!(q.dlq);
        assert_eq!(d, Disposition::Ack);
    }
    let row = |column: &str| {
        w.store.text(&format!(
            "SELECT CAST({column} AS TEXT) FROM requests WHERE id = '{ra}'"
        ))
    };
    assert_eq!(row("dlq_finalizes"), "0");
    assert_eq!(row("dlq_last"), "spared msg-10");
    assert_eq!(row("lease_id"), "cont-1");
    enqueue(
        &w,
        QueueName::Dispatch,
        continuation["id"].as_str().unwrap(),
        continuation["body"].as_str().unwrap(),
    );
    w.drain();
    assert_eq!(state(&w, &ra), "closed");
    let nonces = nonces_of(&w, &ra);
    let unique: BTreeSet<&String> = nonces.iter().collect();
    assert_eq!((nonces.len(), unique.len()), (12, 12));
    let summary = w.last_patch().unwrap()["embeds"][0].clone();
    assert_eq!(summary["fields"][0]["value"], "40");
    assert!(!w.logs.contains("🪦 Gave up"));
}

#[test]
fn busy_copies_of_01b8dfe_never_close_its_handed_over_request() {
    // ra was handed over to cont-1 by 01b8dfe. A busy copy 01b8dfe sent (no lease) is
    // delivered: the request is busy, and the copy it sends of itself carries a lease of its
    // own. Lease-less copies of 01b8dfe keep dying meanwhile, their letters with new ids: each
    // gets one more try, none is counted (01b8dfe's own copies cannot be told from a dead
    // holder), and the continuation then posts the last 12 jobs and the summary of all 40.
    let w = world();
    let ra = named("ra");
    let wire = wire();
    let copy = &wire["named"]["busy_copy"];
    let continuation = &wire["named"]["continuation"];
    let body = copy["body"].as_str().unwrap();
    enqueue(&w, QueueName::Dispatch, copy["id"].as_str().unwrap(), body);
    let (_, d) = w.step().unwrap();
    assert_eq!(d, Disposition::Ack);
    let sent = w.queues.sent_messages();
    let Some(Message::Finalize {
        lease: Some(lease), ..
    }) = sent.last()
    else {
        panic!("{sent:?}")
    };
    assert!(lease.starts_with("copy-"), "{lease}");
    for n in 0..6 {
        w.queues.pending.borrow_mut().push_back(Queued {
            queue: QueueName::Dispatch,
            body: body.to_string(),
            due_ms: 0,
            id: format!("msg-{}-dlq", 40 + n),
            attempts: 0,
            dlq: true,
        });
        let (q, d) = w.step().unwrap();
        assert!(q.dlq);
        assert_eq!(d, Disposition::Ack);
    }
    let row = |column: &str| {
        w.store.text(&format!(
            "SELECT CAST({column} AS TEXT) FROM requests WHERE id = '{ra}'"
        ))
    };
    assert_eq!(
        (row("state"), row("dlq_finalizes")),
        ("dispatching".into(), "0".into())
    );
    assert_eq!(row("lease_id"), "cont-1");
    enqueue(
        &w,
        QueueName::Dispatch,
        continuation["id"].as_str().unwrap(),
        continuation["body"].as_str().unwrap(),
    );
    w.drain();
    assert_eq!(state(&w, &ra), "closed");
    assert_eq!(nonces_of(&w, &ra).len(), 12);
    let summary = w.last_patch().unwrap()["embeds"][0].clone();
    assert_eq!(summary["fields"][0]["value"], "40");
    assert!(!w.logs.contains("🪦 Gave up"));
}

#[test]
fn a_job_reserved_by_01b8dfe_keeps_its_reservation_through_a_rate_limited_give_up() {
    // re: 01b8dfe's msg-777 planned at job 0 and reserved it (it may have posted it), then
    // died. Its redelivery runs this code: the crash is counted, and Discord rate-limits every
    // re-post until the dispatch gives up after 5 continuations. Job 0 keeps the reservation
    // 01b8dfe wrote and is named in the summary; a new request with the same job right after
    // reports a duplicate instead of posting it again.
    let w = world();
    let re = named("re");
    w.discord.script(
        la_commu_core::io::HttpMethod::Post,
        "/channels/1/messages",
        (0..5)
            .map(|_| {
                discord_json(
                    429,
                    json!({"message": "You are being rate limited.", "retry_after": 12.5, "global": false}),
                )
            })
            .collect(),
    );
    enqueue(
        &w,
        QueueName::Dispatch,
        "msg-777",
        &Message::finalize(&re).outgoing(0).body,
    );
    w.drain();
    assert_eq!(state(&w, &re), "closed");
    let summary = w.last_patch().unwrap()["embeds"][0].clone();
    let notes = summary["fields"][1]["value"].as_str().unwrap().to_string();
    assert!(
        notes.contains("Failed to post `Re 0` to #art-jobs: Discord kept rate-limiting the bot"),
        "{notes}"
    );
    assert!(
        notes.contains("Discord kept rate-limiting the bot; 2 job(s) were not posted."),
        "{notes}"
    );
    assert_eq!(
        w.store.text(
            "SELECT owner FROM history WHERE key = 'https://jobs.example.com/re0' AND state = 0"
        ),
        re.clone() + ":0"
    );
    w.openai.push(openai_jobs(json!([{"job_title": "Re 0", "company_name": "Pixel Forge", "team": "art", "job_url": "https://jobs.example.com/re0"}])));
    let (other, _) = w.post("image: https://cdn.example.com/again.png");
    w.drain();
    assert_eq!(state(&w, &other), "closed");
    assert!(w.logs.contains("🔁 Duplicate job ignored: 'Re 0'"));
    assert_eq!(w.discord.posts("1").len(), 5);
}

/// A `-- {key}=` header line of an SQL dump fixture.
fn header(dump: &str, key: &str) -> String {
    let prefix = format!("-- {key}=");
    dump.lines()
        .find_map(|l| l.strip_prefix(prefix.as_str()))
        .unwrap_or_else(|| panic!("no {prefix} line"))
        .to_string()
}

#[test]
fn a_job_01b8dfe_posted_past_its_plan_cursor_keeps_its_reservation_through_a_rate_limited_give_up()
{
    // An 01b8dfe finalize delivery planned at job 0, committed it together with job 1's
    // reservation, posted job 1 and died before that commit (`store-01b8dfe-died.sql`, written
    // by that code). Its redelivery runs this code, and every re-post of job 1 is rate-limited
    // until the dispatch gives up after 5 continuations. The death happened at job 1 although
    // the dead delivery planned at job 0: job 1 keeps the reservation 01b8dfe wrote and is
    // named in the summary, job 2 is counted as not posted, and a new request with job 1
    // reports a duplicate instead of posting it a second time.
    let (store, warnings) = Store::open(sqlite_from_dump(DIED)).unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    let w = World::with_store(test_config(&[]), store, dump_now_ms(DIED));
    let rj = header(DIED, "rj");
    let row = |column: &str| {
        w.store.text(&format!(
            "SELECT CAST({column} AS TEXT) FROM requests WHERE id = '{rj}'"
        ))
    };
    assert_eq!(
        (
            row("cursor"),
            row("plan_open"),
            row("plan_cursor"),
            row("died_cursor")
        ),
        ("1".into(), "1".into(), "0".into(), "-1".into())
    );
    w.discord.script(
        la_commu_core::io::HttpMethod::Post,
        "/channels/2/messages",
        (0..5)
            .map(|_| {
                discord_json(
                    429,
                    json!({"message": "You are being rate limited.", "retry_after": 12.5, "global": false}),
                )
            })
            .collect(),
    );
    enqueue(
        &w,
        QueueName::Dispatch,
        &header(DIED, "finalize_id"),
        &header(DIED, "finalize_body"),
    );
    w.drain();
    assert_eq!(state(&w, &rj), "closed");
    assert_eq!(w.discord.posts("2").len(), 5);
    let summary = w.last_patch().unwrap()["embeds"][0].clone();
    assert_eq!(summary["fields"][0]["value"], "1");
    let notes = summary["fields"][1]["value"].as_str().unwrap().to_string();
    assert!(
        notes.contains("Failed to post `Rj 1` to #dev-jobs: Discord kept rate-limiting the bot"),
        "{notes}"
    );
    assert!(
        notes.contains("Discord kept rate-limiting the bot; 1 job(s) were not posted."),
        "{notes}"
    );
    assert_eq!(
        w.store.text(
            "SELECT owner FROM history WHERE key = 'https://jobs.example.com/rj1' AND state = 0"
        ),
        format!("{rj}:1")
    );
    w.openai.push(openai_jobs(json!([{"job_title": "Rj 1", "company_name": "Pixel Forge", "team": "dev", "job_url": "https://jobs.example.com/rj1"}])));
    let (other, _) = w.post("image: https://cdn.example.com/again.png");
    w.drain();
    assert_eq!(state(&w, &other), "closed");
    assert!(w.logs.contains("🔁 Duplicate job ignored: 'Rj 1'"));
    assert_eq!(w.discord.posts("2").len(), 5);
}

#[test]
fn timers_and_sources_left_by_01b8dfe_run_to_their_end() {
    let w = world();
    let wire = wire();
    // rc2's summary timer took the interim lease, then its `/interim_done` failed. Its
    // redelivery (same message id, so the same holder) sends the interim message, records it,
    // and schedules the hard stop.
    let rc2 = named("rc2");
    let timer = &wire["named"]["timer_rc2"];
    enqueue(
        &w,
        QueueName::Timers,
        timer["id"].as_str().unwrap(),
        timer["body"].as_str().unwrap(),
    );
    let (_, d) = w.step().unwrap();
    assert_eq!(d, Disposition::Ack);
    assert!(w
        .discord
        .patches()
        .iter()
        .any(|p| p["embeds"][0]["title"] == "⏳ Job posting in progress"));
    assert_eq!(
        w.store.int(&format!(
            "SELECT interim_sent FROM requests WHERE id = '{rc2}'"
        )),
        1
    );
    // rc1's hard stop, as 01b8dfe queued it: at T0 + 2 h both pages are abandoned and the
    // request ends with its error card.
    let rc1 = named("rc1");
    let hard = wire["queue_messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| {
            m["body"]
                .as_str()
                .is_some_and(|b| b.contains(&rc1) && b.contains("\"hard\""))
        })
        .expect("rc1's hard timer")["body"]
        .as_str()
        .unwrap()
        .to_string();
    w.clock.set(START_MS + 120 * 60_000);
    enqueue(&w, QueueName::Timers, "msg-hard", &hard);
    w.drain_for(60_000);
    assert_eq!(state(&w, &rc1), "closed");
    assert!(w.logs.contains(&format!(
        "⏰ Request {rc1}: 2 source(s) did not finish by the hard deadline"
    )));
    // rb's page was stored by 01b8dfe's fetch phase: the recorded parse message reads it.
    let rb = named("rb");
    let parse = wire["queue_messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| {
            m["body"]
                .as_str()
                .is_some_and(|b| b.contains(&rb) && b.contains("\"t\":\"parse\""))
        })
        .expect("rb's parse")["body"]
        .as_str()
        .unwrap()
        .to_string();
    w.openai.push(openai_jobs(json!([{
        "job_title": "Rb 0", "company_name": "Pixel Forge", "team": "art", "job_url": "https://jobs.example.com/rb0"
    }])));
    enqueue(&w, QueueName::Sources, "msg-parse", &parse);
    let (_, d) = w.step().unwrap();
    assert_eq!(d, Disposition::Ack);
    assert_eq!(
        w.store.text(&format!(
            "SELECT status FROM sources WHERE request_id = '{rb}' AND idx = 0"
        )),
        "done"
    );
    assert!(w.openai.prompts()[0].contains("Jobs on a"));
    let _ = TimerStage::Hard;
}

#[test]
fn queue_messages_of_01b8dfe_decode_to_the_same_bodies() {
    // A message in flight during the redeploy is read by this code. The format did not move:
    // each body decodes, and encodes back to the same bytes.
    let wire = wire();
    let messages = wire["queue_messages"].as_array().unwrap();
    assert!(messages.len() >= 20);
    let mut kinds = BTreeSet::new();
    for m in messages {
        let body = m["body"].as_str().unwrap();
        let decoded = Message::decode(body).unwrap_or_else(|e| panic!("{body}: {e}"));
        assert_eq!(decoded.outgoing(0).body, body);
        assert_eq!(
            format!("{:?}", decoded.queue()),
            m["queue"].as_str().unwrap()
        );
        kinds.insert(decoded.kind());
    }
    assert_eq!(
        kinds.into_iter().collect::<Vec<_>>(),
        ["cpu_probe", "fetch", "finalize", "parse", "timer"]
    );
    // The Store's side of the deploy: requests an 01b8dfe Worker sends, answers an 01b8dfe
    // Store gives.
    let requests = &wire["store_requests"];
    let step: StepRequest = serde_json::from_value(requests["step_take_back"].clone()).unwrap();
    assert!(step.lease_to.is_some());
    let _: StepRequest = serde_json::from_value(requests["step_handover"].clone()).unwrap();
    let abort: AbortAdmission =
        serde_json::from_value(requests["abort_admission"].clone()).unwrap();
    assert_eq!(abort.stamp_id, Some(4));
    let _: AbortAdmission =
        serde_json::from_value(requests["abort_admission_lost"].clone()).unwrap();
    for key in ["dlq_finalize", "dlq_continuation", "dlq_timer"] {
        let _: DlqRequest = serde_json::from_value(requests[key].clone()).unwrap();
    }
    let answers = &wire["store_answers"];
    assert!(matches!(
        serde_json::from_value::<AdmitResponse>(answers["admitted"].clone()).unwrap(),
        AdmitResponse::Admitted {
            stamp_id: Some(9),
            ..
        }
    ));
    assert!(matches!(
        serde_json::from_value::<AdmitResponse>(answers["admitted_empty"].clone()).unwrap(),
        AdmitResponse::AdmittedEmpty {
            stamp_id: Some(10),
            ..
        }
    ));
    let _: AbortResponse = serde_json::from_value(answers["abort_kept"].clone()).unwrap();
    let gave_up: DlqResponse = serde_json::from_value(answers["dlq_gave_up"].clone()).unwrap();
    assert!(gave_up.gave_up);
    let _: StepResponse = serde_json::from_value(answers["step_handover"].clone()).unwrap();
    let _: PlanResponse = serde_json::from_value(answers["plan_busy"].clone()).unwrap();
}

/// Sends a recorded Store request body of 01b8dfe's Worker to this Store.
fn store_call(w: &World, route: &str, body: &Value) -> Value {
    let reply = handle(
        &w.store.store,
        &la_commu_core::io::StoreHttpRequest {
            method: la_commu_core::io::HttpMethod::Post,
            route: route.into(),
            query: vec![],
            body: serde_json::to_vec(body).unwrap(),
        },
        w.clock.now() as i64,
    );
    assert_eq!(
        reply.status,
        200,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    serde_json::from_slice(&reply.body).unwrap()
}

#[test]
fn an_undo_sent_by_01b8dfe_drops_a_ready_request() {
    // F3: rd finished collecting under 01b8dfe and dispatched nothing. An undo in flight
    // during the redeploy (the old Worker's body, its `/admit` answer lost) now drops it with
    // its stamp, and its queued finalize finds nothing.
    let w = world();
    let rd = named("rd");
    let stamps = |user: &str| {
        w.store.int(&format!(
            "SELECT COUNT(*) FROM rate_stamps WHERE user_id = '{user}'"
        ))
    };
    assert_eq!(stamps("43"), 1);
    let answer = store_call(
        &w,
        "abort_admission",
        &wire()["store_requests"]["abort_admission_lost"],
    );
    assert_eq!(answer, json!({"ok": true, "kept": false}));
    assert_eq!(state(&w, &rd), "");
    assert_eq!(stamps("43"), 0);
    run(
        &w.clock,
        la_commu_core::io::QueueApi::send(
            &w.queues,
            QueueName::Dispatch,
            vec![Message::finalize(&rd).outgoing(0)],
        ),
    )
    .unwrap();
    w.drain_for(1_000);
    assert!(nonces_of(&w, &rd).is_empty());
    assert!(w.discord.patches().is_empty());
}

#[test]
fn an_undo_sent_by_01b8dfe_releases_only_its_request_s_stamp() {
    // F3: an undo body of the old Worker names a stamp id. The id alone may name another
    // user's stamp (SQLite reuses ids); here it names rb's stamp (4, user 42) while undoing rd
    // (stamp 5, user 43). The stamp recorded with rd goes with it, and stamp 4 stays.
    let w = world();
    let body = &wire()["store_requests"]["abort_admission"];
    assert_eq!(body["stamp_id"], 4);
    let owner = |id: i64| {
        w.store.text(&format!(
            "SELECT COALESCE((SELECT user_id FROM rate_stamps WHERE id = {id}), '')"
        ))
    };
    assert_eq!((owner(4), owner(5)), ("42".to_string(), "43".to_string()));
    let answer = store_call(&w, "abort_admission", body);
    assert_eq!(answer, json!({"ok": true, "kept": false}));
    assert_eq!(state(&w, &named("rd")), "");
    assert_eq!((owner(4), owner(5)), ("42".to_string(), String::new()));
    // Retried, it finds no request: nothing more is deleted.
    store_call(&w, "abort_admission", body);
    assert_eq!(owner(4), "42");
}

#[test]
fn lease_and_dead_letter_bodies_of_01b8dfe_meet_the_upgraded_store() {
    // During the redeploy an old Worker may still send these. ra was handed over by 01b8dfe,
    // which recorded no previous holder: the old sender's take-back is refused (its
    // redelivery waits, as under 01b8dfe), and the continuation keeps its lease.
    let w = world();
    let requests = &wire()["store_requests"];
    assert_eq!(
        store_call(&w, "step", &requests["step_take_back"]),
        json!({"status": "lease_lost"})
    );
    assert_eq!(
        w.store.text(&format!(
            "SELECT lease_id FROM requests WHERE id = '{}'",
            named("ra")
        )),
        "cont-1"
    );
    // A dead continuation of ra (it carried cont-1, the live lease): released and counted.
    let dead = store_call(&w, "dlq", &requests["dlq_continuation"]);
    assert_eq!(
        (dead["action"].as_str(), dead["gave_up"].as_bool()),
        (Some("finalize"), Some(false))
    );
    // rf already had its DLQ retry under 01b8dfe (no lease left): a new dead letter gives up,
    // and the same letter again repeats the give-up.
    let dead = store_call(&w, "dlq", &requests["dlq_finalize"]);
    assert_eq!(dead["gave_up"], true);
    assert_eq!(state(&w, &named("rf")), "closed");
    let again = store_call(&w, "dlq", &requests["dlq_finalize"]);
    assert_eq!(again["gave_up"], true);
    // A dead summary timer of rc1 (collecting, interim sent): the hard stop is scheduled.
    let dead = store_call(&w, "dlq", &requests["dlq_timer"]);
    assert_eq!(dead["action"], "schedule_hard");
}
