//! The Store DO over real SQLite (rusqlite, bundled): admission, budget, rate limits, lanes and
//! claims, the request state machine and its leases, timers, dedupe reservations, GC and
//! history (HIS-07..12, LIM, CLI-10, design 2.2-2.8).

mod common;

use common::world::{handle, new_store, Sqlite, START_MS};
use la_commu_core::history::{build_job_key, lookup_keys};
use la_commu_core::io::{HttpMethod, Sql, SqlValue, StoreHttpRequest};
use la_commu_core::jobs::JobPosting;
use la_commu_core::queue_msg::{SourceKind, TimerStage};
use la_commu_core::reference;
use la_commu_core::store::{Store, LEASE_MS, LEASE_PREFIX};
use la_commu_core::store_api::*;
use std::collections::BTreeSet;

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::{json, Value};

const T: i64 = START_MS as i64;
const MIN: i64 = 60_000;

fn call<B: Serialize, R: DeserializeOwned>(
    store: &Store<Sqlite>,
    route: &str,
    body: &B,
    now: i64,
) -> R {
    let reply = handle(
        store,
        &StoreHttpRequest {
            method: HttpMethod::Post,
            route: route.into(),
            query: vec![],
            body: serde_json::to_vec(body).unwrap(),
        },
        now,
    );
    assert_eq!(
        reply.status,
        200,
        "{route}: {}",
        String::from_utf8_lossy(&reply.body)
    );
    serde_json::from_slice(&reply.body).unwrap()
}

fn status_of<B: Serialize>(store: &Store<Sqlite>, route: &str, body: &B, now: i64) -> u16 {
    handle(
        store,
        &StoreHttpRequest {
            method: HttpMethod::Post,
            route: route.into(),
            query: vec![],
            body: serde_json::to_vec(body).unwrap(),
        },
        now,
    )
    .status
}

fn get(store: &Store<Sqlite>, route: &str, query: &[(&str, &str)], now: i64) -> (u16, Vec<u8>) {
    let reply = handle(
        store,
        &StoreHttpRequest {
            method: HttpMethod::Get,
            route: route.into(),
            query: query
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            body: vec![],
        },
        now,
    );
    (reply.status, reply.body)
}

fn int(store: &Store<Sqlite>, sql: &str) -> i64 {
    store.sql().exec(sql, &[]).unwrap().rows[0][0]
        .as_i64()
        .unwrap()
}

fn text(store: &Store<Sqlite>, sql: &str) -> String {
    store.sql().exec(sql, &[]).unwrap().rows[0][0]
        .as_str()
        .unwrap_or("")
        .to_string()
}

fn page(idx: u32, url: &str) -> SourceSpec {
    SourceSpec {
        idx,
        url: url.into(),
        kind: SourceKind::Page,
        host_key: reference::host_key(url),
    }
}

fn image(idx: u32, url: &str) -> SourceSpec {
    SourceSpec {
        idx,
        url: url.into(),
        kind: SourceKind::Image,
        host_key: String::new(),
    }
}

fn admit_req(id: &str, kind: RequestKind, sources: Vec<SourceSpec>) -> AdmitRequest {
    AdmitRequest {
        id: id.into(),
        kind,
        guild_id: "123".into(),
        user_id: "42".into(),
        app_id: "77".into(),
        token: "tok".into(),
        created_ms: T,
        trusted: false,
        hour_limit: 20,
        day_limit: 100,
        lanes: 2,
        sources_max: 400,
        rows_max: 20_000,
        pre_issues: vec![],
        sources,
    }
}

fn admit(store: &Store<Sqlite>, req: &AdmitRequest, now: i64) -> AdmitResponse {
    call(store, "admit", req, now)
}

fn claimed_idx(r: &AdmitResponse) -> Vec<u32> {
    match r {
        AdmitResponse::Admitted { claimed, .. } => claimed.iter().map(|c| c.idx).collect(),
        other => panic!("{other:?}"),
    }
}

fn start(
    store: &Store<Sqlite>,
    rid: &str,
    idx: u32,
    phase: Phase,
    now: i64,
) -> SourceStartResponse {
    call(
        store,
        "source_start",
        &SourceStart {
            rid: rid.into(),
            idx,
            phase,
            max_phase_ms: 60_000,
            lanes: 2,
            jobs_max: 100,
        },
        now,
    )
}

fn done_with(
    store: &Store<Sqlite>,
    rid: &str,
    idx: u32,
    jobs: Value,
    lanes: u32,
    jobs_max: u32,
    now: i64,
) -> SourceDoneResponse {
    let n = jobs.as_array().map_or(0, Vec::len) as u32;
    call(
        store,
        "source_done",
        &json!({"rid": rid, "idx": idx, "issues": [], "retryable": false, "job_count": n, "jobs": jobs, "lanes": lanes, "jobs_max": jobs_max}),
        now,
    )
}

fn done(store: &Store<Sqlite>, rid: &str, idx: u32, jobs: Value, now: i64) -> SourceDoneResponse {
    done_with(store, rid, idx, jobs, 2, 100, now)
}

fn claims(r: &SourceDoneResponse) -> Vec<u32> {
    match r {
        SourceDoneResponse::Recorded { claimed, .. }
        | SourceDoneResponse::Duplicate { claimed, .. } => claimed.iter().map(|c| c.idx).collect(),
        _ => vec![],
    }
}

fn finalize_of(r: &SourceDoneResponse) -> bool {
    matches!(
        r,
        SourceDoneResponse::Recorded { finalize: true, .. }
            | SourceDoneResponse::Duplicate { finalize: true, .. }
    )
}

fn plan(store: &Store<Sqlite>, rid: &str, lease: &str, now: i64) -> PlanResponse {
    call(
        store,
        "plan",
        &PlanRequest {
            rid: rid.into(),
            lease_id: lease.into(),
            max_jobs: 36,
            one_copy: false,
        },
        now,
    )
}

fn step(store: &Store<Sqlite>, req: &StepRequest, now: i64) -> StepResponse {
    call(store, "step", req, now)
}

fn reserve(
    store: &Store<Sqlite>,
    rid: &str,
    lease: &str,
    seq: u32,
    keys: Vec<String>,
    done: Option<StepDone>,
    now: i64,
) -> ReserveResult {
    match step(
        store,
        &StepRequest {
            rid: rid.into(),
            lease_id: lease.into(),
            done,
            reserve: Some(StepReserve { seq, keys }),
            ..StepRequest::default()
        },
        now,
    ) {
        StepResponse::Ok { reserve, .. } => reserve.unwrap(),
        StepResponse::LeaseLost => panic!("lease lost"),
    }
}

/// A `post` request with one page source holding `jobs`, ready for dispatch.
fn ready_request(store: &Store<Sqlite>, rid: &str, jobs: Value, now: i64) {
    admit(
        store,
        &admit_req(rid, RequestKind::Post, vec![page(0, "https://a.com/1")]),
        now,
    );
    start(store, rid, 0, Phase::Fetch, now);
    let r = done(store, rid, 0, jobs, now);
    assert!(finalize_of(&r));
}

#[test]
fn admit_persists_capped_sources() {
    // CLI-10: the URL cap is applied once, at admission, and stored with the request.
    let store = new_store();
    let reference: String = (0..30)
        .map(|i| format!("https://site{i}.example/job "))
        .collect();
    let p = reference::plan(&reference, 25);
    let mut req = admit_req("1", RequestKind::Post, vec![]);
    req.pre_issues = p.pre_issues();
    req.sources = p
        .sources
        .iter()
        .map(|s| SourceSpec {
            idx: s.idx,
            url: s.url.clone(),
            kind: s.kind.into(),
            host_key: s.host_key.clone(),
        })
        .collect();
    let r = admit(&store, &req, T);
    assert_eq!(claimed_idx(&r), [0, 1]);
    assert_eq!(
        int(
            &store,
            "SELECT COUNT(*) FROM sources WHERE request_id = '1'"
        ),
        25
    );
    assert_eq!(
        int(&store, "SELECT sources_total FROM requests WHERE id = '1'"),
        25
    );
    assert_eq!(
        text(&store, "SELECT pre_issues FROM requests WHERE id = '1'"),
        r#"["Only the first 25 URLs were processed; 5 extra URL(s) were ignored."]"#
    );
    // The same interaction again is a duplicate.
    assert_eq!(admit(&store, &req, T), AdmitResponse::Duplicate);
}

#[test]
fn lane_claims_serialize_hosts_and_progress() {
    let store = new_store();
    let req = admit_req(
        "2",
        RequestKind::Post,
        vec![
            page(0, "https://a.com/1"),
            page(1, "https://A.com/2"),
            page(2, "https://b.com/1"),
            image(3, "https://c.com/p.png"),
        ],
    );
    // Lanes 2: a.com/1 and b.com/1 (A.com/2 waits for its host).
    assert_eq!(claimed_idx(&admit(&store, &req, T)), [0, 2]);
    start(&store, "2", 0, Phase::Fetch, T);
    let r = done(&store, "2", 0, json!([]), T);
    assert_eq!(claims(&r), [1]);
    assert!(!finalize_of(&r));
    // A redelivered source_done re-sends the still-queued claims (m5, P10).
    let again = done(&store, "2", 0, json!([]), T);
    assert!(matches!(again, SourceDoneResponse::Duplicate { .. }));
    assert_eq!(claims(&again), [1]);
    start(&store, "2", 2, Phase::Fetch, T);
    assert_eq!(claims(&done(&store, "2", 2, json!([]), T)), [3]);
    start(&store, "2", 1, Phase::Fetch, T);
    assert!(claims(&done(&store, "2", 1, json!([]), T)).is_empty());
    let last = done(&store, "2", 3, json!([{"job_title": "A"}]), T);
    assert!(finalize_of(&last));
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '2'"),
        "ready"
    );
    assert_eq!(
        int(&store, "SELECT jobs_found FROM requests WHERE id = '2'"),
        1
    );

    // SOURCE_LANES=1 restores strict sequence.
    let mut req = admit_req(
        "3",
        RequestKind::Post,
        vec![page(0, "https://x.com/1"), page(1, "https://y.com/1")],
    );
    req.lanes = 1;
    assert_eq!(claimed_idx(&admit(&store, &req, T)), [0]);
    assert_eq!(
        claims(&done_with(&store, "3", 0, json!([]), 1, 100, T)),
        [1]
    );
}

#[test]
fn same_host_runs_one_at_a_time() {
    let store = new_store();
    let req = admit_req(
        "4",
        RequestKind::Post,
        (0..3)
            .map(|i| page(i, &format!("https://www.linkedin.com/posts/{i}")))
            .collect(),
    );
    assert_eq!(claimed_idx(&admit(&store, &req, T)), [0]);
    assert_eq!(claims(&done(&store, "4", 0, json!([]), T)), [1]);
    assert_eq!(claims(&done(&store, "4", 1, json!([]), T)), [2]);
}

#[test]
fn source_start_degrade_page_and_deadline() {
    let store = new_store();
    admit(
        &store,
        &admit_req(
            "5",
            RequestKind::Post,
            vec![page(0, "https://a.com/1"), page(1, "https://b.com/1")],
        ),
        T,
    );
    // degrade = fetch starts before this one, capped at 2 (P4).
    let degrades: Vec<u8> = (0..4)
        .map(|_| start(&store, "5", 0, Phase::Fetch, T).degrade)
        .collect();
    assert_eq!(degrades, [0, 1, 2, 2]);
    let s = start(&store, "5", 0, Phase::Parse, T);
    assert!(s.go && !s.page_stored);
    assert_eq!(s.kind, Some(RequestKind::Post));
    assert_eq!(s.hard_at, T + 120 * MIN);
    // A stored page is reported (phase 1 redelivered after the PUT).
    let put = handle(
        &store,
        &StoreHttpRequest {
            method: HttpMethod::Put,
            route: "page".into(),
            query: vec![("rid".into(), "5".into()), ("idx".into(), "0".into())],
            body: b"{\"v\":1}".to_vec(),
        },
        T,
    );
    assert_eq!(put.status, 200);
    assert!(start(&store, "5", 0, Phase::Fetch, T).page_stored);
    assert_eq!(
        get(&store, "page", &[("rid", "5"), ("idx", "0")], T),
        (200, b"{\"v\":1}".to_vec())
    );
    assert_eq!(get(&store, "page", &[("rid", "5"), ("idx", "1")], T).0, 404);
    // Past the hard stop: the source is abandoned (STR-N2) and the next one claimed.
    let late = call::<_, SourceStartResponse>(
        &store,
        "source_start",
        &SourceStart {
            rid: "5".into(),
            idx: 1,
            phase: Phase::Fetch,
            max_phase_ms: 60_000,
            lanes: 2,
            jobs_max: 100,
        },
        T + 119 * MIN + 30_000,
    );
    assert!(!late.go);
    assert_eq!(late.reason.as_deref(), Some("deadline"));
    assert!(text(
        &store,
        "SELECT issues FROM sources WHERE request_id = '5' AND idx = 1"
    )
    .contains(
        "Processing did not finish in time for https://b.com/1; nothing was posted from it."
    ));
    // The ended source stops; its page record is deleted when it is done.
    assert_eq!(
        start(&store, "5", 1, Phase::Fetch, T).reason.as_deref(),
        Some("ended")
    );
    done(&store, "5", 0, json!([]), T);
    assert_eq!(get(&store, "page", &[("rid", "5"), ("idx", "0")], T).0, 404);
    assert_eq!(
        start(&store, "nope", 0, Phase::Fetch, T).reason.as_deref(),
        Some("gone")
    );
}

#[test]
fn timer_action_table() {
    let store = new_store();
    let timer = |rid: &str, stage: TimerStage, holder: &str, now: i64| -> TimerResponse {
        call(
            &store,
            "timer",
            &TimerRequest {
                rid: rid.into(),
                stage,
                holder: holder.into(),
                jobs_max: 100,
            },
            now,
        )
    };
    // Missing → none.
    assert_eq!(
        timer("x", TimerStage::Summary, "timer:1", T),
        TimerResponse::None
    );
    // Post collecting at the summary stage → interim with a 60 s lease.
    admit(
        &store,
        &admit_req(
            "10",
            RequestKind::Post,
            vec![page(0, "https://a.com/1"), page(1, "https://b.com/2")],
        ),
        T,
    );
    done(&store, "10", 0, json!([{"job_title": "A"}]), T);
    match timer("10", TimerStage::Summary, "timer:1", T + 13 * MIN) {
        TimerResponse::Interim {
            sources_ended,
            sources_total,
            token,
            app_id,
            kind,
            ..
        } => {
            assert_eq!((sources_ended, sources_total), (1, 2));
            assert_eq!(
                (token.as_str(), app_id.as_str(), kind),
                ("tok", "77", RequestKind::Post)
            );
        }
        other => panic!("{other:?}"),
    }
    // Another holder while the interim lease is live → none; the same holder retakes it.
    assert_eq!(
        timer("10", TimerStage::Summary, "timer:2", T + 13 * MIN),
        TimerResponse::None
    );
    assert!(matches!(
        timer("10", TimerStage::Summary, "timer:1", T + 13 * MIN),
        TimerResponse::Interim { .. }
    ));
    // A plan while the interim lease is held → busy.
    assert!(matches!(
        plan(&store, "10", "msg-9", T + 13 * MIN),
        PlanResponse::Busy { .. }
    ));
    let d: InterimDoneResponse = call(
        &store,
        "interim_done",
        &InterimDone {
            rid: "10".into(),
            holder: "timer:1".into(),
        },
        T,
    );
    assert!(!d.finalize);
    // interim_sent → schedule_hard.
    assert_eq!(
        timer("10", TimerStage::Summary, "timer:1", T + 13 * MIN),
        TimerResponse::ScheduleHard {
            hard_at: T + 120 * MIN
        }
    );
    // Hard stage, still collecting → abandon (STR-N2), ready, finalize.
    assert_eq!(
        timer("10", TimerStage::Hard, "timer:3", T + 120 * MIN),
        TimerResponse::Finalize { abandoned: 1 }
    );
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '10'"),
        "ready"
    );
    assert_eq!(
        int(&store, "SELECT jobs_total FROM requests WHERE id = '10'"),
        1
    );
    // A late result for the abandoned source.
    assert_eq!(
        done(&store, "10", 1, json!([{"job_title": "B"}]), T),
        SourceDoneResponse::Late
    );
    // Ready → finalize (a lost finalize is re-sent, m5).
    assert_eq!(
        timer("10", TimerStage::Summary, "timer:4", T),
        TimerResponse::Finalize { abandoned: 0 }
    );
    // Dispatching with a live lease → none; with an expired lease → finalize.
    assert!(matches!(
        plan(&store, "10", "msg-1", T),
        PlanResponse::Ok(_)
    ));
    assert_eq!(
        timer("10", TimerStage::Hard, "timer:5", T + MIN),
        TimerResponse::None
    );
    assert_eq!(
        timer("10", TimerStage::Hard, "timer:5", T + 4 * MIN),
        TimerResponse::Finalize { abandoned: 0 }
    );
    // Closed → none.
    call::<_, OkResponse>(
        &store,
        "close",
        &CloseRequest {
            rid: "10".into(),
            lease_id: "msg-1".into(),
            delivered: true,
        },
        T,
    );
    assert_eq!(
        timer("10", TimerStage::Hard, "timer:6", T),
        TimerResponse::None
    );

    // Preview collecting at the summary stage → abandon (STR-N2p) and finalize.
    admit(
        &store,
        &admit_req("11", RequestKind::Preview, vec![page(0, "https://a.com/1")]),
        T,
    );
    assert_eq!(
        timer("11", TimerStage::Summary, "timer:7", T + 13 * MIN),
        TimerResponse::Finalize { abandoned: 1 }
    );
    assert_eq!(
        text(&store, "SELECT issues FROM sources WHERE request_id = '11'"),
        r#"["Processing did not finish in time for https://a.com/1."]"#
    );
}

#[test]
fn interim_done_reports_ready() {
    let store = new_store();
    admit(
        &store,
        &admit_req("12", RequestKind::Post, vec![page(0, "https://a.com/1")]),
        T,
    );
    let _: TimerResponse = call(
        &store,
        "timer",
        &TimerRequest {
            rid: "12".into(),
            stage: TimerStage::Summary,
            holder: "timer:1".into(),
            jobs_max: 100,
        },
        T,
    );
    // Collection ends while the interim runs: finalize is answered once the interim is done.
    assert!(finalize_of(&done(&store, "12", 0, json!([]), T)));
    let d: InterimDoneResponse = call(
        &store,
        "interim_done",
        &InterimDone {
            rid: "12".into(),
            holder: "timer:1".into(),
        },
        T,
    );
    assert!(d.finalize);
    assert!(matches!(
        plan(&store, "12", "msg-1", T),
        PlanResponse::Ok(_)
    ));
}

#[test]
fn budget_accounting_and_refusal_without_a_slot() {
    let store = new_store();
    let mut req = admit_req(
        "20",
        RequestKind::Post,
        vec![page(0, "https://a.com/1"), page(1, "https://b.com/1")],
    );
    req.sources_max = 3;
    admit(&store, &req, T);
    let day = "2026-11-24";
    assert_eq!(
        int(
            &store,
            &format!("SELECT sources FROM budget WHERE day = '{day}'")
        ),
        2
    );
    assert_eq!(
        int(
            &store,
            &format!("SELECT rows_est FROM budget WHERE day = '{day}'")
        ),
        32
    );
    done(&store, "20", 0, json!([{"a": 1}, {"b": 2}]), T);
    assert_eq!(
        int(
            &store,
            &format!("SELECT rows_est FROM budget WHERE day = '{day}'")
        ),
        32 + 8
    );
    // 2 + 2 > 3: refused, no rate-limit slot used, nothing stored.
    let mut over = admit_req(
        "21",
        RequestKind::Post,
        vec![page(0, "https://a.com/1"), page(1, "https://b.com/1")],
    );
    over.sources_max = 3;
    match admit(&store, &over, T) {
        AdmitResponse::OverBudget { meter, reset_unix } => {
            assert_eq!(meter, "sources");
            assert_eq!(reset_unix, 1_795_564_800);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(int(&store, "SELECT COUNT(*) FROM rate_stamps"), 1);
    assert_eq!(
        int(&store, "SELECT COUNT(*) FROM requests WHERE id = '21'"),
        0
    );
    // Trusted members are guarded too (it protects the account).
    over.trusted = true;
    assert!(matches!(
        admit(&store, &over, T),
        AdmitResponse::OverBudget { .. }
    ));
    // Rows meter.
    let mut rows = admit_req("22", RequestKind::Post, vec![page(0, "https://a.com/1")]);
    rows.rows_max = 40;
    assert!(
        matches!(admit(&store, &rows, T), AdmitResponse::OverBudget { ref meter, .. } if meter == "rows")
    );
    // Abort subtracts the admission share.
    call::<_, OkResponse>(
        &store,
        "abort_admission",
        &AbortAdmission {
            id: "20".into(),
            stamp_id: None,
            ..AbortAdmission::default()
        },
        T,
    );
    assert_eq!(
        int(
            &store,
            &format!("SELECT sources FROM budget WHERE day = '{day}'")
        ),
        0
    );
    assert_eq!(
        int(
            &store,
            "SELECT COUNT(*) FROM sources WHERE request_id = '20'"
        ),
        0
    );
}

#[test]
fn rate_limit_persists_and_releases() {
    // LIM-01/07 over the store: the stamp is persisted and released by abort_admission.
    let store = new_store();
    let req = |id: &str| {
        let mut r = admit_req(
            id,
            RequestKind::Preview,
            vec![image(0, "https://c.com/p.png")],
        );
        r.hour_limit = 1;
        r.day_limit = 0;
        r
    };
    let stamp = match admit(&store, &req("30"), T) {
        AdmitResponse::Admitted { stamp_id, .. } => stamp_id,
        other => panic!("{other:?}"),
    };
    assert!(stamp.is_some());
    match admit(&store, &req("31"), T + 1000) {
        AdmitResponse::Blocked {
            retry_after_s,
            window,
            limit,
        } => {
            assert_eq!((window.as_str(), limit), ("hour", 1));
            assert_eq!(retry_after_s, 3599.0);
        }
        other => panic!("{other:?}"),
    }
    // A blocked attempt records nothing.
    assert_eq!(int(&store, "SELECT COUNT(*) FROM rate_stamps"), 1);
    call::<_, OkResponse>(
        &store,
        "abort_admission",
        &AbortAdmission {
            id: "30".into(),
            stamp_id: stamp,
            ..AbortAdmission::default()
        },
        T,
    );
    assert!(matches!(
        admit(&store, &req("32"), T + 2000),
        AdmitResponse::Admitted { .. }
    ));
    // An empty reference uses a slot (Python parity) and stores no request.
    let mut empty = admit_req("33", RequestKind::Post, vec![]);
    empty.user_id = "99".into();
    assert!(matches!(
        admit(&store, &empty, T),
        AdmitResponse::AdmittedEmpty {
            stamp_id: Some(_),
            ..
        }
    ));
    assert_eq!(
        int(&store, "SELECT COUNT(*) FROM requests WHERE id = '33'"),
        0
    );
    // Trusted members record no slot.
    let mut trusted = req("34");
    trusted.trusted = true;
    trusted.user_id = "7".into();
    assert!(matches!(
        admit(&store, &trusted, T),
        AdmitResponse::Admitted { stamp_id: None, .. }
    ));
    // Reopens after the window slides.
    assert!(matches!(
        admit(&store, &req("35"), T + 2000 + 3_600_000),
        AdmitResponse::Admitted { .. }
    ));
}

#[test]
fn gc_is_bounded_and_daily_sweeps_run_once() {
    let store = new_store();
    let old = T - 49 * 60 * MIN;
    for i in 0..60 {
        let mut r = admit_req(
            &format!("old{i:02}"),
            RequestKind::Post,
            vec![page(0, "https://a.com/1")],
        );
        r.created_ms = old;
        r.trusted = true;
        admit(&store, &r, old);
    }
    for i in 0..250 {
        store
            .sql()
            .exec(
                "INSERT INTO rate_stamps(user_id, stamp_ms) VALUES (?, ?)",
                &[SqlValue::Text(format!("u{i}")), SqlValue::Integer(old)],
            )
            .unwrap();
    }
    store
        .sql()
        .exec("INSERT INTO history VALUES ('stale', 0, 'x:0', ?), ('fresh', 0, 'x:1', ?), ('posted', 1, NULL, ?)", &[SqlValue::Integer(T - 25 * 60 * MIN), SqlValue::Integer(T), SqlValue::Integer(old)])
        .unwrap();
    store
        .sql()
        .exec("INSERT INTO budget VALUES ('2026-11-01', 5, 5)", &[])
        .unwrap();
    let mut r = admit_req("new1", RequestKind::Post, vec![]);
    r.trusted = true;
    admit(&store, &r, T);
    assert_eq!(
        int(&store, "SELECT COUNT(*) FROM requests WHERE id LIKE 'old%'"),
        10
    );
    assert_eq!(
        int(
            &store,
            "SELECT COUNT(*) FROM sources WHERE request_id LIKE 'old%'"
        ),
        10
    );
    assert_eq!(int(&store, "SELECT COUNT(*) FROM rate_stamps"), 50);
    assert_eq!(int(&store, "SELECT COUNT(*) FROM history"), 2);
    assert_eq!(
        int(
            &store,
            "SELECT COUNT(*) FROM budget WHERE day = '2026-11-01'"
        ),
        0
    );
    assert_eq!(
        text(&store, "SELECT v FROM meta WHERE k = 'gc_day'"),
        "2026-11-24"
    );
    let mut r = admit_req("new2", RequestKind::Post, vec![]);
    r.trusted = true;
    admit(&store, &r, T);
    assert_eq!(
        int(&store, "SELECT COUNT(*) FROM requests WHERE id LIKE 'old%'"),
        0
    );
    assert_eq!(int(&store, "SELECT COUNT(*) FROM rate_stamps"), 0);
}

fn job_keys(title: &str, company: &str, url: &str, shared: bool) -> (String, Vec<String>) {
    let job = JobPosting::from_dict(
        &json!({"job_title": title, "company_name": company, "job_url": url, "shared_link": shared}),
    );
    (build_job_key(&job), lookup_keys(&job))
}

fn posted(key: &str, seq: u32, line: &str) -> StepDone {
    StepDone {
        seq,
        kind: DoneKind::Posted,
        key: Some(key.into()),
        line: line.into(),
    }
}

#[test]
fn reservations_own_fresh_and_stale() {
    let store = new_store();
    ready_request(&store, "40", json!([{}, {}, {}]), T);
    assert!(matches!(plan(&store, "40", "L", T), PlanResponse::Ok(_)));
    let (key, keys) = job_keys("A", "S", "https://a.com/job", false);
    // First delivery reserves job 0, then crashes before posting.
    assert_eq!(
        reserve(&store, "40", "L", 0, keys.clone(), None, T),
        ReserveResult {
            duplicate: false,
            already: false,
            own: false
        }
    );
    assert_eq!(
        text(
            &store,
            &format!("SELECT owner FROM history WHERE key = '{key}'")
        ),
        "40:0"
    );
    // The redelivery finds its own reservation: not a duplicate, and said to be its own (that
    // delivery may have posted the job).
    assert_eq!(
        reserve(&store, "40", "L", 0, keys.clone(), None, T + MIN),
        ReserveResult {
            duplicate: false,
            already: false,
            own: true
        }
    );
    // Another request sees a fresh foreign reservation as a duplicate (Q13 fixed).
    ready_request(&store, "41", json!([{}]), T);
    assert!(matches!(plan(&store, "41", "M", T), PlanResponse::Ok(_)));
    assert!(reserve(&store, "41", "M", 0, keys.clone(), None, T + 2 * MIN).duplicate);
    // After 15 minutes the reservation is stale: ignored and replaced.
    assert!(!reserve(&store, "41", "M", 0, keys.clone(), None, T + 20 * MIN).duplicate);
    assert_eq!(
        text(
            &store,
            &format!("SELECT owner FROM history WHERE key = '{key}'")
        ),
        "41:0"
    );
    // Committing writes state 1; the next job of request 40 with the same key is a duplicate.
    let r = reserve(
        &store,
        "41",
        "M",
        1,
        vec![],
        Some(posted(&key, 0, "• A @ S → <#1>")),
        T + 20 * MIN,
    );
    assert!(!r.duplicate);
    assert_eq!(
        int(
            &store,
            &format!("SELECT state FROM history WHERE key = '{key}'")
        ),
        1
    );
    // An empty key set is never a duplicate and writes nothing (K6).
    assert!(!reserve(&store, "40", "L", 0, vec![], None, T + 21 * MIN).duplicate);
}

#[test]
fn done_applies_only_at_the_cursor() {
    let store = new_store();
    ready_request(&store, "50", json!([{}, {}, {}]), T);
    plan(&store, "50", "L", T);
    let issue = |seq| StepDone {
        seq,
        kind: DoneKind::Issue,
        key: None,
        line: format!("issue {seq}"),
    };
    let ok = |done| StepRequest {
        rid: "50".into(),
        lease_id: "L".into(),
        done: Some(done),
        ..StepRequest::default()
    };
    assert_eq!(step(&store, &ok(issue(0)), T), StepResponse::ok());
    assert_eq!(
        int(&store, "SELECT cursor FROM requests WHERE id = '50'"),
        1
    );
    // A lower seq is ignored (an earlier delivery applied it).
    step(&store, &ok(issue(0)), T);
    assert_eq!(
        text(&store, "SELECT outcomes FROM requests WHERE id = '50'")
            .lines()
            .count(),
        1
    );
    // A higher seq is a bug: 409.
    assert_eq!(status_of(&store, "step", &ok(issue(5)), T), 409);
    // A reserve below the cursor answers `already`.
    assert!(reserve(&store, "50", "L", 0, vec!["k".into()], None, T).already);
    let outcomes = parse_outcomes(&text(
        &store,
        "SELECT outcomes FROM requests WHERE id = '50'",
    ));
    assert_eq!(
        outcomes,
        [Outcome {
            s: 0,
            p: 0,
            l: "issue 0".into()
        }]
    );
}

#[test]
fn lease_compare_and_set() {
    let store = new_store();
    ready_request(&store, "60", json!([{}, {}]), T);
    // ready → dispatching under lease A.
    assert!(matches!(plan(&store, "60", "A", T), PlanResponse::Ok(_)));
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '60'"),
        "dispatching"
    );
    // B is busy while A's lease lives.
    match plan(&store, "60", "B", T + 1000) {
        PlanResponse::Busy { retry_in_s, .. } => assert_eq!(retry_in_s, 179),
        other => panic!("{other:?}"),
    }
    // A step from B loses; A renews even after expiry.
    let by = |lease: &str| StepRequest {
        rid: "60".into(),
        lease_id: lease.into(),
        flush: true,
        ..StepRequest::default()
    };
    assert_eq!(step(&store, &by("B"), T), StepResponse::LeaseLost);
    assert_eq!(step(&store, &by("A"), T + 10 * MIN), StepResponse::ok());
    // After expiry, B takes over.
    assert!(matches!(
        plan(&store, "60", "B", T + 14 * MIN),
        PlanResponse::Ok(_)
    ));
    assert_eq!(
        step(&store, &by("A"), T + 14 * MIN),
        StepResponse::LeaseLost
    );
    // Close releases the lease; a closed request plans as closed.
    call::<_, OkResponse>(
        &store,
        "close",
        &CloseRequest {
            rid: "60".into(),
            lease_id: "B".into(),
            delivered: true,
        },
        T + 15 * MIN,
    );
    assert!(matches!(
        plan(&store, "60", "C", T + 15 * MIN),
        PlanResponse::Closed
    ));
    assert_eq!(
        text(&store, "SELECT token FROM requests WHERE id = '60'"),
        ""
    );
    assert!(
        store
            .sql()
            .exec("SELECT jobs FROM sources WHERE request_id = '60'", &[])
            .unwrap()
            .rows[0][0]
            == SqlValue::Null
    );
    // A collecting request is not ready and takes no lease.
    admit(
        &store,
        &admit_req("61", RequestKind::Post, vec![page(0, "https://a.com/1")]),
        T,
    );
    assert!(matches!(plan(&store, "61", "A", T), PlanResponse::NotReady));
}

#[test]
fn chunk_crash_detection_gives_poison_seq() {
    let store = new_store();
    ready_request(
        &store,
        "70",
        json!([{"job_title": "poison"}, {"job_title": "next"}]),
        T,
    );
    let poison = |r: PlanResponse| match r {
        PlanResponse::Ok(p) => p.poison_seq,
        other => panic!("{other:?}"),
    };
    assert_eq!(poison(plan(&store, "70", "A", T)), None);
    // Redelivered without a flush at the same cursor: crash 1, then crash 2 → poison.
    assert_eq!(poison(plan(&store, "70", "A", T)), None);
    assert_eq!(poison(plan(&store, "70", "A", T)), Some(0));
    // The poison job is skipped; the cursor moves and the crash count resets.
    step(
        &store,
        &StepRequest {
            rid: "70".into(),
            lease_id: "A".into(),
            done: Some(StepDone {
                seq: 0,
                kind: DoneKind::Issue,
                key: None,
                line: "x".into(),
            }),
            flush: true,
            ..StepRequest::default()
        },
        T,
    );
    assert_eq!(poison(plan(&store, "70", "A", T)), None);
    // A clean continuation (flushed) does not count.
    step(
        &store,
        &StepRequest {
            rid: "70".into(),
            lease_id: "A".into(),
            flush: true,
            ..StepRequest::default()
        },
        T,
    );
    assert_eq!(poison(plan(&store, "70", "A", T)), None);
    assert_eq!(
        int(
            &store,
            "SELECT cursor_crashes FROM requests WHERE id = '70'"
        ),
        0
    );
}

#[test]
fn plan_chunks_cover_the_cursor() {
    let store = new_store();
    admit(
        &store,
        &admit_req(
            "80",
            RequestKind::Post,
            vec![
                page(0, "https://a.com/1"),
                page(1, "https://b.com/1"),
                image(2, "https://c.com/p.png"),
            ],
        ),
        T,
    );
    done(&store, "80", 0, json!([{"n": 0}, {"n": 1}]), T);
    done(&store, "80", 1, json!([]), T);
    done_with(
        &store,
        "80",
        2,
        json!([{"n": 2}, {"n": 3}, {"n": 4}]),
        2,
        4,
        T,
    );
    let PlanResponse::Ok(p) = plan(&store, "80", "A", T) else {
        panic!()
    };
    assert_eq!((p.jobs_found, p.jobs_total, p.cursor), (5, 4, 0));
    let parts: Vec<(u32, u32)> = p
        .chunk
        .iter()
        .map(|c| (c.source_idx, c.first_seq))
        .collect();
    assert_eq!(parts, [(0, 0), (2, 2)]);
    assert_eq!(p.sources.len(), 3);
    // After two jobs (and a clean end of the chunk), the next chunk starts at source 2.
    for seq in 0..2 {
        step(
            &store,
            &StepRequest {
                rid: "80".into(),
                lease_id: "A".into(),
                done: Some(StepDone {
                    seq,
                    kind: DoneKind::Issue,
                    key: None,
                    line: "i".into(),
                }),
                flush: seq == 1,
                ..StepRequest::default()
            },
            T,
        );
    }
    let PlanResponse::Ok(p) = plan(&store, "80", "A", T) else {
        panic!()
    };
    assert_eq!(p.cursor, 2);
    assert!(!p.died_at_cursor);
    assert_eq!(
        p.chunk.iter().map(|c| c.source_idx).collect::<Vec<_>>(),
        [2]
    );
    // give_up deletes the reservation at the cursor, appends one line, jumps to the end.
    reserve(&store, "80", "A", 2, vec!["kk".into()], None, T);
    step(
        &store,
        &StepRequest {
            rid: "80".into(),
            lease_id: "A".into(),
            give_up: Some(GiveUp {
                line: "gave up".into(),
            }),
            ..StepRequest::default()
        },
        T,
    );
    step(
        &store,
        &StepRequest {
            rid: "80".into(),
            lease_id: "A".into(),
            give_up: Some(GiveUp {
                line: "gave up".into(),
            }),
            ..StepRequest::default()
        },
        T,
    );
    assert_eq!(
        int(&store, "SELECT cursor FROM requests WHERE id = '80'"),
        4
    );
    assert_eq!(
        int(&store, "SELECT COUNT(*) FROM history WHERE key = 'kk'"),
        0
    );
    assert_eq!(
        text(&store, "SELECT outcomes FROM requests WHERE id = '80'")
            .matches("gave up")
            .count(),
        1
    );
}

#[test]
fn preview_plan_returns_the_first_100_jobs() {
    let store = new_store();
    admit(
        &store,
        &admit_req(
            "90",
            RequestKind::Preview,
            vec![
                page(0, "https://a.com/1"),
                page(1, "https://b.com/1"),
                page(2, "https://c.com/1"),
            ],
        ),
        T,
    );
    let many = |n: usize| Value::Array((0..n).map(|i| json!({"n": i})).collect());
    done(&store, "90", 0, many(50), T);
    done(&store, "90", 1, many(50), T);
    done_with(&store, "90", 2, many(30), 2, 1000, T);
    let PlanResponse::Ok(p) = plan(&store, "90", "A", T) else {
        panic!()
    };
    assert_eq!(p.jobs_found, 130);
    assert_eq!(
        p.chunk.iter().map(|c| c.source_idx).collect::<Vec<_>>(),
        [0, 1]
    );
}

#[test]
fn dlq_gives_one_more_try_then_closes() {
    let store = new_store();
    ready_request(&store, "95", json!([{}]), T);
    plan(&store, "95", "A", T);
    let dlq = |lease: Option<&str>| -> DlqResponse {
        call(
            &store,
            "dlq",
            &DlqRequest {
                rid: "95".into(),
                t: "finalize".into(),
                lease: lease.map(str::to_string),
                own_id: None,
                stage: None,
                jobs_max: 100,
            },
            T,
        )
    };
    let first = dlq(Some("A"));
    assert_eq!((first.action.as_str(), first.gave_up), ("finalize", false));
    // The lease was released: a new finalize can plan at once.
    assert!(matches!(plan(&store, "95", "B", T), PlanResponse::Ok(_)));
    let second = dlq(Some("B"));
    assert_eq!((second.action.as_str(), second.gave_up), ("none", true));
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '95'"),
        "closed"
    );
    let timer: DlqResponse = call(
        &store,
        "dlq",
        &DlqRequest {
            rid: "95".into(),
            t: "timer".into(),
            lease: None,
            own_id: None,
            stage: None,
            jobs_max: 100,
        },
        T,
    );
    assert_eq!(timer.action, "none");
}

/// Simulates `is_posted` + `mark_posted` of one job through a fresh request's reserve/commit.
fn post_job(
    store: &Store<Sqlite>,
    rid: &str,
    title: &str,
    company: &str,
    url: &str,
    shared: bool,
    now: i64,
) -> bool {
    ready_request(store, rid, json!([{}]), now);
    plan(store, rid, "L", now);
    let (key, keys) = job_keys(title, company, url, shared);
    let r = reserve(store, rid, "L", 0, keys, None, now);
    if r.duplicate {
        return false;
    }
    step(
        store,
        &StepRequest {
            rid: rid.into(),
            lease_id: "L".into(),
            done: Some(posted(&key, 0, "x")),
            flush: true,
            ..StepRequest::default()
        },
        now,
    );
    true
}

fn import(store: &Store<Sqlite>, text_in: &str) -> ImportResult {
    let reply = handle(
        store,
        &StoreHttpRequest {
            method: HttpMethod::Post,
            route: "history_import".into(),
            query: vec![],
            body: text_in.as_bytes().to_vec(),
        },
        T,
    );
    assert_eq!(reply.status, 200);
    serde_json::from_slice(&reply.body).unwrap()
}

#[test]
fn history_three_jobs_from_one_image() {
    // HIS-07: three shared jobs on one poster are not duplicates; three S2 lines are written.
    let store = new_store();
    let poster = "https://cdn.example.com/poster.png";
    for (i, title) in ["Concept Artist", "Gameplay Programmer", "Level Designer"]
        .iter()
        .enumerate()
    {
        assert!(post_job(
            &store,
            &format!("h{i}"),
            title,
            "Pixel Forge",
            poster,
            true,
            T
        ));
    }
    let (_, body) = get(&store, "history_export", &[], T);
    let mut lines: Vec<String> = String::from_utf8(body)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    lines.sort();
    assert_eq!(
        lines,
        [
            "https://cdn.example.com/poster.png|pixel forge|concept artist",
            "https://cdn.example.com/poster.png|pixel forge|gameplay programmer",
            "https://cdn.example.com/poster.png|pixel forge|level designer",
        ]
    );
}

#[test]
fn history_legacy_lines_and_new_keys() {
    let store = new_store();
    // HIS-08: an L1 line blocks the same URL as a non-shared job.
    import(&store, "https://jobs.example.com/env\n");
    assert!(!post_job(
        &store,
        "a1",
        "Environment Artist",
        "Voxel Labs",
        "https://JOBS.example.com/env/#apply",
        false,
        T
    ));
    assert!(post_job(
        &store,
        "a2",
        "Environment Artist",
        "Voxel Labs",
        "https://jobs.example.com/other",
        false,
        T
    ));
    // HIS-09: a careers line does not block shared-link jobs listed on it.
    import(&store, "https://studio.com/careers\n");
    assert!(post_job(
        &store,
        "a3",
        "Animator",
        "Voxel Labs",
        "https://studio.com/careers",
        true,
        T
    ));
    assert!(post_job(
        &store,
        "a4",
        "Rigger",
        "Voxel Labs",
        "https://studio.com/careers",
        true,
        T
    ));
    assert!(!post_job(
        &store,
        "a5",
        "Anything",
        "Else",
        "https://studio.com/careers",
        false,
        T
    ));
    // HIS-10: re-posting a single job URL is caught despite new wording.
    assert!(post_job(
        &store,
        "a6",
        "Senior Artist",
        "Studio",
        "https://studio.com/jobs/7",
        false,
        T
    ));
    assert!(!post_job(
        &store,
        "a7",
        "Sr. Artist (reworded)",
        "Studio Inc",
        "https://studio.com/jobs/7/",
        false,
        T
    ));
    // HIS-11: only the new key is written, once.
    assert!(post_job(
        &store,
        "a8",
        "Env",
        "V",
        "https://Jobs.example.com/Env/?utm_medium=social",
        false,
        T
    ));
    assert!(!post_job(
        &store,
        "a9",
        "Env",
        "V",
        "https://Jobs.example.com/Env/?utm_medium=social",
        false,
        T
    ));
    assert_eq!(
        int(
            &store,
            "SELECT COUNT(*) FROM history WHERE key = 'https://jobs.example.com/Env'"
        ),
        1
    );
    assert_eq!(int(&store, "SELECT COUNT(*) FROM history WHERE key = 'https://jobs.example.com/env/?utm_medium=social'"), 0);
    // HIS-12: tracking variants are duplicates.
    assert!(post_job(
        &store,
        "b1",
        "J",
        "C",
        "https://www.studio.com/jobs/12?gclid=abc",
        false,
        T
    ));
    assert!(!post_job(
        &store,
        "b2",
        "J",
        "C",
        "http://studio.com/jobs/12/#details",
        false,
        T
    ));
}

#[test]
fn history_import_fixture_and_semantics() {
    // Every historical line shape (S1, S2, S2', L1, L2, L3), verbatim, set semantics.
    let store = new_store();
    let sample = std::fs::read_to_string(format!(
        "{}/tests/fixtures/posted_jobs.sample.log",
        env!("CARGO_MANIFEST_DIR")
    ))
    .unwrap();
    let r = import(&store, &sample);
    assert_eq!((r.received, r.unique, r.upserted), (10, 9, 9));
    assert_eq!(
        int(
            &store,
            "SELECT COUNT(*) FROM history WHERE key = 'https://jobs.example.com/padded'"
        ),
        1
    );
    // Re-running is an idempotent upsert.
    assert_eq!(import(&store, &sample).upserted, 0);
    // L1 matches through the legacy key; S1 through the new key; L2 never matches.
    assert!(!post_job(
        &store,
        "c1",
        "X",
        "Y",
        "https://studio.example.com/careers/old-role/",
        false,
        T
    ));
    assert!(!post_job(
        &store,
        "c2",
        "X",
        "Y",
        "https://jobs.example.com/Env#x",
        false,
        T
    ));
    assert!(!post_job(
        &store,
        "c3",
        "Environment Artist",
        "Voxel Labs",
        "",
        false,
        T + 1
    ));
    // Shared-link job on a careers page listed as L1: not blocked (TEST-CLI-29).
    assert!(post_job(
        &store,
        "c4",
        "Animator",
        "Studio",
        "https://www.studio.example.com/careers",
        true,
        T
    ));
    // CRLF and CR line endings; more than 200 lines is refused (m7).
    let r = import(&store, "a\r\nb\rc\n\n");
    assert_eq!((r.received, r.unique), (3, 3));
    let big: String = (0..201).map(|i| format!("k{i}\n")).collect();
    assert_eq!(
        handle(
            &store,
            &StoreHttpRequest {
                method: HttpMethod::Post,
                route: "history_import".into(),
                query: vec![],
                body: big.into_bytes()
            },
            T
        )
        .status,
        400
    );
    // Count, export, delete.
    let (_, body) = get(&store, "history_count", &[], T);
    let count: HistoryCount = serde_json::from_slice(&body).unwrap();
    assert!(count.posted >= 12);
    let deleted: Deleted = call(
        &store,
        "history_delete",
        &HistoryDelete { key: "a".into() },
        T,
    );
    assert!(deleted.deleted);
    let again: Deleted = call(
        &store,
        "history_delete",
        &HistoryDelete { key: "a".into() },
        T,
    );
    assert!(!again.deleted);
}

#[test]
fn import_upserts_over_a_live_reservation() {
    // P13: a reservation (state 0) becomes posted (state 1) when the same key is imported.
    let store = new_store();
    ready_request(&store, "d1", json!([{}]), T);
    plan(&store, "d1", "L", T);
    let (key, keys) = job_keys("A", "B", "https://x.com/job", false);
    reserve(&store, "d1", "L", 0, keys, None, T);
    assert_eq!(
        int(
            &store,
            &format!("SELECT state FROM history WHERE key = '{key}'")
        ),
        0
    );
    import(&store, &format!("{key}\n"));
    assert_eq!(
        int(
            &store,
            &format!("SELECT state FROM history WHERE key = '{key}'")
        ),
        1
    );
    assert!(
        store
            .sql()
            .exec(
                &format!("SELECT owner FROM history WHERE key = '{key}'"),
                &[]
            )
            .unwrap()
            .rows[0][0]
            == SqlValue::Null
    );
}

#[test]
fn history_is_global_across_guilds() {
    // Q22 kept: a job posted from one guild is a duplicate in another.
    let store = new_store();
    assert!(post_job(
        &store,
        "g1",
        "A",
        "B",
        "https://x.com/global",
        false,
        T
    ));
    let mut other = admit_req("g2", RequestKind::Post, vec![page(0, "https://a.com/1")]);
    other.guild_id = "999".into();
    admit(&store, &other, T);
    done(&store, "g2", 0, json!([{}]), T);
    plan(&store, "g2", "L", T);
    let (_, keys) = job_keys("A", "B", "https://x.com/global", false);
    assert!(reserve(&store, "g2", "L", 0, keys, None, T).duplicate);
}

#[test]
fn reopening_with_a_newer_version_warns() {
    let path = std::env::temp_dir().join(format!("lacommu-store-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let (store, _) =
            Store::open(Sqlite::new(rusqlite::Connection::open(&path).unwrap())).unwrap();
        store
            .sql()
            .exec("UPDATE meta SET v = '4' WHERE k = 'schema_version'", &[])
            .unwrap();
    }
    let (store, warnings) =
        Store::open(Sqlite::new(rusqlite::Connection::open(&path).unwrap())).unwrap();
    assert_eq!(
        warnings,
        ["⚠️ Store schema v4 is newer than this code (v3)"]
    );
    // It still works.
    assert!(matches!(
        admit(&store, &admit_req("s1", RequestKind::Post, vec![]), T),
        AdmitResponse::AdmittedEmpty { .. }
    ));
    drop(store);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn request_counts_channels_and_probe_view() {
    let store = new_store();
    ready_request(&store, "r1", json!([{"job_title": "A"}]), T);
    admit(
        &store,
        &admit_req("r2", RequestKind::Post, vec![page(0, "https://a.com/1")]),
        T,
    );
    let (_, body) = get(&store, "requests", &[], T);
    let counts: RequestCounts = serde_json::from_slice(&body).unwrap();
    assert_eq!(
        (
            counts.collecting,
            counts.ready,
            counts.dispatching,
            counts.closed_24h
        ),
        (1, 1, 0, 0)
    );
    call::<_, OkResponse>(
        &store,
        "channel_put",
        &ChannelPut {
            guild_id: "123".into(),
            team: "art".into(),
            channel_id: "1".into(),
            name: "art-jobs".into(),
        },
        T,
    );
    let (_, body) = get(&store, "channels", &[("guild_id", "123")], T);
    let rows: Vec<ChannelRow> = serde_json::from_slice(&body).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].name.as_str(), rows[0].verified_ms),
        ("art-jobs", T)
    );
    call::<_, OkResponse>(
        &store,
        "channel_delete",
        &ChannelDelete {
            guild_id: "123".into(),
            team: "art".into(),
        },
        T,
    );
    let (_, body) = get(&store, "channels", &[("guild_id", "123")], T);
    assert_eq!(
        serde_json::from_slice::<Vec<ChannelRow>>(&body)
            .unwrap()
            .len(),
        0
    );
    // A probe keeps its page records and jobs for GET /admin/probe/{id}.
    let mut probe = admit_req(
        "probe-1",
        RequestKind::Probe,
        vec![page(0, "https://a.com/1")],
    );
    probe.user_id = String::new();
    let _: AdmitResponse = call(&store, "probe_admit", &probe, T);
    start(&store, "probe-1", 0, Phase::Fetch, T);
    handle(
        &store,
        &StoreHttpRequest {
            method: HttpMethod::Put,
            route: "page".into(),
            query: vec![("rid".into(), "probe-1".into()), ("idx".into(), "0".into())],
            body: br#"{"v":1,"debug":{"kept_tags":3}}"#.to_vec(),
        },
        T,
    );
    done(&store, "probe-1", 0, json!([{"job_title": "P"}]), T);
    call::<_, OkResponse>(
        &store,
        "close",
        &CloseRequest {
            rid: "probe-1".into(),
            lease_id: "x".into(),
            delivered: false,
        },
        T,
    );
    let (status, body) = get(&store, "probe", &[("rid", "probe-1")], T);
    assert_eq!(status, 200);
    let view: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(view["kind"], "probe");
    assert_eq!(view["sources"][0]["jobs"][0]["job_title"], "P");
    assert_eq!(view["pages"][0]["record"]["debug"]["kept_tags"], 3);
    assert_eq!(get(&store, "probe", &[("rid", "nope")], T).0, 404);
    let cpu: OkResponse = call(&store, "cpu_probe", &CpuProbe { iterations: 1000 }, T);
    assert!(cpu.ok);
}

/// `/v1/step` through `handle`, with the rows it wrote.
fn step_rows(store: &Store<Sqlite>, req: &StepRequest, now: i64) -> (StepResponse, u64) {
    let reply = handle(
        store,
        &StoreHttpRequest {
            method: HttpMethod::Post,
            route: "step".into(),
            query: vec![],
            body: serde_json::to_vec(req).unwrap(),
        },
        now,
    );
    assert_eq!(
        reply.status,
        200,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    (
        serde_json::from_slice(&reply.body).unwrap(),
        reply.rows_written,
    )
}

#[test]
fn a_posted_job_writes_three_rows() {
    // Design 2.5 (B1): the reservation, the commit and one write of the request row (lease,
    // outcome and cursor together); the daily guard's `3 × jobs + 2` counts on it.
    let store = new_store();
    ready_request(&store, "300", json!([{}, {}, {}]), T);
    assert!(matches!(plan(&store, "300", "L", T), PlanResponse::Ok(_)));
    let (key0, keys0) = job_keys("A", "S", "https://a.com/0", false);
    let (_, keys1) = job_keys("B", "S", "https://a.com/1", false);
    let by = |done: Option<StepDone>, reserve: Option<StepReserve>, flush: bool| StepRequest {
        rid: "300".into(),
        lease_id: "L".into(),
        done,
        reserve,
        flush,
        ..StepRequest::default()
    };
    // The first job's reservation: the history row and the request row (lease).
    let (_, rows) = step_rows(
        &store,
        &by(
            None,
            Some(StepReserve {
                seq: 0,
                keys: keys0,
            }),
            false,
        ),
        T,
    );
    assert_eq!(rows, 2);
    // Commit job 0 and reserve job 1 in one call: 3 rows.
    let (answer, rows) = step_rows(
        &store,
        &by(
            Some(posted(&key0, 0, "• A @ S → <#1>")),
            Some(StepReserve {
                seq: 1,
                keys: keys1,
            }),
            false,
        ),
        T + 1_000,
    );
    assert!(
        matches!(answer, StepResponse::Ok { reserve: Some(r), .. } if !r.duplicate && !r.already)
    );
    assert_eq!(rows, 3);
    let row = store
        .sql()
        .exec(
            "SELECT cursor, cursor_crashes, lease_until, outcomes FROM requests WHERE id = '300'",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(row[0][0].as_i64(), Some(1));
    assert_eq!(row[0][1].as_i64(), Some(0));
    assert_eq!(row[0][2].as_i64(), Some(T + 1_000 + 180_000));
    assert_eq!(
        parse_outcomes(row[0][3].as_str().unwrap()),
        [Outcome {
            s: 0,
            p: 1,
            l: "• A @ S → <#1>".into()
        }]
    );
    // An issue with a flush and no reservation: the request row only.
    let (_, rows) = step_rows(
        &store,
        &by(
            Some(StepDone {
                seq: 1,
                kind: DoneKind::Issue,
                key: None,
                line: "skipped".into(),
            }),
            None,
            true,
        ),
        T + 2_000,
    );
    assert_eq!(rows, 1);
    assert_eq!(
        int(&store, "SELECT plan_open FROM requests WHERE id = '300'"),
        0
    );
    assert_eq!(
        int(&store, "SELECT cursor FROM requests WHERE id = '300'"),
        2
    );
    // A renewal alone writes one row; a refused seq writes nothing.
    assert_eq!(step_rows(&store, &by(None, None, false), T + 3_000).1, 1);
    let ahead = by(
        None,
        Some(StepReserve {
            seq: 7,
            keys: vec!["k".into()],
        }),
        false,
    );
    let reply = handle(
        &store,
        &StoreHttpRequest {
            method: HttpMethod::Post,
            route: "step".into(),
            query: vec![],
            body: serde_json::to_vec(&ahead).unwrap(),
        },
        T + 4_000,
    );
    assert_eq!((reply.status, reply.rows_written), (409, 0));
    assert_eq!(
        int(&store, "SELECT lease_until FROM requests WHERE id = '300'"),
        T + 3_000 + 180_000
    );
}

#[test]
fn dlq_leaves_a_request_to_the_finalize_that_took_it_over() {
    // A continuation (lease L) dead-lettered after another finalize (A) took the request over:
    // A finishes it, so the dead letter neither counts nor closes. It gets one more try, which
    // waits behind A's lease (A may also be dead, its own letter unmatched).
    let store = new_store();
    ready_request(&store, "310", json!([{}, {}]), T);
    assert!(matches!(plan(&store, "310", "A", T), PlanResponse::Ok(_)));
    let dlq = |lease: Option<&str>, now: i64| -> DlqResponse {
        call(
            &store,
            "dlq",
            &DlqRequest {
                rid: "310".into(),
                t: "finalize".into(),
                lease: lease.map(str::to_string),
                own_id: None,
                stage: None,
                jobs_max: 100,
            },
            now,
        )
    };
    let superseded = dlq(Some("L"), T + 1_000);
    assert_eq!(
        (superseded.action.as_str(), superseded.gave_up),
        ("finalize", false)
    );
    assert_eq!(
        int(
            &store,
            "SELECT dlq_finalizes FROM requests WHERE id = '310'"
        ),
        0
    );
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '310'"),
        "dispatching"
    );
    assert_eq!(
        text(&store, "SELECT lease_id FROM requests WHERE id = '310'"),
        "A"
    );
    // Once A's lease has expired, the same dead letter gets the design's one more try.
    let expired = dlq(Some("L"), T + 4 * MIN);
    assert_eq!(
        (expired.action.as_str(), expired.gave_up),
        ("finalize", false)
    );
    assert_eq!(
        int(
            &store,
            "SELECT dlq_finalizes FROM requests WHERE id = '310'"
        ),
        1
    );
}

#[test]
fn interim_lease_outlasts_the_slowest_interim_delivery() {
    // F9: the interim and the final PATCH are serialized by the lease. The delivery can take
    // 2 × (5 attempts × 10 s + 1 + 3 + 5 + 7 s) = 132 s with timeouts, and longer with bucket
    // waits; a finalize stays busy until the interim is done or the lease covers it all.
    use la_commu_core::discord_http::{ATTEMPT_TIMEOUT_MS, MAX_SLEEP_MS};
    use la_commu_core::flow::timers::INTERIM_BUDGET;
    // Every attempt of the interim's budget: a bucket wait, the attempt's timeout, a sleep.
    let worst = i64::from(INTERIM_BUDGET) * (ATTEMPT_TIMEOUT_MS + 2 * MAX_SLEEP_MS) as i64;
    let store = new_store();
    admit(
        &store,
        &admit_req(
            "320",
            RequestKind::Post,
            vec![page(0, "https://a.com/1"), page(1, "https://b.com/2")],
        ),
        T,
    );
    done(&store, "320", 0, json!([{"job_title": "A"}]), T);
    let at = T + 13 * MIN;
    let interim: TimerResponse = call(
        &store,
        "timer",
        &TimerRequest {
            rid: "320".into(),
            stage: TimerStage::Summary,
            holder: "timer:1".into(),
            jobs_max: 100,
        },
        at,
    );
    assert!(matches!(interim, TimerResponse::Interim { .. }));
    // The last source ends during the interim delivery; its finalize must wait.
    assert!(finalize_of(&done(
        &store,
        "320",
        1,
        json!([{"job_title": "B"}]),
        at + 5_000
    )));
    for later in [61_000, 132_000, worst] {
        assert!(
            matches!(
                plan(&store, "320", "msg-9", at + later),
                PlanResponse::Busy { .. }
            ),
            "plan at +{later} ms"
        );
    }
    // interim_done releases it at once.
    let d: InterimDoneResponse = call(
        &store,
        "interim_done",
        &InterimDone {
            rid: "320".into(),
            holder: "timer:1".into(),
        },
        at + worst + 1_000,
    );
    assert!(d.finalize);
    assert!(matches!(
        plan(&store, "320", "msg-9", at + worst + 1_000),
        PlanResponse::Ok(_)
    ));
}

#[test]
fn ended_sources_hand_back_their_claims_and_the_finalize() {
    // 2.4 (m5, P10): a redelivery after `/source_done` stops at `/source_start` ("ended"); it
    // gets the claims still queued and the finalize there, since it never reaches source_done.
    let store = new_store();
    admit(
        &store,
        &admit_req(
            "330",
            RequestKind::Post,
            vec![
                page(0, "https://a.com/1"),
                page(1, "https://b.com/1"),
                page(2, "https://c.com/1"),
            ],
        ),
        T,
    );
    start(&store, "330", 0, Phase::Fetch, T);
    assert_eq!(claims(&done(&store, "330", 0, json!([]), T)), [2]);
    let again = start(&store, "330", 0, Phase::Parse, T);
    assert_eq!(
        (again.go, again.reason.as_deref(), again.finalize),
        (false, Some("ended"), false)
    );
    assert_eq!(again.claimed.iter().map(|c| c.idx).collect::<Vec<_>>(), [2]);
    assert_eq!(again.claimed[0].url, "https://c.com/1");
    // Once source 2 started, nothing is left to re-send.
    start(&store, "330", 2, Phase::Fetch, T);
    assert!(start(&store, "330", 0, Phase::Parse, T).claimed.is_empty());
    // The last source completes collection: its redelivery re-sends the finalize while no
    // finalize holds a live lease.
    done(&store, "330", 1, json!([{"job_title": "B"}]), T);
    assert!(finalize_of(&done(&store, "330", 2, json!([]), T)));
    let last = start(&store, "330", 2, Phase::Parse, T);
    assert_eq!(
        (last.reason.as_deref(), last.finalize),
        (Some("ended"), true)
    );
    assert!(matches!(
        plan(&store, "330", "msg-1", T),
        PlanResponse::Ok(_)
    ));
    // A finalize took the request: the source's hand-off is done (a lost finalize is the
    // business of its own redelivery, its dead letter and the timers).
    assert!(!start(&store, "330", 2, Phase::Parse, T + 1_000).finalize);
    assert!(!start(&store, "330", 2, Phase::Parse, T + 4 * MIN).finalize);

    // A source abandoned at its deadline hands back the sources that abandon claimed.
    let mut req = admit_req(
        "331",
        RequestKind::Post,
        vec![page(0, "https://a.com/1"), page(1, "https://b.com/1")],
    );
    req.lanes = 1;
    assert_eq!(claimed_idx(&admit(&store, &req, T)), [0]);
    let late = call::<_, SourceStartResponse>(
        &store,
        "source_start",
        &SourceStart {
            rid: "331".into(),
            idx: 0,
            phase: Phase::Fetch,
            max_phase_ms: 60_000,
            lanes: 1,
            jobs_max: 100,
        },
        T + 119 * MIN + 30_000,
    );
    assert_eq!(late.reason.as_deref(), Some("deadline"));
    assert_eq!(late.claimed.iter().map(|c| c.idx).collect::<Vec<_>>(), [1]);
    let redelivered = start(&store, "331", 0, Phase::Fetch, T + 119 * MIN + 31_000);
    assert_eq!(redelivered.reason.as_deref(), Some("ended"));
    assert_eq!(
        redelivered
            .claimed
            .iter()
            .map(|c| c.idx)
            .collect::<Vec<_>>(),
        [1]
    );
}

#[test]
fn a_handover_gives_the_continuation_a_lease_of_its_own() {
    // F6 continuations (design 2.6): the flush step that hands the request over replaces the
    // lease with a fresh id. Once the continuation has planned, the sender's own id is refused,
    // so its redelivery cannot dispatch beside the continuation; the continuation's id passes.
    let store = new_store();
    ready_request(&store, "340", json!([{}, {}, {}]), T);
    assert!(matches!(plan(&store, "340", "m1", T), PlanResponse::Ok(_)));
    let handover = |lease: &str, now: i64| -> StepResponse {
        step(
            &store,
            &StepRequest {
                rid: "340".into(),
                lease_id: lease.into(),
                done: Some(StepDone {
                    seq: 0,
                    kind: DoneKind::Issue,
                    key: None,
                    line: "first".into(),
                }),
                flush: true,
                handover: true,
                ..StepRequest::default()
            },
            now,
        )
    };
    let StepResponse::Ok {
        lease: Some(first), ..
    } = handover("m1", T)
    else {
        panic!("no lease minted")
    };
    assert!(first.starts_with(LEASE_PREFIX), "{first}");
    assert_eq!(
        text(&store, "SELECT lease_id FROM requests WHERE id = '340'"),
        first
    );
    // The continuation plans with its lease, without a crash counted (the chunk was flushed).
    let PlanResponse::Ok(p) = plan(&store, "340", &first, T + 1_000) else {
        panic!()
    };
    assert_eq!((p.cursor, p.poison_seq), (1, None));
    // The sender, delivered again (a lost ack): busy while the continuation's lease lives.
    assert!(matches!(
        plan(&store, "340", "m1", T + 2_000),
        PlanResponse::Busy { .. }
    ));
    assert_eq!(
        step(
            &store,
            &StepRequest {
                rid: "340".into(),
                lease_id: "m1".into(),
                flush: true,
                ..StepRequest::default()
            },
            T + 2_000
        ),
        StepResponse::LeaseLost
    );
    // The next handover mints another id: two continuations never share one.
    let StepResponse::Ok {
        lease: Some(second),
        ..
    } = step(
        &store,
        &StepRequest {
            rid: "340".into(),
            lease_id: first.clone(),
            flush: true,
            handover: true,
            ..StepRequest::default()
        },
        T + 3_000,
    )
    else {
        panic!()
    };
    assert_ne!(first, second);
    // A sender of the first deployed version whose continuation could not be sent takes the
    // lease back with `lease_to` (this code's redelivery does it at `/plan`).
    assert_eq!(
        step(
            &store,
            &StepRequest {
                rid: "340".into(),
                lease_id: second.clone(),
                lease_to: Some(first.clone()),
                ..StepRequest::default()
            },
            T + 4_000
        ),
        StepResponse::Ok {
            reserve: None,
            lease: Some(first.clone()),
            outcomes: None,
            stalls: None
        }
    );
    assert!(matches!(
        plan(&store, "340", &second, T + 5_000),
        PlanResponse::Busy { .. }
    ));
    assert!(matches!(
        plan(&store, "340", &first, T + 5_000),
        PlanResponse::Ok(_)
    ));
    // Ids keep growing across requests (one counter in `meta`).
    ready_request(&store, "341", json!([{}]), T);
    plan(&store, "341", "m9", T);
    let StepResponse::Ok {
        lease: Some(third), ..
    } = step(
        &store,
        &StepRequest {
            rid: "341".into(),
            lease_id: "m9".into(),
            flush: true,
            handover: true,
            ..StepRequest::default()
        },
        T,
    )
    else {
        panic!()
    };
    assert!(third != first && third != second);
}

#[test]
fn a_take_back_is_refused_once_the_continuation_has_started() {
    // F6: a sender whose continuation's send reported an error takes its lease back
    // (`lease_to`). The send may have gone out after all: once the continuation has planned it
    // may be posting, and after its final flush it is sending the summary, so the take-back is
    // refused in both cases; the sender's redelivery then waits behind it.
    let store = new_store();
    let issue = |seq: u32| StepDone {
        seq,
        kind: DoneKind::Issue,
        key: None,
        line: format!("issue {seq}"),
    };
    let hand_over = |rid: &str, lease: &str, done: Option<StepDone>, now: i64| -> String {
        match step(
            &store,
            &StepRequest {
                rid: rid.into(),
                lease_id: lease.into(),
                done,
                flush: true,
                handover: true,
                ..StepRequest::default()
            },
            now,
        ) {
            StepResponse::Ok {
                lease: Some(lease), ..
            } => lease,
            other => panic!("{other:?}"),
        }
    };
    let take_back = |rid: &str, from: &str, to: &str, now: i64| -> StepResponse {
        step(
            &store,
            &StepRequest {
                rid: rid.into(),
                lease_id: from.into(),
                lease_to: Some(to.into()),
                ..StepRequest::default()
            },
            now,
        )
    };
    // Before the continuation plans: the sender takes the lease back, and the continuation
    // waits behind it.
    ready_request(&store, "345", json!([{}, {}, {}]), T);
    plan(&store, "345", "m1", T);
    let cont = hand_over("345", "m1", Some(issue(0)), T);
    assert!(matches!(
        take_back("345", &cont, "m1", T + 10),
        StepResponse::Ok { lease: Some(ref l), .. } if l == "m1"
    ));
    assert!(matches!(
        plan(&store, "345", &cont, T + 20),
        PlanResponse::Busy { .. }
    ));
    // Once the continuation has planned (and reserved a job it may now be posting): refused,
    // and its commit goes through.
    ready_request(&store, "346", json!([{}, {}, {}]), T);
    plan(&store, "346", "m1", T);
    let cont = hand_over("346", "m1", Some(issue(0)), T);
    assert!(matches!(
        plan(&store, "346", &cont, T + 10),
        PlanResponse::Ok(_)
    ));
    reserve(&store, "346", &cont, 1, vec!["k1".into()], None, T + 20);
    assert_eq!(
        take_back("346", &cont, "m1", T + 30),
        StepResponse::LeaseLost
    );
    assert_eq!(
        text(&store, "SELECT lease_id FROM requests WHERE id = '346'"),
        cont
    );
    reserve(
        &store,
        "346",
        &cont,
        2,
        vec!["k2".into()],
        Some(posted("k1", 1, "• one")),
        T + 40,
    );
    assert!(matches!(
        plan(&store, "346", "m1", T + 15_000),
        PlanResponse::Busy { .. }
    ));
    // After the continuation's final flush (cursor at the end, summary on its way): refused.
    let StepResponse::Ok {
        outcomes: Some(_), ..
    } = step(
        &store,
        &StepRequest {
            rid: "346".into(),
            lease_id: cont.clone(),
            done: Some(posted("k2", 2, "• two")),
            flush: true,
            outcomes: true,
            ..StepRequest::default()
        },
        T + 50,
    )
    else {
        panic!("no final step")
    };
    assert_eq!(
        take_back("346", &cont, "m1", T + 60),
        StepResponse::LeaseLost
    );
    let closed: OkResponse = call(
        &store,
        "close",
        &CloseRequest {
            rid: "346".into(),
            lease_id: cont.clone(),
            delivered: true,
        },
        T + 70,
    );
    assert!(closed.ok);
}

#[test]
fn a_sender_takes_its_lease_back_while_its_continuation_has_not_started() {
    // F6: the handover step applied, but its answer was lost, or the invocation died before
    // the continuation's send, or the send failed: the continuation may not exist, and its
    // minted lease would hold the request for 180 s. The sender's redelivery (same message id,
    // so the same lease id) takes the lease back at `/plan` while that continuation has not
    // started; a continuation that did go out then waits behind it.
    let store = new_store();
    let hand_over = |rid: &str, lease: &str, now: i64| -> String {
        match step(
            &store,
            &StepRequest {
                rid: rid.into(),
                lease_id: lease.into(),
                done: Some(StepDone {
                    seq: 0,
                    kind: DoneKind::Issue,
                    key: None,
                    line: "first".into(),
                }),
                flush: true,
                handover: true,
                ..StepRequest::default()
            },
            now,
        ) {
            StepResponse::Ok {
                lease: Some(lease), ..
            } => lease,
            other => panic!("{other:?}"),
        }
    };
    ready_request(&store, "347", json!([{}, {}, {}]), T);
    plan(&store, "347", "m1", T);
    let cont = hand_over("347", "m1", T);
    // Another finalize (a busy copy) is not the previous holder: it waits.
    assert!(matches!(
        plan(&store, "347", "copy-1", T + 1_000),
        PlanResponse::Busy { .. }
    ));
    // The sender's redelivery resumes at once, without a crash counted (the chunk was flushed).
    let PlanResponse::Ok(p) = plan(&store, "347", "m1", T + 15_000) else {
        panic!("the sender did not take its lease back")
    };
    assert_eq!((p.cursor, p.poison_seq), (1, None));
    assert_eq!(
        int(
            &store,
            "SELECT cursor_crashes FROM requests WHERE id = '347'"
        ),
        0
    );
    assert_eq!(
        text(
            &store,
            "SELECT COALESCE(lease_prev, '') FROM requests WHERE id = '347'"
        ),
        ""
    );
    // The continuation, sent after all, waits behind it.
    assert!(matches!(
        plan(&store, "347", &cont, T + 16_000),
        PlanResponse::Busy { .. }
    ));
    // After the continuation's final flush the sender waits too: the summary is on its way.
    ready_request(&store, "348", json!([{}, {}]), T);
    plan(&store, "348", "m1", T);
    let cont = hand_over("348", "m1", T);
    assert!(matches!(
        plan(&store, "348", &cont, T + 10),
        PlanResponse::Ok(_)
    ));
    let StepResponse::Ok { .. } = step(
        &store,
        &StepRequest {
            rid: "348".into(),
            lease_id: cont.clone(),
            done: Some(StepDone {
                seq: 1,
                kind: DoneKind::Issue,
                key: None,
                line: "second".into(),
            }),
            flush: true,
            outcomes: true,
            ..StepRequest::default()
        },
        T + 20,
    ) else {
        panic!()
    };
    assert!(matches!(
        plan(&store, "348", "m1", T + 15_000),
        PlanResponse::Busy { .. }
    ));
    // A handover recorded by the first deployed version names no previous holder: the sender
    // waits for the minted lease to expire, as it did then.
    ready_request(&store, "349", json!([{}, {}, {}]), T);
    plan(&store, "349", "m1", T);
    hand_over("349", "m1", T);
    store
        .sql()
        .exec(
            "UPDATE requests SET lease_prev = NULL WHERE id = '349'",
            &[],
        )
        .unwrap();
    assert!(matches!(
        plan(&store, "349", "m1", T + 15_000),
        PlanResponse::Busy { .. }
    ));
    assert!(matches!(
        plan(&store, "349", "m1", T + LEASE_MS + 1),
        PlanResponse::Ok(_)
    ));
    // The sender dead-lettered after the handover: the DLQ treats it as the holder, releases
    // the minted lease and counts it; the retry (or the continuation, if it exists) plans.
    ready_request(&store, "350a", json!([{}, {}, {}]), T);
    plan(&store, "350a", "m1", T);
    let cont = hand_over("350a", "m1", T);
    let dead: DlqResponse = call(
        &store,
        "dlq",
        &DlqRequest {
            rid: "350a".into(),
            t: "finalize".into(),
            lease: None,
            own_id: Some("m1".into()),
            stage: None,
            jobs_max: 100,
        },
        T + 60_000,
    );
    assert_eq!(dead.action, "finalize");
    assert!(matches!(
        plan(&store, "350a", &cont, T + 61_000),
        PlanResponse::Ok(_)
    ));
}

#[test]
fn the_final_step_answers_every_recorded_outcome() {
    // F6 step 6: the summary comes from the Store's outcome lines, read by the final step, not
    // from the copy in the plan.
    let store = new_store();
    ready_request(&store, "350", json!([{}, {}]), T);
    let PlanResponse::Ok(p) = plan(&store, "350", "A", T) else {
        panic!()
    };
    assert_eq!(p.outcomes, "");
    let issue = |seq: u32| StepDone {
        seq,
        kind: DoneKind::Issue,
        key: None,
        line: format!("issue {seq}"),
    };
    step(
        &store,
        &StepRequest {
            rid: "350".into(),
            lease_id: "A".into(),
            done: Some(issue(0)),
            ..StepRequest::default()
        },
        T,
    );
    let StepResponse::Ok {
        outcomes: Some(lines),
        ..
    } = step(
        &store,
        &StepRequest {
            rid: "350".into(),
            lease_id: "A".into(),
            done: Some(issue(1)),
            flush: true,
            outcomes: true,
            ..StepRequest::default()
        },
        T,
    )
    else {
        panic!("no outcomes")
    };
    assert_eq!(
        parse_outcomes(&lines)
            .into_iter()
            .map(|o| o.l)
            .collect::<Vec<_>>(),
        ["issue 0", "issue 1"]
    );
    // Without the flag, the answer stays small.
    assert_eq!(
        step(
            &store,
            &StepRequest {
                rid: "350".into(),
                lease_id: "A".into(),
                ..StepRequest::default()
            },
            T
        ),
        StepResponse::ok()
    );
}

#[test]
fn a_route_that_fails_part_way_keeps_none_of_its_writes() {
    // Design 2.1: every route is one transaction. An SQL error in the middle of /source_done,
    // after the source was marked done and before it was counted, rolls the whole route back:
    // the retried call then records the source once and collection completes.
    let store = new_store();
    admit(
        &store,
        &admit_req(
            "360",
            RequestKind::Post,
            vec![page(0, "https://a.com/1"), page(1, "https://b.com/1")],
        ),
        T,
    );
    start(&store, "360", 0, Phase::Fetch, T);
    start(&store, "360", 1, Phase::Fetch, T);
    let rows_est = int(&store, "SELECT rows_est FROM budget");
    let body = json!({"rid": "360", "idx": 0, "issues": [], "retryable": false, "job_count": 1, "jobs": [{"job_title": "A"}]});
    store
        .sql()
        .fail_next("SET sources_ended = sources_ended + 1");
    let reply = handle(
        &store,
        &StoreHttpRequest {
            method: HttpMethod::Post,
            route: "source_done".into(),
            query: vec![],
            body: serde_json::to_vec(&body).unwrap(),
        },
        T,
    );
    assert_eq!((reply.status, reply.rollback), (500, true));
    assert_eq!(
        text(
            &store,
            "SELECT status FROM sources WHERE request_id = '360' AND idx = 0"
        ),
        "active"
    );
    assert_eq!(
        int(
            &store,
            "SELECT sources_ended FROM requests WHERE id = '360'"
        ),
        0
    );
    assert_eq!(int(&store, "SELECT rows_est FROM budget"), rows_est);
    // The retry records the source once; the last one completes collection.
    assert!(matches!(
        call::<_, SourceDoneResponse>(&store, "source_done", &body, T),
        SourceDoneResponse::Recorded { .. }
    ));
    assert!(finalize_of(&done(
        &store,
        "360",
        1,
        json!([{"job_title": "B"}]),
        T
    )));
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '360'"),
        "ready"
    );
    // A refused request (409) is rolled back too; a successful route is not.
    plan(&store, "360", "L", T);
    let ahead = handle(
        &store,
        &StoreHttpRequest {
            method: HttpMethod::Post,
            route: "step".into(),
            query: vec![],
            body: serde_json::to_vec(&StepRequest {
                rid: "360".into(),
                lease_id: "L".into(),
                reserve: Some(StepReserve {
                    seq: 9,
                    keys: vec!["k".into()],
                }),
                ..StepRequest::default()
            })
            .unwrap(),
        },
        T,
    );
    assert_eq!((ahead.status, ahead.rollback), (409, true));
    assert!(
        !handle(
            &store,
            &StoreHttpRequest {
                method: HttpMethod::Get,
                route: "history_count".into(),
                query: vec![],
                body: vec![],
            },
            T
        )
        .rollback
    );
}

#[test]
fn an_undone_admission_releases_the_stamp_recorded_with_it() {
    // F3: an admission whose `/admit` answer was lost is undone without its stamp id; the
    // stamp recorded with the request is released, with the rows and the budget share.
    let store = new_store();
    admit(
        &store,
        &admit_req("370", RequestKind::Post, vec![page(0, "https://a.com/1")]),
        T,
    );
    assert_eq!(int(&store, "SELECT COUNT(*) FROM rate_stamps"), 1);
    let undone: AbortResponse = call(
        &store,
        "abort_admission",
        &AbortAdmission {
            id: "370".into(),
            stamp_id: None,
            ..AbortAdmission::default()
        },
        T,
    );
    assert_eq!(
        undone,
        AbortResponse {
            ok: true,
            kept: false
        }
    );
    assert_eq!(int(&store, "SELECT COUNT(*) FROM rate_stamps"), 0);
    assert_eq!(int(&store, "SELECT COUNT(*) FROM requests"), 0);
    assert_eq!(int(&store, "SELECT COUNT(*) FROM sources"), 0);
    assert_eq!(int(&store, "SELECT sources FROM budget"), 0);
    // Unknown request, no stamp: nothing to do.
    let none: AbortResponse = call(
        &store,
        "abort_admission",
        &AbortAdmission {
            id: "nope".into(),
            stamp_id: None,
            ..AbortAdmission::default()
        },
        T,
    );
    assert!(none.ok && !none.kept);
    // A request that finished collecting but dispatched nothing is undone too.
    ready_request(&store, "371", json!([{}]), T);
    let undone: AbortResponse = call(
        &store,
        "abort_admission",
        &AbortAdmission {
            id: "371".into(),
            stamp_id: None,
            ..AbortAdmission::default()
        },
        T,
    );
    assert!(undone.ok && !undone.kept);
    assert_eq!(int(&store, "SELECT COUNT(*) FROM requests"), 0);
    assert_eq!(int(&store, "SELECT COUNT(*) FROM rate_stamps"), 0);
    assert_eq!(int(&store, "SELECT SUM(sources) FROM budget"), 0);
    // Its queued finalize and timers find nothing.
    assert!(matches!(
        plan(&store, "371", "msg-1", T),
        PlanResponse::Closed
    ));
    let timer: TimerResponse = call(
        &store,
        "timer",
        &TimerRequest {
            rid: "371".into(),
            stage: TimerStage::Summary,
            holder: "timer:t1".into(),
            jobs_max: 100,
        },
        T + 13 * MIN,
    );
    assert_eq!(timer, TimerResponse::None);
    // A request that started dispatching is kept, with its stamp: it runs to its summary.
    ready_request(&store, "372", json!([{}]), T);
    plan(&store, "372", "msg-2", T);
    let kept: AbortResponse = call(
        &store,
        "abort_admission",
        &AbortAdmission {
            id: "372".into(),
            stamp_id: None,
            ..AbortAdmission::default()
        },
        T,
    );
    assert_eq!(
        kept,
        AbortResponse {
            ok: true,
            kept: true
        }
    );
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '372'"),
        "dispatching"
    );
    assert_eq!(int(&store, "SELECT COUNT(*) FROM rate_stamps"), 1);
}

#[test]
fn a_retried_undo_leaves_a_reused_stamp_id_alone() {
    // F3: an undo whose answer was lost is retried. SQLite gives the id of a deleted stamp to
    // the next stamp, so the stamp id alone may name another user's stamp by then: a stamp goes
    // only with its request, or with its user and time.
    let store = new_store();
    let admitted = |id: &str, user: &str, sources: Vec<SourceSpec>, now: i64| {
        let mut req = admit_req(id, RequestKind::Post, sources);
        req.user_id = user.into();
        admit(&store, &req, now)
    };
    let stamp_of = |r: &AdmitResponse| match r {
        AdmitResponse::Admitted { stamp_id, .. }
        | AdmitResponse::AdmittedEmpty { stamp_id, .. } => stamp_id.unwrap(),
        other => panic!("{other:?}"),
    };
    let stamps = |user: &str| {
        int(
            &store,
            &format!("SELECT COUNT(*) FROM rate_stamps WHERE user_id = '{user}'"),
        )
    };
    let undo = |req: AbortAdmission, now: i64| -> AbortResponse {
        call(&store, "abort_admission", &req, now)
    };
    let a = stamp_of(&admitted("901", "42", vec![page(0, "https://a.com/1")], T));
    let first = AbortAdmission {
        id: "901".into(),
        ..AbortAdmission::default()
    };
    // The first attempt applies; its answer is lost.
    assert!(!undo(first.clone(), T + 100).kept);
    assert_eq!(stamps("42"), 0);
    // Another user is admitted before the retry and gets the same stamp id.
    let b = stamp_of(&admitted(
        "902",
        "43",
        vec![page(0, "https://b.com/1")],
        T + 300,
    ));
    assert_eq!(b, a, "SQLite reused the id");
    // The retry finds no request and deletes nothing, even when it names the stamp id (as the
    // first deployed version's undo did): without its owner the id is not enough.
    assert!(!undo(first, T + 600).kept);
    assert!(
        !undo(
            AbortAdmission {
                id: "901".into(),
                stamp_id: Some(a),
                ..AbortAdmission::default()
            },
            T + 700
        )
        .kept
    );
    assert_eq!(stamps("43"), 1);
    // While a request exists, its own stamp goes with it, whatever id the undo names.
    let c = stamp_of(&admitted(
        "903",
        "44",
        vec![page(0, "https://c.com/1")],
        T + 800,
    ));
    undo(
        AbortAdmission {
            id: "903".into(),
            stamp_id: Some(b),
            ..AbortAdmission::default()
        },
        T + 900,
    );
    assert_eq!((stamps("43"), stamps("44")), (1, 0));
    assert_eq!(
        int(
            &store,
            &format!("SELECT COUNT(*) FROM rate_stamps WHERE id = {c}")
        ),
        0
    );
    // An admission without a request: its stamp goes with its user and time...
    let empty = admitted("904", "45", vec![], T + 1_000);
    let AdmitResponse::AdmittedEmpty {
        stamp_id: Some(d),
        stamp_ms: Some(d_ms),
    } = empty
    else {
        panic!("{empty:?}")
    };
    assert_eq!(d_ms, T + 1_000);
    let lone = AbortAdmission {
        id: "904".into(),
        stamp_id: Some(d),
        user_id: Some("45".into()),
        stamp_ms: Some(d_ms),
    };
    undo(lone.clone(), T + 1_100);
    assert_eq!(stamps("45"), 0);
    // ...and a retry after the same user's next stamp took the id deletes nothing.
    let again = stamp_of(&admitted("905", "45", vec![], T + 2_000));
    assert_eq!(again, d);
    undo(lone, T + 2_100);
    assert_eq!(stamps("45"), 1);
}

#[test]
fn a_dead_finalize_releases_the_lease_held_under_its_own_id() {
    // F10: a finalize sent without a lease held the lease under its message id. When the dead
    // letter keeps that id, `/v1/dlq` recognises the lease and releases it, so the retried
    // finalize plans at once instead of waiting up to 180 s. Another id releases nothing.
    let store = new_store();
    ready_request(&store, "380", json!([{}]), T);
    assert!(matches!(plan(&store, "380", "m1", T), PlanResponse::Ok(_)));
    let dlq = |own: &str| -> DlqResponse {
        call(
            &store,
            "dlq",
            &DlqRequest {
                rid: "380".into(),
                t: "finalize".into(),
                lease: None,
                own_id: Some(own.into()),
                stage: None,
                jobs_max: 100,
            },
            T + 1_000,
        )
    };
    // A dead letter with a new id: the lease stays until it expires. While it lives, the dead
    // letter may be m1 itself (its id changed) or another finalize: it gets one more try,
    // which is not counted.
    assert_eq!(dlq("dlq-9").action, "finalize");
    assert_eq!(
        text(&store, "SELECT lease_id FROM requests WHERE id = '380'"),
        "m1"
    );
    assert_eq!(
        int(
            &store,
            "SELECT dlq_finalizes FROM requests WHERE id = '380'"
        ),
        0
    );
    assert!(matches!(
        plan(&store, "380", "m2", T + 2_000),
        PlanResponse::Busy { .. }
    ));
    // The same id: released at once, and counted.
    let second = dlq("m1");
    assert_eq!(
        (second.action.as_str(), second.gave_up),
        ("finalize", false)
    );
    assert!(matches!(
        plan(&store, "380", "m2", T + 2_000),
        PlanResponse::Ok(_)
    ));
    let store = new_store();
    ready_request(&store, "381", json!([{}]), T);
    plan(&store, "381", "m1", T);
    let answer: DlqResponse = call(
        &store,
        "dlq",
        &DlqRequest {
            rid: "381".into(),
            t: "finalize".into(),
            lease: None,
            own_id: Some("m1".into()),
            stage: None,
            jobs_max: 100,
        },
        T + 1_000,
    );
    assert_eq!(answer.action, "finalize");
    assert!(matches!(
        plan(&store, "381", "m2", T + 2_000),
        PlanResponse::Ok(_)
    ));
}

#[test]
fn a_lease_less_dead_letter_leaves_a_live_holder_alone() {
    // F10: a dead finalize that carried no lease and does not hold it, while another finalize
    // holds a live lease and dispatches: closing the request would refuse that finalize's
    // commits and lose its summary. The dead letter gets one more try instead, not counted.
    let store = new_store();
    ready_request(&store, "385", json!([{}, {}, {}]), T);
    let dlq = |own: &str, now: i64| -> DlqResponse {
        call(
            &store,
            "dlq",
            &DlqRequest {
                rid: "385".into(),
                t: "finalize".into(),
                lease: None,
                own_id: Some(own.into()),
                stage: None,
                jobs_max: 100,
            },
            now,
        )
    };
    // The original finalize died: its letter (same id) releases its lease and gets the counted
    // retry, which plans and reserves job 0.
    plan(&store, "385", "msg-1", T);
    assert_eq!(dlq("msg-1", T + 60_000).action, "finalize");
    plan(&store, "385", "msg-9", T + 61_000);
    reserve(
        &store,
        "385",
        "msg-9",
        0,
        vec!["k0".into()],
        None,
        T + 62_000,
    );
    // Lease-less letters of other finalizes (busy copies) while msg-9 is live: spared.
    for (n, own) in ["copy-a", "copy-b", "copy-c"].iter().enumerate() {
        let answer = dlq(own, T + 63_000 + n as i64);
        assert_eq!(
            (answer.action.as_str(), answer.gave_up),
            ("finalize", false)
        );
    }
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '385'"),
        "dispatching"
    );
    assert_eq!(
        int(
            &store,
            "SELECT dlq_finalizes FROM requests WHERE id = '385'"
        ),
        1
    );
    // msg-9 posted job 0: its commit goes through, and the spares count from zero again.
    reserve(
        &store,
        "385",
        "msg-9",
        1,
        vec!["k1".into()],
        Some(posted("k0", 0, "• zero")),
        T + 65_000,
    );
    assert_eq!(int(&store, "SELECT state FROM history WHERE key = 'k0'"), 1);
    let again = dlq("copy-d", T + 65_000);
    assert_eq!((again.action.as_str(), again.gave_up), ("finalize", false));
    // Once no live lease remains (msg-9 died too), dead letters count again. The dispatch
    // moved on since the request's counted retry (msg-9 committed job 0), so the first one gets
    // a retry of its own; the next one, with no progress in between, gives the request up.
    assert_eq!(
        int(
            &store,
            "SELECT dlq_finalizes FROM requests WHERE id = '385'"
        ),
        0
    );
    let late = dlq("copy-e", T + 65_000 + LEASE_MS + 1);
    assert_eq!((late.action.as_str(), late.gave_up), ("finalize", false));
    let last = dlq("copy-f", T + 65_000 + LEASE_MS + 2);
    assert_eq!((last.action.as_str(), last.gave_up), ("none", true));
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '385'"),
        "closed"
    );
}

#[test]
fn a_dead_letter_delivered_again_gets_the_same_answer() {
    // F10: the DLQ consumer is retried when the `/v1/dlq` answer is lost (or the retry's send
    // fails). The same dead letter must get the same answer: its promised retry must not turn
    // into a give-up, and a give-up must be answered again so that its ERROR line is logged.
    let store = new_store();
    ready_request(&store, "386", json!([{}, {}]), T);
    plan(&store, "386", "msg-1", T);
    let dlq = |own: &str, now: i64| -> DlqResponse {
        call(
            &store,
            "dlq",
            &DlqRequest {
                rid: "386".into(),
                t: "finalize".into(),
                lease: None,
                own_id: Some(own.into()),
                stage: None,
                jobs_max: 100,
            },
            now,
        )
    };
    let first = dlq("msg-1", T + 60_000);
    assert_eq!((first.action.as_str(), first.gave_up), ("finalize", false));
    // That answer was lost: the same letter again gets the retry again, uncounted.
    let again = dlq("msg-1", T + 75_000);
    assert_eq!((again.action.as_str(), again.gave_up), ("finalize", false));
    assert_eq!(
        int(
            &store,
            "SELECT dlq_finalizes FROM requests WHERE id = '386'"
        ),
        1
    );
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '386'"),
        "dispatching"
    );
    // The retry dies too (no live lease left): the request is given up, and that answer is
    // repeated for the same letter even though the request is closed now.
    let give_up = dlq("msg-7", T + 200_000);
    assert_eq!((give_up.action.as_str(), give_up.gave_up), ("none", true));
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '386'"),
        "closed"
    );
    let repeated = dlq("msg-7", T + 215_000);
    assert_eq!((repeated.action.as_str(), repeated.gave_up), ("none", true));
    // Other letters of the closed request: nothing.
    for own in ["msg-1", "msg-8"] {
        let other = dlq(own, T + 230_000);
        assert_eq!((other.action.as_str(), other.gave_up), ("none", false));
    }
}

/// The `/v1/dlq` answer to a dead finalize that carried `lease` and came with the message id
/// `own`.
fn dead_letter(
    store: &Store<Sqlite>,
    rid: &str,
    lease: Option<&str>,
    own: &str,
    now: i64,
) -> (String, bool) {
    let answer: DlqResponse = call(
        store,
        "dlq",
        &DlqRequest {
            rid: rid.into(),
            t: "finalize".into(),
            lease: lease.map(str::to_string),
            own_id: Some(own.into()),
            stage: None,
            jobs_max: 100,
        },
        now,
    );
    (answer.action, answer.gave_up)
}

fn retry() -> (String, bool) {
    ("finalize".to_string(), false)
}

#[test]
fn a_spared_dead_letter_delivered_again_gets_the_same_answer() {
    // F10: a lease-less dead letter that does not hold the lease while msg-1 holds a live one
    // is spared. The DLQ delivers it again when its answer is lost or its retry's send fails:
    // the same letter gets the same answer, recorded once, and the holder's own letter (a new
    // id) is still spared afterwards.
    let store = new_store();
    ready_request(&store, "387", json!([{}, {}]), T);
    plan(&store, "387", "msg-1", T);
    for n in 0..3 {
        assert_eq!(
            dead_letter(&store, "387", None, "copy-7", T + 1_000 + n),
            retry()
        );
    }
    assert_eq!(
        text(&store, "SELECT dlq_last FROM requests WHERE id = '387'"),
        "spared copy-7"
    );
    assert_eq!(
        dead_letter(&store, "387", None, "msg-1-dlq", T + 10_000),
        retry()
    );
    assert_eq!(
        text(&store, "SELECT dlq_last FROM requests WHERE id = '387'"),
        "spared copy-7\nspared msg-1-dlq"
    );
    assert_eq!(
        int(
            &store,
            "SELECT dlq_finalizes FROM requests WHERE id = '387'"
        ),
        0
    );
}

#[test]
fn a_spared_letter_delivered_again_after_a_counted_one_keeps_its_retry() {
    // F10: copy-1 is spared while msg-1 holds a live lease, but sending its retry fails. Before
    // the DLQ delivers it again, msg-1's lease expires and msg-2's dead letter takes the
    // request's counted retry. copy-1 again must get its retry again, not the give-up.
    let store = new_store();
    ready_request(&store, "388", json!([{}, {}]), T);
    plan(&store, "388", "msg-1", T);
    assert_eq!(
        dead_letter(&store, "388", None, "copy-1", T + 1_000),
        retry()
    );
    let later = T + 1_000 + LEASE_MS;
    assert_eq!(dead_letter(&store, "388", None, "msg-2", later), retry());
    assert_eq!(
        dead_letter(&store, "388", None, "copy-1", later + 15_000),
        retry()
    );
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '388'"),
        "dispatching"
    );
    assert_eq!(
        text(&store, "SELECT dlq_last FROM requests WHERE id = '388'"),
        "spared copy-1\nretry msg-2"
    );
}

/// `/step {done?, flush, handover}` by `lease`: the minted lease of the continuation.
fn hand_over(
    store: &Store<Sqlite>,
    rid: &str,
    lease: &str,
    done: Option<StepDone>,
    now: i64,
) -> String {
    match step(
        store,
        &StepRequest {
            rid: rid.into(),
            lease_id: lease.into(),
            done,
            flush: true,
            handover: true,
            ..StepRequest::default()
        },
        now,
    ) {
        StepResponse::Ok { lease: Some(l), .. } => l,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_dead_continuation_that_handed_over_leaves_the_request_to_its_continuation() {
    // F10 + F6: the request used its counted retry (r1) at job 0. Continuation c1 posts job 0,
    // hands over to c2 and sends it, then dies: its dead letter comes while c2 is queued with
    // the minted lease and has not planned. Counting the letter would spend the request's
    // retry at job 1, or close it under c2 at the next death (its remaining jobs never posted,
    // no summary). The minted lease is released and the letter gets one more try, not
    // counted: c2 or that retry resumes the request.
    let store = new_store();
    ready_request(&store, "392", json!([{}, {}, {}, {}]), T);
    assert!(matches!(plan(&store, "392", "m0", T), PlanResponse::Ok(_)));
    assert_eq!(dead_letter(&store, "392", None, "m0", T + MIN), retry());
    assert!(matches!(
        plan(&store, "392", "r1", T + MIN + 1_000),
        PlanResponse::Ok(_)
    ));
    let c1 = hand_over(&store, "392", "r1", None, T + MIN + 1_200);
    assert!(matches!(
        plan(&store, "392", &c1, T + MIN + 1_300),
        PlanResponse::Ok(_)
    ));
    reserve(
        &store,
        "392",
        &c1,
        0,
        vec!["k0".into()],
        None,
        T + MIN + 1_400,
    );
    let c2 = hand_over(
        &store,
        "392",
        &c1,
        Some(posted("k0", 0, "• zero")),
        T + MIN + 1_500,
    );
    let dead_at = T + 2 * MIN;
    assert_eq!(
        dead_letter(&store, "392", Some(&c1), "msg-c1", dead_at),
        retry()
    );
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '392'"),
        "dispatching"
    );
    // The commit of job 0 started the count of dead finalizes afresh, and the letter that
    // handed over is not counted.
    assert_eq!(
        int(
            &store,
            "SELECT dlq_finalizes FROM requests WHERE id = '392'"
        ),
        0
    );
    assert_eq!(
        int(
            &store,
            "SELECT lease_id IS NULL AND lease_prev IS NULL FROM requests WHERE id = '392'"
        ),
        1
    );
    // The same letter again (its answer lost): the same answer, still nothing counted.
    assert_eq!(
        dead_letter(&store, "392", Some(&c1), "msg-c1", dead_at + 15_000),
        retry()
    );
    assert_eq!(
        int(
            &store,
            "SELECT dlq_finalizes FROM requests WHERE id = '392'"
        ),
        0
    );
    // c2 plans first and finishes the request; the retry waits behind it.
    let PlanResponse::Ok(p) = plan(&store, "392", &c2, dead_at + 16_000) else {
        panic!("c2 must plan")
    };
    assert_eq!(p.cursor, 1);
    assert!(matches!(
        plan(&store, "392", "retry-2", dead_at + 17_000),
        PlanResponse::Busy { .. }
    ));
}

#[test]
fn a_dead_retry_that_handed_over_leaves_the_request_to_its_continuation() {
    // The same with a finalize sent without a lease (the DLQ's retry r1, dispatching under its
    // message id, which the dead letter kept): r1 posted job 0 and handed over, then died.
    let store = new_store();
    ready_request(&store, "393", json!([{}, {}, {}, {}]), T);
    assert!(matches!(plan(&store, "393", "m0", T), PlanResponse::Ok(_)));
    assert_eq!(dead_letter(&store, "393", None, "m0", T + MIN), retry());
    assert!(matches!(
        plan(&store, "393", "r1", T + MIN + 1_000),
        PlanResponse::Ok(_)
    ));
    reserve(
        &store,
        "393",
        "r1",
        0,
        vec!["k0".into()],
        None,
        T + MIN + 1_100,
    );
    let cont = hand_over(
        &store,
        "393",
        "r1",
        Some(posted("k0", 0, "• zero")),
        T + MIN + 1_200,
    );
    assert_eq!(dead_letter(&store, "393", None, "r1", T + 2 * MIN), retry());
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '393'"),
        "dispatching"
    );
    // Started afresh by the commit of job 0; the letter that handed over is not counted.
    assert_eq!(
        int(
            &store,
            "SELECT dlq_finalizes FROM requests WHERE id = '393'"
        ),
        0
    );
    assert!(matches!(
        plan(&store, "393", &cont, T + 2 * MIN + 1_000),
        PlanResponse::Ok(_)
    ));
    // Each answer is recorded with its letter's id, and r1 again gets its retry again.
    assert_eq!(
        text(&store, "SELECT dlq_last FROM requests WHERE id = '393'"),
        "retry m0\nreleased r1"
    );
    assert_eq!(
        dead_letter(&store, "393", None, "r1", T + 2 * MIN + 2_000),
        retry()
    );
    assert_eq!(
        text(&store, "SELECT lease_id FROM requests WHERE id = '393'"),
        cont
    );
}

/// The raw `/v1/dlq` answer to a dead finalize that carried `lease` and came with the message
/// id `own`.
fn dead_letter_answer(
    store: &Store<Sqlite>,
    rid: &str,
    lease: Option<&str>,
    own: &str,
    now: i64,
) -> Value {
    call(
        store,
        "dlq",
        &DlqRequest {
            rid: rid.into(),
            t: "finalize".into(),
            lease: lease.map(str::to_string),
            own_id: Some(own.into()),
            stage: None,
            jobs_max: 100,
        },
        now,
    )
}

#[test]
fn a_dead_holder_with_a_new_id_gets_a_retry_or_a_logged_give_up() {
    // F10: holders that keep dying at one job while their lease is live, and dead letters that
    // come with new message ids (Queues may not keep them). The first holder carried no lease
    // (the finalize sent when the request became ready): its letter cannot be matched, so it
    // gets one more try, not counted, which waits for the lease and takes over. That retry
    // carries a lease minted for it, so its own letter is matched although its id changed: it
    // is counted (the request's retry, under another minted lease), and the next one closes the
    // request (`gave_up`, which the DLQ consumer logs). The answers end, and none is "nothing",
    // which would leave the request dispatching without a message until the 48 h GC.
    let store = new_store();
    ready_request(&store, "394", json!([{}, {}, {}]), T);
    let mut now = T;
    let mut holder = "msg-1".to_string();
    let mut carried: Option<String> = None;
    let mut answers = Vec::new();
    for _ in 0..5 {
        assert!(
            matches!(plan(&store, "394", &holder, now), PlanResponse::Ok(_)),
            "{holder} plans"
        );
        // Its five deliveries die (about a minute); the dead letter comes with a new id while
        // the lease they renewed lives.
        now += 70_000;
        let answer = dead_letter_answer(
            &store,
            "394",
            carried.as_deref(),
            &format!("{holder}-dlq"),
            now,
        );
        answers.push((answer["action"].clone(), answer["gave_up"].clone()));
        let Some(lease) = answer["lease"].as_str() else {
            break;
        };
        assert!(lease.starts_with("retry-"), "{lease}");
        // The retry plans once the lease it waits for is free.
        if text(
            &store,
            "SELECT COALESCE(lease_id, '') FROM requests WHERE id = '394'",
        )
        .is_empty()
        {
            now += 1_000;
        } else {
            now += LEASE_MS;
        }
        holder = lease.to_string();
        carried = Some(lease.to_string());
    }
    assert_eq!(
        answers,
        [
            (json!("finalize"), json!(false)),
            (json!("finalize"), json!(false)),
            (json!("none"), json!(true)),
        ]
    );
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '394'"),
        "closed"
    );
    assert_eq!(
        int(
            &store,
            "SELECT dlq_finalizes FROM requests WHERE id = '394'"
        ),
        1
    );
}

#[test]
fn dead_letters_never_close_a_request_under_a_live_holder() {
    // F10: msg-1 holds a live lease and dispatches. Dead letters of other finalizes keep coming
    // (busy copies, retries), lease-less or carrying a lease that is not the live one: none is
    // counted, however many die at one job, and msg-1's commits go through. Each gets one more
    // try that waits behind msg-1. Once msg-1's lease has expired (msg-1 died), a dead letter
    // is counted again: the retry, then the give-up.
    let store = new_store();
    ready_request(&store, "395", json!([{}, {}, {}]), T);
    plan(&store, "395", "msg-1", T);
    reserve(&store, "395", "msg-1", 0, vec!["k0".into()], None, T + 100);
    for n in 0..6 {
        assert_eq!(
            dead_letter(&store, "395", None, &format!("copy-{n}"), T + 1_000 + n),
            retry()
        );
        assert_eq!(
            dead_letter(
                &store,
                "395",
                Some(&format!("lease-{n}")),
                &format!("leased-{n}"),
                T + 2_000 + n
            ),
            retry()
        );
    }
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '395'"),
        "dispatching"
    );
    assert_eq!(
        int(
            &store,
            "SELECT dlq_finalizes FROM requests WHERE id = '395'"
        ),
        0
    );
    reserve(
        &store,
        "395",
        "msg-1",
        1,
        vec!["k1".into()],
        Some(posted("k0", 0, "• zero")),
        T + 3_000,
    );
    assert_eq!(int(&store, "SELECT state FROM history WHERE key = 'k0'"), 1);
    let late = T + 3_000 + LEASE_MS + 1;
    assert_eq!(dead_letter(&store, "395", None, "copy-8", late), retry());
    assert_eq!(
        int(
            &store,
            "SELECT dlq_finalizes FROM requests WHERE id = '395'"
        ),
        1
    );
    assert_eq!(
        dead_letter(&store, "395", None, "copy-9", late + 1),
        ("none".to_string(), true)
    );
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '395'"),
        "closed"
    );
}

#[test]
fn a_promised_retry_outlasts_the_spared_letters_in_the_record() {
    // F10: m0's dead letter got the request's counted retry, but sending that retry failed, so
    // the DLQ will deliver m0's letter again. Meanwhile h1 dispatches and more letters than
    // `dlq_last` keeps are spared under its live lease. Then h1 dies. m0's letter, delivered
    // again, must still get its retry: the record drops the spared answers before the counted
    // ones, which used to be pushed out and turned the promised retry into a give-up.
    let store = new_store();
    ready_request(&store, "402", json!([{}, {}, {}, {}]), T);
    plan(&store, "402", "m0", T);
    assert_eq!(dead_letter(&store, "402", None, "m0", T + MIN), retry());
    plan(&store, "402", "h1", T + MIN + 1_000);
    reserve(
        &store,
        "402",
        "h1",
        0,
        vec!["k0".into()],
        None,
        T + MIN + 1_100,
    );
    let mut now = T + MIN + 2_000;
    for n in 0..10 {
        assert_eq!(
            dead_letter(&store, "402", None, &format!("copy-{n}"), now),
            retry()
        );
        now += 100;
    }
    let record = text(&store, "SELECT dlq_last FROM requests WHERE id = '402'");
    assert_eq!(record.lines().count(), 9, "{record}");
    assert!(record.starts_with("retry m0\nspared copy-2\n"), "{record}");
    assert!(record.ends_with("spared copy-9"), "{record}");
    // h1 died; its lease expired. m0's letter again.
    assert_eq!(
        dead_letter(&store, "402", None, "m0", now + LEASE_MS + 1),
        retry()
    );
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '402'"),
        "dispatching"
    );
    assert_eq!(
        int(
            &store,
            "SELECT dlq_finalizes FROM requests WHERE id = '402'"
        ),
        1
    );
}

#[test]
fn a_busy_answer_mints_a_lease_for_the_copy() {
    // F6: a finalize that finds the request busy sends a copy of itself, which carries a lease
    // minted with the answer: a redelivery of the busy finalize gets another one (a lease id
    // stays with one message), and the copy's dead letter names its lease whatever message id
    // Queues gives it.
    let store = new_store();
    ready_request(&store, "400", json!([{}, {}]), T);
    plan(&store, "400", "msg-1", T);
    let busy = |lease: &str, now: i64| -> Value {
        call(
            &store,
            "plan",
            &PlanRequest {
                rid: "400".into(),
                lease_id: lease.into(),
                max_jobs: 36,
                one_copy: false,
            },
            now,
        )
    };
    let first = busy("msg-2", T + 1_000);
    assert_eq!(first["status"], "busy");
    let copy = first["lease"].as_str().expect("a lease for the copy");
    assert!(copy.starts_with("copy-"), "{copy}");
    let again = busy("msg-2", T + 16_000);
    let copy_again = again["lease"].as_str().expect("a lease for the copy");
    assert_ne!(copy, copy_again);
    // The copy plans under its lease once msg-1's lease has expired.
    let later = T + 1_000 + LEASE_MS;
    assert!(matches!(
        plan(&store, "400", copy, later),
        PlanResponse::Ok(_)
    ));
    assert_eq!(
        text(&store, "SELECT lease_id FROM requests WHERE id = '400'"),
        copy
    );
    // It dies; its letter comes with a new id: matched by its lease, released and counted.
    let dead = dead_letter_answer(&store, "400", Some(copy), "msg-77-dlq", later + 70_000);
    assert_eq!(dead["action"], "finalize");
    assert_eq!(
        int(
            &store,
            "SELECT lease_id IS NULL AND dlq_finalizes = 1 FROM requests WHERE id = '400'"
        ),
        1
    );
}

/// `/v1/plan` by `lease`, from a Worker that keeps one copy waiting (`one_copy`) or not.
fn plan_as(store: &Store<Sqlite>, rid: &str, lease: &str, one_copy: bool, now: i64) -> Value {
    call(
        store,
        "plan",
        &PlanRequest {
            rid: rid.into(),
            lease_id: lease.into(),
            max_jobs: 36,
            one_copy,
        },
        now,
    )
}

/// The waiting copy of a request: (its lease, its sender, when it is due back).
fn waiting_copy(store: &Store<Sqlite>, rid: &str) -> (Option<String>, Option<String>, i64) {
    let row = &store
        .sql()
        .exec(
            "SELECT copy_lease, copy_prev, copy_due FROM requests WHERE id = ?",
            &[rid.into()],
        )
        .unwrap()
        .rows[0];
    (
        row[0].as_str().map(str::to_string),
        row[1].as_str().map(str::to_string),
        row[2].as_i64().unwrap_or(0),
    )
}

#[test]
fn a_busy_request_keeps_one_copy_waiting() {
    // F6 step 1: a finalize that finds the request busy sends a copy of itself to look again
    // later. Each busy copy delivered again (a lost ack, a send that reported an error after it
    // went out, a kill after the send) sent one more, so the copies of a request open for long
    // multiplied. The Store keeps one copy waiting per request: while it is due, the other busy
    // copies of a Worker that knows the answer are `covered` and send none. The waiting copy
    // and its sender (delivered again, its send may have failed) keep the chain; a copy late
    // past the grace is replaced; one that plans or dies gives the record up. A busy finalize
    // without a lease (a duplicate, a timer's) always sends one, which becomes the waiting
    // copy, and so does an older Worker's busy finalize.
    let store = new_store();
    ready_request(&store, "424", json!([{}, {}]), T);
    plan(&store, "424", "h1", T);
    let copy_of = |answer: &Value| -> String {
        assert_eq!(answer["status"], "busy", "{answer}");
        assert!(answer.get("covered").is_none(), "{answer}");
        answer["lease"].as_str().expect("a copy").to_string()
    };
    let covered = |answer: &Value| {
        assert_eq!(answer["status"], "busy", "{answer}");
        assert_eq!(answer["covered"], true, "{answer}");
        assert!(answer.get("lease").is_none(), "{answer}");
    };
    let minted = || {
        int(
            &store,
            "SELECT CAST(v AS INTEGER) FROM meta WHERE k = 'lease_seq'",
        )
    };
    // A busy finalize sends a copy, due when it comes back (60 s at most), and so does each
    // other busy finalize that is not a copy: the last one's copy waits.
    let c1 = copy_of(&plan_as(&store, "424", "m2", true, T + 1_000));
    assert_eq!(
        waiting_copy(&store, "424"),
        (Some(c1.clone()), Some("m2".into()), T + 61_000)
    );
    let c2 = copy_of(&plan_as(&store, "424", "timer-9", true, T + 2_000));
    assert_eq!(
        waiting_copy(&store, "424"),
        (Some(c2.clone()), Some("timer-9".into()), T + 62_000)
    );
    // c1 comes back while c2 waits: it ends without a copy, and no lease is minted for it. So
    // does a continuation that finds the request busy (its handover was taken back).
    let before = minted();
    covered(&plan_as(&store, "424", &c1, true, T + 61_000));
    covered(&plan_as(&store, "424", "cont-77", true, T + 61_500));
    assert_eq!(minted(), before);
    // The waiting copy comes back to a request still busy: it sends the next one.
    let c3 = copy_of(&plan_as(&store, "424", &c2, true, T + 62_000));
    assert_eq!(
        waiting_copy(&store, "424"),
        (Some(c3.clone()), Some(c2.clone()), T + 122_000)
    );
    // c1 again (its ack lost): it ends again.
    covered(&plan_as(&store, "424", &c1, true, T + 76_000));
    // c2 delivered again (its ack lost, or its send failed): a fresh copy replaces c3, which
    // ends when it comes back.
    let c4 = copy_of(&plan_as(&store, "424", &c2, true, T + 77_000));
    assert_eq!(waiting_copy(&store, "424").2, T + 137_000);
    // The holder lives on (a step renews its lease). c4 never comes back: within the grace the
    // other copies still end; past it, the next one sends a copy in its place.
    step(
        &store,
        &StepRequest {
            rid: "424".into(),
            lease_id: "h1".into(),
            ..StepRequest::default()
        },
        T + 100_000,
    );
    covered(&plan_as(&store, "424", &c3, true, T + 122_000));
    covered(&plan_as(&store, "424", &c3, true, T + 197_000));
    let c5 = copy_of(&plan_as(&store, "424", &c3, true, T + 198_000));
    assert_ne!(c5, c4);
    assert_eq!(
        waiting_copy(&store, "424"),
        (Some(c5.clone()), Some(c3.clone()), T + 258_000)
    );
    // An older Worker's busy finalize always gets a copy, even a copy's: it waits instead.
    let old = copy_of(&plan_as(&store, "424", &c1, false, T + 201_000));
    assert_eq!(waiting_copy(&store, "424").0, Some(old.clone()));
    covered(&plan_as(&store, "424", &c5, true, T + 258_000));
    // The holder dies; once its lease expired, the waiting copy plans and gives the record up.
    assert!(matches!(
        plan(&store, "424", &old, T + 281_000),
        PlanResponse::Ok(_)
    ));
    assert_eq!(waiting_copy(&store, "424").0, None);
    // The next busy finalize sends a copy again; when that copy dies, the record goes too, and
    // its letter's retry (spared under the live lease) sends the next one.
    let c5 = copy_of(&plan_as(&store, "424", "m7", true, T + 282_000));
    assert_eq!(
        dead_letter(&store, "424", Some(&c5), "msg-9-dlq", T + 360_000),
        retry()
    );
    assert_eq!(waiting_copy(&store, "424").0, None);
    copy_of(&plan_as(&store, "424", "retry-x", true, T + 361_000));
}

#[test]
fn a_dead_letters_retry_waits_for_a_copy_whose_sender_carried_a_lease() {
    // F6 step 1 + F10: each delivery of a dead letter gets a retry with a lease of its own (an
    // earlier retry may never have gone out), so a spared letter delivered again (its retry's
    // send reported an error after it went out, its answer was lost) sends one more retry each
    // time; every delivery of every retry, finding the request busy, sent a copy that replaced
    // the waiting one, and under heavy send faults the retries' copies multiplied (the round-2.5
    // chaos verifier's fault ladder: 327 copies of one request queued at once, 17,076 deliveries
    // of it in one run). A retry now waits for the waiting copy like a busy copy does, when the
    // copy's sender carried a minted lease: that sender's own dead letter names it whatever
    // message id Queues gives the letter, and gives the record up, so a copy it never sent is
    // not waited for. A sender without a lease is not recognised by a dead letter with a new id:
    // then the first retry sends a copy, which waits, and the next retries wait for it.
    let copy_of = |answer: &Value| -> String {
        assert_eq!(answer["status"], "busy", "{answer}");
        assert!(answer.get("covered").is_none(), "{answer}");
        answer["lease"].as_str().expect("a copy").to_string()
    };
    let covered = |answer: &Value| {
        assert_eq!(answer["status"], "busy", "{answer}");
        assert_eq!(answer["covered"], true, "{answer}");
        assert!(answer.get("lease").is_none(), "{answer}");
    };
    let minted = |store: &Store<Sqlite>| {
        int(
            store,
            "SELECT CAST(v AS INTEGER) FROM meta WHERE k = 'lease_seq'",
        )
    };
    let store = new_store();
    ready_request(&store, "880", json!([{}, {}]), T);
    plan(&store, "880", "h1", T);
    // A busy copy's dead letter, spared under h1's live lease while no copy waits, delivered
    // three times: a fresh retry lease each time.
    let mut retries = Vec::new();
    for k in 0..3 {
        let answer = dead_letter_answer(
            &store,
            "880",
            Some("copy-501"),
            "msg-77",
            T + 2_000 + k * 15_000,
        );
        assert_eq!(answer["action"], "finalize", "{answer}");
        retries.push(answer["lease"].as_str().expect("a retry lease").to_string());
    }
    assert_eq!(
        retries.iter().collect::<BTreeSet<_>>().len(),
        3,
        "{retries:?}"
    );
    // A busy copy sends the waiting copy (its sender carried a minted lease).
    let w = copy_of(&plan_as(&store, "880", "copy-500", true, T + 33_000));
    // Each retry, delivered twice (a lost ack, a send that failed), ends without a copy while
    // the waiting copy is due: no lease is minted, and the record stays.
    let before = minted(&store);
    for (i, retry) in (0i64..).zip(&retries) {
        for d in 0..2 {
            covered(&plan_as(
                &store,
                "880",
                retry,
                true,
                T + 40_000 + i * 1_000 + d * 15_000,
            ));
        }
    }
    assert_eq!(minted(&store), before);
    assert_eq!(
        waiting_copy(&store, "880"),
        (Some(w.clone()), Some("copy-500".into()), T + 93_000)
    );
    // The waiting copy comes back to a request still busy: it sends the next one, and a retry
    // waits for that one too (its sender is a copy).
    let next = copy_of(&plan_as(&store, "880", &w, true, T + 93_000));
    covered(&plan_as(&store, "880", &retries[0], true, T + 94_000));
    // Past the grace (the holder lives on), a retry sends a copy in place of the late one.
    step(
        &store,
        &StepRequest {
            rid: "880".into(),
            lease_id: "h1".into(),
            ..StepRequest::default()
        },
        T + 100_000,
    );
    let late = copy_of(&plan_as(&store, "880", &retries[1], true, T + 214_000));
    assert_ne!(late, next);
    assert_eq!(
        waiting_copy(&store, "880").1.as_deref(),
        Some(retries[1].as_str())
    );

    // The waiting copy was sent by a finalize without a lease (the one sent when the request
    // became ready, a timer's): the retries do not wait for it. The first sends a copy, which
    // becomes the waiting one; it was sent by a retry, so the next retries wait.
    ready_request(&store, "881", json!([{}, {}]), T);
    plan(&store, "881", "h2", T);
    copy_of(&plan_as(&store, "881", "msg-3", true, T + 1_000));
    let by_retry = copy_of(&plan_as(&store, "881", "retry-90", true, T + 2_000));
    assert_eq!(
        waiting_copy(&store, "881"),
        (Some(by_retry), Some("retry-90".into()), T + 62_000)
    );
    covered(&plan_as(&store, "881", "retry-91", true, T + 3_000));
    // The sender coming back still sends one: its send may have failed.
    copy_of(&plan_as(&store, "881", "retry-90", true, T + 17_000));
    // An older Worker's retry always gets a copy.
    copy_of(&plan_as(&store, "881", "retry-92", false, T + 18_000));
}

#[test]
fn a_spared_dead_letter_gets_no_retry_while_the_waiting_copy_covers_one() {
    // F10 + F6 step 1: a dead letter spared under a live lease gets one more try, which used to
    // be a retry each time the letter was delivered; under very heavy faults (most deliveries
    // failing) the retries died in turn, and their letters, delivered again, multiplied them
    // although each retry only found the request busy and waited for its waiting copy. While
    // that copy covers a retry (it is due, its sender carried a minted lease), the letter's try
    // is the waiting copy's: the DLQ answers `none`, and nothing is sent. A letter of the copy
    // or of its sender (the copy may never come back), a copy past its grace, a sender without
    // a lease, a counted letter and a letter that handed over still get their retry.
    let copy_of = |answer: &Value| -> String {
        assert_eq!(answer["status"], "busy", "{answer}");
        assert!(answer.get("covered").is_none(), "{answer}");
        answer["lease"].as_str().expect("a copy").to_string()
    };
    let nothing = |answer: &Value| {
        assert_eq!(answer["action"], "none", "{answer}");
        assert!(answer.get("lease").is_none(), "{answer}");
        assert_ne!(answer["gave_up"], true, "{answer}");
    };
    let retried = |answer: &Value| {
        assert_eq!(answer["action"], "finalize", "{answer}");
        let lease = answer["lease"].as_str().expect("a retry lease");
        assert!(lease.starts_with("retry-"), "{lease}");
    };
    let minted = |store: &Store<Sqlite>| {
        int(
            store,
            "SELECT CAST(v AS INTEGER) FROM meta WHERE k = 'lease_seq'",
        )
    };
    let renew = |store: &Store<Sqlite>, now: i64| {
        step(
            store,
            &StepRequest {
                rid: "890".into(),
                lease_id: "h1".into(),
                ..StepRequest::default()
            },
            now,
        )
    };
    let store = new_store();
    ready_request(&store, "890", json!([{}, {}]), T);
    plan(&store, "890", "h1", T);
    let w = copy_of(&plan_as(&store, "890", "copy-500", true, T + 1_000));
    // A busy copy's letter, spared under h1's live lease, and the same letter again: nothing
    // is sent, nothing minted, and the record stays.
    let before = minted(&store);
    for k in 0..3 {
        nothing(&dead_letter_answer(
            &store,
            "890",
            Some("copy-501"),
            "msg-71",
            T + 2_000 + k * 15_000,
        ));
    }
    assert_eq!(minted(&store), before);
    assert_eq!(
        text(&store, "SELECT dlq_last FROM requests WHERE id = '890'"),
        "spared msg-71"
    );
    assert_eq!(waiting_copy(&store, "890").0, Some(w.clone()));
    // The waiting copy's own letter: the copy will not come back, so the record goes and the
    // letter gets a retry, which (busy) sends the next waiting copy.
    retried(&dead_letter_answer(
        &store,
        "890",
        Some(&w),
        "msg-72",
        T + 50_000,
    ));
    assert_eq!(waiting_copy(&store, "890").0, None);
    let next = copy_of(&plan_as(&store, "890", "retry-60", true, T + 51_000));
    // That copy, sent by a retry, covers a retry again; its sender's letter does not.
    nothing(&dead_letter_answer(
        &store,
        "890",
        Some("copy-502"),
        "msg-73",
        T + 52_000,
    ));
    retried(&dead_letter_answer(
        &store,
        "890",
        Some("retry-60"),
        "msg-74",
        T + 53_000,
    ));
    assert_eq!(waiting_copy(&store, "890").0, None);
    let again = copy_of(&plan_as(&store, "890", "copy-503", true, T + 54_000));
    assert_ne!(again, next);
    // Past the copy's grace (the holder lives on), a spared letter gets its retry again, and
    // so does the same letter delivered again then.
    renew(&store, T + 100_000);
    retried(&dead_letter_answer(
        &store,
        "890",
        Some("copy-504"),
        "msg-75",
        T + 175_000,
    ));
    retried(&dead_letter_answer(
        &store,
        "890",
        Some("copy-504"),
        "msg-75",
        T + 190_000,
    ));
    // A copy sent by a finalize without a lease (its letter may come with a new id) covers
    // no retry.
    let by_lease_less = copy_of(&plan_as(&store, "890", "msg-9", true, T + 191_000));
    retried(&dead_letter_answer(
        &store,
        "890",
        Some("copy-505"),
        "msg-76",
        T + 192_000,
    ));
    // The holder's own letter is counted, even while a copy covers a retry: its retry takes
    // over at once.
    copy_of(&plan_as(&store, "890", &by_lease_less, true, T + 193_000));
    retried(&dead_letter_answer(&store, "890", None, "h1", T + 194_000));
    assert_eq!(
        int(
            &store,
            "SELECT lease_id IS NULL AND dlq_finalizes = 1 FROM requests WHERE id = '890'"
        ),
        1
    );
}

#[test]
fn a_lease_less_letter_under_a_message_id_lease_gives_the_waiting_copy_up() {
    // F10 + F6 step 1: a holder sent without a lease dispatches under its message id, so its
    // dead letter, given a new id by Queues, matches nothing and is spared under the holder's
    // own live lease. While the waiting copy covered a retry it got none, so when that copy had
    // never been sent and its sender's dead letter was dropped, nothing was left to finish the
    // request (the round-2.6 regression verifier's probe). A letter without a lease while the
    // lease is a message id may be that holder's: it gives the record up and gets its retry,
    // which (busy) sends the next waiting copy. Delivered again, it is judged as any spared
    // letter: a retry while no copy waits, none once a copy recorded since covers one. Under a
    // minted lease, whose holder's own letter names it, such a letter is another finalize's:
    // it still gets none while the copy covers a retry.
    let copy_of = |answer: &Value| -> String {
        assert_eq!(answer["status"], "busy", "{answer}");
        assert!(answer.get("covered").is_none(), "{answer}");
        answer["lease"].as_str().expect("a copy").to_string()
    };
    let covered = |answer: &Value| {
        assert_eq!(answer["status"], "busy", "{answer}");
        assert_eq!(answer["covered"], true, "{answer}");
    };
    let retried = |answer: &Value| {
        assert_eq!(answer["action"], "finalize", "{answer}");
        let lease = answer["lease"].as_str().expect("a retry lease");
        assert!(lease.starts_with("retry-"), "{lease}");
    };
    let nothing = |answer: &Value| {
        assert_eq!(answer["action"], "none", "{answer}");
        assert!(answer.get("lease").is_none(), "{answer}");
        assert_ne!(answer["gave_up"], true, "{answer}");
    };
    let minted = |store: &Store<Sqlite>| {
        int(
            store,
            "SELECT CAST(v AS INTEGER) FROM meta WHERE k = 'lease_seq'",
        )
    };
    let store = new_store();
    ready_request(&store, "891", json!([{}, {}]), T);
    plan(&store, "891", "msg-1", T);
    let w = copy_of(&plan_as(&store, "891", "copy-500", true, T + 1_000));
    assert_eq!(
        waiting_copy(&store, "891"),
        (Some(w), Some("copy-500".into()), T + 61_000)
    );
    // msg-1 dies, and its letter comes with a new id: spared, not counted, and its retry kept.
    retried(&dead_letter_answer(
        &store,
        "891",
        None,
        "msg-1-dlq",
        T + 2_000,
    ));
    assert_eq!(waiting_copy(&store, "891").0, None);
    assert_eq!(
        text(&store, "SELECT dlq_last FROM requests WHERE id = '891'"),
        "spared msg-1-dlq"
    );
    assert_eq!(
        int(
            &store,
            "SELECT dlq_finalizes FROM requests WHERE id = '891'"
        ),
        0
    );
    // The same letter delivered again before anything else ran (its answer lost, or its
    // retry's send failed): no copy waits, so it gets a retry again.
    retried(&dead_letter_answer(
        &store,
        "891",
        None,
        "msg-1-dlq",
        T + 17_000,
    ));
    // A retry, busy, sends the next waiting copy, which covers the next retries.
    let next = copy_of(&plan_as(&store, "891", "retry-70", true, T + 18_000));
    assert_eq!(
        waiting_copy(&store, "891"),
        (Some(next.clone()), Some("retry-70".into()), T + 78_000)
    );
    // The letter once more: its try is that copy's now, and the record stays.
    let before = minted(&store);
    nothing(&dead_letter_answer(
        &store,
        "891",
        None,
        "msg-1-dlq",
        T + 32_000,
    ));
    assert_eq!(minted(&store), before);
    assert_eq!(waiting_copy(&store, "891").0, Some(next));
    covered(&plan_as(&store, "891", "retry-71", true, T + 33_000));

    // A minted lease holds the request (here a retry's): a letter without a lease is not the
    // holder's, and gets none while the waiting copy covers a retry.
    ready_request(&store, "892", json!([{}, {}]), T);
    plan(&store, "892", "retry-80", T);
    let w2 = copy_of(&plan_as(&store, "892", "copy-600", true, T + 1_000));
    let before = minted(&store);
    nothing(&dead_letter_answer(&store, "892", None, "msg-2", T + 2_000));
    assert_eq!(minted(&store), before);
    assert_eq!(waiting_copy(&store, "892").0, Some(w2));
}

#[test]
fn a_sender_that_takes_the_request_over_gives_its_waiting_copy_up() {
    // F6 step 1: a busy copy, 10 s before the holder's lease ends, is told to send the waiting
    // copy and dies before it sends it; the holder dies too. Delivered again once the lease
    // expired, the sender takes the request over. The record still named the copy it never
    // sent, so every other busy copy ended without one while the new holder ran alone, and
    // its death with its dead letter dropped would have left the request with no message (the
    // round-2.5 chaos verifier's probe). The sender planning gives the record up: the next busy
    // copy sends one that waits for the new holder. Another finalize taking over keeps the
    // record (the copy, if it went out, comes back and goes on waiting).
    let copy_of = |answer: &Value| -> String {
        assert_eq!(answer["status"], "busy", "{answer}");
        assert!(answer.get("covered").is_none(), "{answer}");
        answer["lease"].as_str().expect("a copy").to_string()
    };
    let store = new_store();
    ready_request(&store, "882", json!([{}, {}]), T);
    plan(&store, "882", "h1", T);
    let w = copy_of(&plan_as(&store, "882", "copy-10", true, T + 170_000));
    assert_eq!(
        waiting_copy(&store, "882"),
        (Some(w), Some("copy-10".into()), T + 180_000)
    );
    assert!(matches!(
        plan(&store, "882", "copy-10", T + 185_000),
        PlanResponse::Ok(_)
    ));
    assert_eq!(waiting_copy(&store, "882").0, None);
    let next = copy_of(&plan_as(&store, "882", "copy-20", true, T + 200_000));
    assert_eq!(
        waiting_copy(&store, "882"),
        (Some(next.clone()), Some("copy-20".into()), T + 260_000)
    );
    // copy-10 dies; once its lease expired, a retry takes over: the record stays, and the
    // waiting copy, back while the retry holds the request, sends the next one.
    assert!(matches!(
        plan(&store, "882", "retry-30", T + 366_000),
        PlanResponse::Ok(_)
    ));
    assert_eq!(waiting_copy(&store, "882").0, Some(next.clone()));
    let after = copy_of(&plan_as(&store, "882", &next, true, T + 367_000));
    assert_eq!(
        waiting_copy(&store, "882"),
        (Some(after), Some(next), T + 427_000)
    );
}

#[test]
fn every_retry_of_a_dead_finalize_carries_a_lease_of_its_own() {
    // F10: each `finalize` answer to a dead finalize mints a lease for the retry: released
    // (handed over), spared, counted, and the same answer again.
    let store = new_store();
    ready_request(&store, "401", json!([{}, {}, {}]), T);
    plan(&store, "401", "m0", T);
    let mut leases = Vec::new();
    let mut take = |answer: Value| {
        assert_eq!(answer["action"], "finalize", "{answer}");
        let lease = answer["lease"].as_str().expect("a lease for the retry");
        assert!(lease.starts_with("retry-"), "{lease}");
        leases.push(lease.to_string());
    };
    // A lease-less letter under m0's live lease: spared.
    take(dead_letter_answer(&store, "401", None, "copy-1", T + 1_000));
    // m0's own letter: counted.
    take(dead_letter_answer(&store, "401", None, "m0", T + 2_000));
    // The same letter again (its answer lost).
    take(dead_letter_answer(&store, "401", None, "m0", T + 17_000));
    // r1 plans, posts job 0 and hands over; its letter is released.
    plan(&store, "401", "r1", T + 20_000);
    reserve(&store, "401", "r1", 0, vec!["k0".into()], None, T + 20_100);
    hand_over(
        &store,
        "401",
        "r1",
        Some(posted("k0", 0, "• zero")),
        T + 20_200,
    );
    take(dead_letter_answer(
        &store,
        "401",
        Some("r1"),
        "r1-dlq",
        T + MIN,
    ));
    let distinct: BTreeSet<&String> = leases.iter().collect();
    assert_eq!(distinct.len(), 4, "{leases:?}");
}

#[test]
fn a_give_up_keeps_the_reservation_of_a_job_a_crashed_delivery_may_have_posted() {
    // F6 step 4: `give_up` deletes the reservation at the cursor when the job there was only
    // stalled (each delivery ended cleanly, so none posted it), and keeps it when a delivery
    // died at that job: it may have posted the job before its commit.
    let give_up = |store: &Store<Sqlite>, rid: &str, lease: &str, now: i64| {
        step(
            store,
            &StepRequest {
                rid: rid.into(),
                lease_id: lease.into(),
                flush: true,
                give_up: Some(GiveUp {
                    line: "gave up".into(),
                }),
                ..StepRequest::default()
            },
            now,
        )
    };
    let reservations =
        |store: &Store<Sqlite>| int(store, "SELECT COUNT(*) FROM history WHERE state = 0");
    // Stalled: m1 reserves job 0, meets a long 429 and hands over; the continuation gives up.
    let store = new_store();
    ready_request(&store, "396", json!([{}, {}]), T);
    plan(&store, "396", "m1", T);
    reserve(&store, "396", "m1", 0, vec!["k0".into()], None, T + 100);
    let cont = hand_over(&store, "396", "m1", None, T + 200);
    let PlanResponse::Ok(p) = plan(&store, "396", &cont, T + 13_000) else {
        panic!()
    };
    assert!(!p.died_at_cursor);
    give_up(&store, "396", &cont, T + 13_100);
    assert_eq!(reservations(&store), 0);
    // Crashed: m1 reserves job 0 (and posts it) and dies; its redelivery counts the crash.
    let store = new_store();
    ready_request(&store, "397", json!([{}, {}]), T);
    plan(&store, "397", "m1", T);
    reserve(&store, "397", "m1", 0, vec!["k0".into()], None, T + 100);
    let PlanResponse::Ok(p) = plan(&store, "397", "m1", T + 15_000) else {
        panic!()
    };
    assert!(p.died_at_cursor);
    let cont = hand_over(&store, "397", "m1", None, T + 15_200);
    let PlanResponse::Ok(p) = plan(&store, "397", &cont, T + 28_000) else {
        panic!()
    };
    assert!(p.died_at_cursor);
    assert_eq!(
        int(
            &store,
            "SELECT cursor_crashes FROM requests WHERE id = '397'"
        ),
        1
    );
    give_up(&store, "397", &cont, T + 28_100);
    assert_eq!(reservations(&store), 1);
    assert_eq!(
        text(&store, "SELECT owner FROM history WHERE key = 'k0'"),
        "397:0"
    );
}

#[test]
fn a_give_up_keeps_the_reservation_of_a_job_a_delivery_died_at_past_its_plan_cursor() {
    // F6 step 4: m1 planned at job 0, committed it together with job 1's reservation (the
    // cursor moved to 1), posted job 1 and died before its commit. Its redelivery plans at
    // job 1: the death happened at that job although the dead delivery planned at job 0. The
    // redelivery's re-posts are rate-limited until the continuations give up; job 1 may be in
    // its channel, so it keeps its reservation, as when the death happened at the plan cursor.
    let store = new_store();
    ready_request(&store, "398", json!([{}, {}, {}]), T);
    plan(&store, "398", "m1", T);
    reserve(&store, "398", "m1", 0, vec!["k0".into()], None, T + 100);
    reserve(
        &store,
        "398",
        "m1",
        1,
        vec!["k1".into()],
        Some(posted("k0", 0, "• zero")),
        T + 200,
    );
    let died_here = |p: PlanResponse| match p {
        PlanResponse::Ok(p) => serde_json::to_value(&*p).unwrap()["died_at_cursor"].clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(
        died_here(plan(&store, "398", "m1", T + 15_000)),
        json!(true)
    );
    assert_eq!(
        int(
            &store,
            "SELECT cursor_crashes FROM requests WHERE id = '398'"
        ),
        0
    );
    let own = reserve(&store, "398", "m1", 1, vec!["k1".into()], None, T + 15_100);
    assert!(own.own && !own.duplicate);
    let mut lease = hand_over(&store, "398", "m1", None, T + 15_200);
    let mut now = T + 28_000;
    for _ in 0..4 {
        assert_eq!(died_here(plan(&store, "398", &lease, now)), json!(true));
        reserve(&store, "398", &lease, 1, vec!["k1".into()], None, now + 100);
        lease = hand_over(&store, "398", &lease, None, now + 200);
        now += 13_000;
    }
    assert_eq!(died_here(plan(&store, "398", &lease, now)), json!(true));
    // An older Worker's give-up names no job: the Store keeps job 1's reservation itself.
    step(
        &store,
        &StepRequest {
            rid: "398".into(),
            lease_id: lease.clone(),
            flush: true,
            give_up: Some(GiveUp {
                line: "gave up".into(),
            }),
            ..StepRequest::default()
        },
        now + 100,
    );
    assert_eq!(
        text(
            &store,
            "SELECT owner FROM history WHERE key = 'k1' AND state = 0"
        ),
        "398:1"
    );
    // A clean stall at a later job (every delivery there ended) does not count as a death.
    let store = new_store();
    ready_request(&store, "399", json!([{}, {}, {}]), T);
    plan(&store, "399", "m1", T);
    reserve(&store, "399", "m1", 0, vec!["k0".into()], None, T + 100);
    reserve(
        &store,
        "399",
        "m1",
        1,
        vec!["k1".into()],
        Some(posted("k0", 0, "• zero")),
        T + 200,
    );
    let cont = hand_over(&store, "399", "m1", None, T + 300);
    assert_eq!(
        died_here(plan(&store, "399", &cont, T + 13_000)),
        json!(false)
    );
    step(
        &store,
        &StepRequest {
            rid: "399".into(),
            lease_id: cont,
            flush: true,
            give_up: Some(GiveUp {
                line: "gave up".into(),
            }),
            ..StepRequest::default()
        },
        T + 13_100,
    );
    assert_eq!(
        int(&store, "SELECT COUNT(*) FROM history WHERE state = 0"),
        0
    );
}

#[test]
fn a_summary_timer_gives_up_its_own_interim_lease_once_the_request_is_ready() {
    // F9: the summary timer took the interim lease and its invocation died before
    // `/interim_done`; the last source ended meanwhile. Its redelivery (same holder) finds the
    // request ready and releases the lease, so the finalize no longer waits up to 330 s.
    let store = new_store();
    admit(
        &store,
        &admit_req(
            "390",
            RequestKind::Post,
            vec![page(0, "https://a.com/1"), page(1, "https://b.com/1")],
        ),
        T,
    );
    done(&store, "390", 0, json!([{"job_title": "A"}]), T);
    let at = T + 13 * MIN;
    let timer = |holder: &str, now: i64| -> TimerResponse {
        call(
            &store,
            "timer",
            &TimerRequest {
                rid: "390".into(),
                stage: TimerStage::Summary,
                holder: holder.into(),
                jobs_max: 100,
            },
            now,
        )
    };
    assert!(matches!(
        timer("timer:t1", at),
        TimerResponse::Interim { .. }
    ));
    assert!(finalize_of(&done(
        &store,
        "390",
        1,
        json!([{"job_title": "B"}]),
        at + 10_000
    )));
    assert!(matches!(
        plan(&store, "390", "msg-9", at + 11_000),
        PlanResponse::Busy { .. }
    ));
    // Another timer does not touch the lease.
    assert_eq!(
        timer("timer:t2", at + 12_000),
        TimerResponse::Finalize { abandoned: 0 }
    );
    assert_eq!(
        text(&store, "SELECT lease_id FROM requests WHERE id = '390'"),
        "timer:t1"
    );
    // The holder's redelivery gives it up.
    assert_eq!(
        timer("timer:t1", at + 15_000),
        TimerResponse::Finalize { abandoned: 0 }
    );
    assert!(matches!(
        plan(&store, "390", "msg-9", at + 16_000),
        PlanResponse::Ok(_)
    ));
}

#[test]
fn a_dead_timer_still_runs_its_stage() {
    // F10: a dead timer's stage still happens, without the interim message.
    let store = new_store();
    let dlq = |rid: &str, stage: TimerStage, own: &str, now: i64| -> DlqResponse {
        call(
            &store,
            "dlq",
            &DlqRequest {
                rid: rid.into(),
                t: "timer".into(),
                lease: None,
                own_id: Some(own.into()),
                stage: Some(stage),
                jobs_max: 100,
            },
            now,
        )
    };
    let two_pages = |rid: &str, kind: RequestKind| {
        admit(
            &store,
            &admit_req(
                rid,
                kind,
                vec![page(0, "https://a.com/1"), page(1, "https://b.com/1")],
            ),
            T,
        );
    };
    // A post still collecting at the summary stage: the hard stop is scheduled, no interim.
    two_pages("400", RequestKind::Post);
    let answer = dlq("400", TimerStage::Summary, "t1", T + 14 * MIN);
    assert_eq!(
        (answer.action.as_str(), answer.hard_at),
        ("schedule_hard", Some(T + 120 * MIN))
    );
    assert_eq!(
        int(&store, "SELECT interim_sent FROM requests WHERE id = '400'"),
        0
    );
    assert_eq!(
        text(
            &store,
            "SELECT COALESCE(lease_id, '') FROM requests WHERE id = '400'"
        ),
        ""
    );
    // A dead hard stop abandons the unfinished sources and finalizes.
    let answer = dlq("400", TimerStage::Hard, "t2", T + 121 * MIN);
    assert_eq!((answer.action.as_str(), answer.abandoned), ("finalize", 2));
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '400'"),
        "ready"
    );
    // A preview at the summary stage is abandoned, as by the timer itself.
    two_pages("401", RequestKind::Preview);
    let answer = dlq("401", TimerStage::Summary, "t3", T + 14 * MIN);
    assert_eq!((answer.action.as_str(), answer.abandoned), ("finalize", 2));
    // A summary timer that died holding the interim lease of a request that became ready:
    // with its message id kept, the lease is released and the finalize plans at once.
    two_pages("402", RequestKind::Post);
    done(&store, "402", 0, json!([{"job_title": "A"}]), T);
    let interim: TimerResponse = call(
        &store,
        "timer",
        &TimerRequest {
            rid: "402".into(),
            stage: TimerStage::Summary,
            holder: "timer:t4".into(),
            jobs_max: 100,
        },
        T + 13 * MIN,
    );
    assert!(matches!(interim, TimerResponse::Interim { .. }));
    done(&store, "402", 1, json!([{"job_title": "B"}]), T + 14 * MIN);
    // A new id matches nothing: the lease stays.
    assert_eq!(
        dlq("402", TimerStage::Summary, "other", T + 14 * MIN).action,
        "finalize"
    );
    assert!(matches!(
        plan(&store, "402", "msg-1", T + 14 * MIN),
        PlanResponse::Busy { .. }
    ));
    assert_eq!(
        dlq("402", TimerStage::Summary, "t4", T + 14 * MIN).action,
        "finalize"
    );
    assert!(matches!(
        plan(&store, "402", "msg-1", T + 14 * MIN),
        PlanResponse::Ok(_)
    ));
    // A closed request: nothing.
    call::<_, OkResponse>(
        &store,
        "close",
        &CloseRequest {
            rid: "402".into(),
            lease_id: "msg-1".into(),
            delivered: true,
        },
        T + 15 * MIN,
    );
    assert_eq!(
        dlq("402", TimerStage::Hard, "t5", T + 121 * MIN).action,
        "none"
    );
}

#[test]
fn close_leaves_a_request_to_the_finalize_holding_its_lease() {
    // F6: `/v1/close` is a compare-and-set on the lease, like `/v1/step`: a finalize whose lease
    // was taken over does not close the request under the live holder, which closes it.
    let store = new_store();
    ready_request(&store, "410", json!([{}]), T);
    plan(&store, "410", "A", T);
    // A's lease expired and B took the request over.
    plan(&store, "410", "B", T + 4 * MIN);
    let close = |lease: &str, now: i64| -> OkResponse {
        call(
            &store,
            "close",
            &CloseRequest {
                rid: "410".into(),
                lease_id: lease.into(),
                delivered: true,
            },
            now,
        )
    };
    assert!(!close("A", T + 5 * MIN).ok);
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '410'"),
        "dispatching"
    );
    assert!(close("B", T + 5 * MIN).ok);
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '410'"),
        "closed"
    );
    // Closing again, or closing an unknown request, is fine.
    assert!(close("A", T + 6 * MIN).ok);
    // Once B's lease has expired, anyone may close (B died).
    ready_request(&store, "411", json!([{}]), T);
    plan(&store, "411", "B", T);
    assert!(close("A", T + 4 * MIN).ok);
}

/// The stalls `/v1/plan` answers to `lease`.
fn plan_stalls(store: &Store<Sqlite>, rid: &str, lease: &str, now: i64) -> Option<u8> {
    match plan(store, rid, lease, now) {
        PlanResponse::Ok(p) => p.stalls,
        other => panic!("{lease} must plan: {other:?}"),
    }
}

/// `/step {flush, handover, stall}` by `lease`: the minted lease of the continuation.
fn stall_over(store: &Store<Sqlite>, rid: &str, lease: &str, stall: bool, now: i64) -> String {
    match step(
        store,
        &StepRequest {
            rid: rid.into(),
            lease_id: lease.into(),
            flush: true,
            handover: true,
            stall,
            ..StepRequest::default()
        },
        now,
    ) {
        StepResponse::Ok { lease: Some(l), .. } => l,
        other => panic!("{other:?}"),
    }
}

#[test]
fn stalls_are_counted_since_the_last_post_for_every_finalize_of_a_request() {
    // F6 step 4: the Store counts the rate-limited handovers (`stall`) since the request's last
    // post, and every finalize of the request reads the count at `/plan`: a continuation, a
    // timer's finalize or a busy copy taking over, a dead letter's retry. A handover that is
    // not a stall (the call budget or the chunk's size ran out after progress) adds nothing; a
    // post ends the stall (the count kept with the old number of posts reads 0), a job reported
    // without a post does not.
    let store = new_store();
    ready_request(&store, "420", json!([{}, {}, {}]), T);
    assert_eq!(plan_stalls(&store, "420", "m0", T), Some(0));
    let c1 = stall_over(&store, "420", "m0", true, T + 1_000);
    assert_eq!(plan_stalls(&store, "420", &c1, T + 31_000), Some(1));
    let c2 = stall_over(&store, "420", &c1, true, T + 32_000);
    assert_eq!(
        text(&store, "SELECT lease_id FROM requests WHERE id = '420'"),
        c2
    );
    // c2's message is lost; once its lease expires, a timer's finalize takes over with the
    // count, not a fresh one.
    let later = T + 32_000 + LEASE_MS + 1;
    assert_eq!(plan_stalls(&store, "420", "timer-fin", later), Some(2));
    let c3 = stall_over(&store, "420", "timer-fin", false, later + 1_000);
    assert_eq!(plan_stalls(&store, "420", &c3, later + 2_000), Some(2));
    let c4 = stall_over(&store, "420", &c3, true, later + 3_000);
    assert_eq!(plan_stalls(&store, "420", &c4, later + 4_000), Some(3));
    assert_eq!(
        (
            int(&store, "SELECT stalls FROM requests WHERE id = '420'"),
            int(&store, "SELECT stall_cursor FROM requests WHERE id = '420'")
        ),
        (3, 0)
    );
    // c4 posts job 0: its commit records a post, and the stall is over.
    reserve(
        &store,
        "420",
        &c4,
        0,
        vec!["k0".into()],
        None,
        later + 5_000,
    );
    reserve(
        &store,
        "420",
        &c4,
        1,
        vec!["k1".into()],
        Some(posted("k0", 0, "• zero")),
        later + 6_000,
    );
    let c5 = stall_over(&store, "420", &c4, false, later + 7_000);
    assert_eq!(plan_stalls(&store, "420", &c5, later + 8_000), Some(0));
    // A stall at job 1 counts from 1, whatever the count at job 0 was.
    let c6 = stall_over(&store, "420", &c5, true, later + 9_000);
    assert_eq!(plan_stalls(&store, "420", &c6, later + 10_000), Some(1));
    // A job reported without a post (a missing channel, a duplicate, a poison skip) moves the
    // cursor, but the dispatch still has not posted: the count goes on.
    step(
        &store,
        &StepRequest {
            rid: "420".into(),
            lease_id: c6.clone(),
            done: Some(StepDone {
                seq: 1,
                kind: DoneKind::Issue,
                key: None,
                line: "no channel".into(),
            }),
            ..StepRequest::default()
        },
        later + 11_000,
    );
    let c7 = stall_over(&store, "420", &c6, true, later + 12_000);
    assert_eq!(plan_stalls(&store, "420", &c7, later + 13_000), Some(2));
    // Version 2's count at the cursor is kept beside it, for a rollback.
    assert_eq!(
        (
            int(&store, "SELECT stalls FROM requests WHERE id = '420'"),
            int(&store, "SELECT stall_cursor FROM requests WHERE id = '420'"),
            int(&store, "SELECT req_stalls FROM requests WHERE id = '420'"),
            int(&store, "SELECT stall_posts FROM requests WHERE id = '420'")
        ),
        (1, 2, 2, 1)
    );
    // An older Worker's step has no `stall`: its handover counts nothing (its continuation
    // carries the count instead).
    let old = json!({"rid": "420", "lease_id": c7, "flush": true, "handover": true});
    let answer: StepResponse = call(&store, "step", &old, later + 14_000);
    let StepResponse::Ok {
        lease: Some(c8), ..
    } = answer
    else {
        panic!("{answer:?}")
    };
    assert_eq!(plan_stalls(&store, "420", &c8, later + 15_000), Some(2));
    // A count that version 2 kept alone (a rollback, then a roll-forward) is not lost.
    store
        .sql()
        .exec(
            "UPDATE requests SET stalls = 4, req_stalls = 1 WHERE id = '420'",
            &[],
        )
        .unwrap();
    assert_eq!(plan_stalls(&store, "420", &c8, later + 16_000), Some(4));
}

/// `/step {flush, handover, stall, wait_s}` by `lease`: the minted lease of the continuation.
fn stall_wait(store: &Store<Sqlite>, rid: &str, lease: &str, wait_s: u32, now: i64) -> String {
    match step(
        store,
        &StepRequest {
            rid: rid.into(),
            lease_id: lease.into(),
            flush: true,
            handover: true,
            stall: true,
            wait_s,
            ..StepRequest::default()
        },
        now,
    ) {
        StepResponse::Ok { lease: Some(l), .. } => l,
        other => panic!("{other:?}"),
    }
}

#[test]
fn one_stall_is_counted_per_rate_limit_window() {
    // F6 step 4: a stall's continuation waits Discord's `retry_after` (`wait_s`), and the Store
    // counts no other stall inside that window: the same 429 met again by the sender's
    // redelivery after a take-back (a lost answer, a failed send) or by another finalize that
    // took over. A stall after the window counts; a post ends the stall and its window; a stall
    // of the call budget (no wait) opens none.
    let store = new_store();
    ready_request(&store, "423", json!([{}, {}, {}]), T);
    assert_eq!(plan_stalls(&store, "423", "m0", T), Some(0));
    let window = T + 1_000 + 120_000;
    let c1 = stall_wait(&store, "423", "m0", 120, T + 1_000);
    // The sender takes the lease back 15 s later and meets the 429 again.
    assert_eq!(plan_stalls(&store, "423", "m0", T + 16_000), Some(1));
    let c2 = stall_wait(&store, "423", "m0", 120, T + 17_000);
    assert_ne!(c1, c2);
    assert_eq!(plan_stalls(&store, "423", &c2, window - 1), Some(1));
    assert_eq!(
        int(&store, "SELECT stall_until FROM requests WHERE id = '423'"),
        window
    );
    // The step answers the count, counted or not (the INFO line of the rate-limited
    // continuation shows it).
    let answer = step(
        &store,
        &StepRequest {
            rid: "423".into(),
            lease_id: c2.clone(),
            flush: true,
            handover: true,
            stall: true,
            wait_s: 60,
            ..StepRequest::default()
        },
        window - 2,
    );
    let StepResponse::Ok {
        lease: Some(c2b),
        stalls: Some(1),
        ..
    } = answer
    else {
        panic!("{answer:?}")
    };
    assert_eq!(plan_stalls(&store, "423", &c2b, window - 2), Some(1));
    let c2 = c2b;
    // c2 meets it again just before the window ends: not counted; just after: counted.
    let c3 = stall_wait(&store, "423", &c2, 60, window - 1);
    assert_eq!(plan_stalls(&store, "423", &c3, window), Some(1));
    let c4 = stall_wait(&store, "423", &c3, 60, window);
    assert_eq!(plan_stalls(&store, "423", &c4, window + 1_000), Some(2));
    // A post inside c4's window ends the stall: the next one counts at once.
    reserve(
        &store,
        "423",
        &c4,
        0,
        vec!["k0".into()],
        None,
        window + 2_000,
    );
    reserve(
        &store,
        "423",
        &c4,
        1,
        vec!["k1".into()],
        Some(posted("k0", 0, "• zero")),
        window + 3_000,
    );
    let c5 = stall_wait(&store, "423", &c4, 60, window + 4_000);
    assert_eq!(plan_stalls(&store, "423", &c5, window + 5_000), Some(1));
    // The call budget's stalls have no window: each counts.
    let c6 = stall_wait(&store, "423", &c5, 0, window + 64_000);
    let c7 = stall_wait(&store, "423", &c6, 0, window + 65_000);
    assert_eq!(plan_stalls(&store, "423", &c7, window + 66_000), Some(3));
}

#[test]
fn a_dead_letter_after_progress_gets_a_retry_of_its_own() {
    // F10: the DLQ gives a request one more try per dead finalize, and closes it at the next
    // one without a summary. A dispatch whose finalizes die after posting and committing jobs
    // was closed at its second dead letter although it was progressing. The count starts
    // afresh whenever the cursor moves, so only dead letters without progress in between close
    // the request, and finalizes that keep dying still end it, since the cursor moves at most
    // `jobs_total` times: here each one commits one job and dies (its letter holds the lease),
    // so the request gets one retry per job; the retry after the last one dies without
    // progress, and its letter closes the request.
    let store = new_store();
    let jobs = 4u32;
    ready_request(&store, "421", json!([{}, {}, {}, {}]), T);
    let mut now = T;
    let mut lease = "m0".to_string();
    let mut carried: Option<String> = None;
    let mut answers = Vec::new();
    for seq in 0..=jobs {
        assert!(matches!(
            plan(&store, "421", &lease, now),
            PlanResponse::Ok(_)
        ));
        if seq == 0 {
            reserve(&store, "421", &lease, 0, vec!["k0".into()], None, now + 100);
        }
        if seq < jobs {
            let commit = posted(&format!("k{seq}"), seq, "• job");
            if seq + 1 < jobs {
                reserve(
                    &store,
                    "421",
                    &lease,
                    seq + 1,
                    vec![format!("k{}", seq + 1)],
                    Some(commit),
                    now + 200,
                );
            } else {
                step(
                    &store,
                    &StepRequest {
                        rid: "421".into(),
                        lease_id: lease.clone(),
                        done: Some(commit),
                        flush: true,
                        outcomes: true,
                        ..StepRequest::default()
                    },
                    now + 200,
                );
            }
        }
        // The delivery dies; its dead letter holds the lease (the first finalize's under its
        // message id, a retry's under the lease minted for it).
        now += 70_000;
        let own = match &carried {
            None => lease.clone(),
            Some(_) => format!("dead-{seq}"),
        };
        let answer = dead_letter_answer(&store, "421", carried.as_deref(), &own, now);
        answers.push((
            answer["action"].as_str().unwrap_or("").to_string(),
            answer["gave_up"].as_bool().unwrap_or(false),
        ));
        let Some(next) = answer["lease"].as_str() else {
            break;
        };
        lease = next.to_string();
        carried = Some(lease.clone());
        now += 1_000;
    }
    let retry = ("finalize".to_string(), false);
    let mut expected = vec![retry; jobs as usize];
    expected.push(("none".to_string(), true));
    assert_eq!(answers, expected);
    assert_eq!(
        int(&store, "SELECT cursor FROM requests WHERE id = '421'"),
        4
    );
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '421'"),
        "closed"
    );
}

#[test]
fn a_counted_answer_outlasts_any_number_of_later_letters() {
    // F10: a dispatch whose finalizes each commit one job and die gets one counted retry per
    // job (its letters hold the lease, and the cursor moved in between). `dlq_last` used to keep
    // 8 lines, so the answers to the first letters were dropped; the first letter, delivered
    // again then (a late DLQ delivery), was judged afresh: nobody held a live lease and the
    // latest letter had been counted at this cursor, so the request was given up at job 10 of
    // 12 while the latest retry was queued. Every counted answer is kept now: it gets its retry
    // again, and the request stays open for that retry.
    let store = new_store();
    let jobs: Vec<Value> = (0..12).map(|_| json!({})).collect();
    ready_request(&store, "422", Value::Array(jobs), T);
    let mut now = T;
    let mut lease = "m0".to_string();
    let mut carried: Option<String> = None;
    for seq in 0..10u32 {
        assert!(matches!(
            plan(&store, "422", &lease, now),
            PlanResponse::Ok(_)
        ));
        if seq == 0 {
            reserve(&store, "422", &lease, 0, vec!["k0".into()], None, now + 100);
        }
        reserve(
            &store,
            "422",
            &lease,
            seq + 1,
            vec![format!("k{}", seq + 1)],
            Some(posted(&format!("k{seq}"), seq, "• job")),
            now + 200,
        );
        now += 70_000;
        let own = format!("dead-{seq}");
        let answer = dead_letter_answer(
            &store,
            "422",
            carried.as_deref().or(Some(lease.as_str())),
            &own,
            now,
        );
        assert_eq!(answer["action"], "finalize", "letter {seq}");
        lease = answer["lease"].as_str().expect("a retry lease").to_string();
        carried = Some(lease.clone());
        now += 1_000;
    }
    let record = text(&store, "SELECT dlq_last FROM requests WHERE id = '422'");
    assert_eq!(record.lines().count(), 10, "{record}");
    assert!(record.starts_with("retry dead-0\n"), "{record}");
    // The first letter comes again while the latest retry is queued: one more try, not counted.
    let again = dead_letter(&store, "422", Some("m0"), "dead-0", now + 1_000);
    assert_eq!(again, retry());
    assert_eq!(
        text(&store, "SELECT state FROM requests WHERE id = '422'"),
        "dispatching"
    );
    // The latest retry plans and finishes the dispatch.
    assert!(matches!(
        plan(&store, "422", &lease, now + 2_000),
        PlanResponse::Ok(_)
    ));
    assert_eq!(
        int(&store, "SELECT cursor FROM requests WHERE id = '422'"),
        10
    );
}

#[test]
fn an_undone_admission_gives_the_budget_back_to_the_day_it_charged() {
    // Design 2.7 + F3: `/admit` charges the daily budget of the day it runs, and an undo used
    // to give it back to the day of the interaction's creation. An interaction created at
    // 23:59:58.5 UTC and admitted at 00:00:00.8, then undone, left yesterday at -3 sources and
    // today at +3 for a request that no longer exists.
    let store = new_store();
    let midnight = T + 12 * 3_600_000; // START_MS is 12:00 UTC.
    let mut req = admit_req(
        "430",
        RequestKind::Post,
        vec![
            page(0, "https://a.com/1"),
            page(1, "https://b.com/1"),
            page(2, "https://c.com/1"),
        ],
    );
    req.created_ms = midnight - 1_500;
    assert!(matches!(
        admit(&store, &req, midnight + 800),
        AdmitResponse::Admitted { .. }
    ));
    let undo: AbortResponse = call(
        &store,
        "abort_admission",
        &AbortAdmission {
            id: "430".into(),
            ..AbortAdmission::default()
        },
        midnight + 2_800,
    );
    assert!(!undo.kept);
    let budget = |sql: &str| -> Vec<Vec<SqlValue>> { store.sql().exec(sql, &[]).unwrap().rows };
    assert_eq!(
        budget("SELECT day, sources, rows_est FROM budget ORDER BY day"),
        vec![vec![
            SqlValue::Text("2026-11-25".into()),
            SqlValue::Integer(0),
            SqlValue::Integer(0)
        ]]
    );
    // The same for a trusted member (no rate stamp): the admission time is kept with the
    // request.
    let mut trusted = req.clone();
    trusted.id = "431".into();
    trusted.trusted = true;
    assert!(matches!(
        admit(&store, &trusted, midnight + 900),
        AdmitResponse::Admitted { .. }
    ));
    call::<_, AbortResponse>(
        &store,
        "abort_admission",
        &AbortAdmission {
            id: "431".into(),
            ..AbortAdmission::default()
        },
        midnight + 3_000,
    );
    assert_eq!(
        budget("SELECT day, sources, rows_est FROM budget ORDER BY day"),
        vec![vec![
            SqlValue::Text("2026-11-25".into()),
            SqlValue::Integer(0),
            SqlValue::Integer(0)
        ]]
    );
}

#[test]
fn an_undo_of_a_request_admitted_by_older_code_never_leaves_a_negative_budget() {
    // A request admitted by code that kept no admission time: the undo uses its rate stamp's
    // time, else the interaction's creation. A day that has no row (the share went to
    // another day) gets none below 0: the meters are clamped on insert as on update.
    let store = new_store();
    let midnight = T + 12 * 3_600_000;
    let mut req = admit_req("432", RequestKind::Post, vec![page(0, "https://a.com/1")]);
    req.created_ms = midnight - 1_500;
    admit(&store, &req, midnight + 800);
    let mut trusted = admit_req("433", RequestKind::Post, vec![page(0, "https://b.com/1")]);
    trusted.created_ms = midnight - 1_500;
    trusted.trusted = true;
    trusted.user_id = "43".into();
    admit(&store, &trusted, midnight + 900);
    store
        .sql()
        .exec("UPDATE requests SET admitted_ms = NULL", &[])
        .unwrap();
    for id in ["432", "433"] {
        call::<_, AbortResponse>(
            &store,
            "abort_admission",
            &AbortAdmission {
                id: id.into(),
                ..AbortAdmission::default()
            },
            midnight + 3_000,
        );
    }
    // 432's stamp told the day it charged; 433 (no stamp) falls back to the creation, the day
    // before, which has no row: that row stays at 0, and today keeps 433's share.
    let rows = store
        .sql()
        .exec(
            "SELECT day, sources, rows_est FROM budget ORDER BY day",
            &[],
        )
        .unwrap()
        .rows;
    assert_eq!(
        rows,
        vec![
            vec![
                SqlValue::Text("2026-11-24".into()),
                SqlValue::Integer(0),
                SqlValue::Integer(0)
            ],
            vec![
                SqlValue::Text("2026-11-25".into()),
                SqlValue::Integer(1),
                SqlValue::Integer(22)
            ],
        ]
    );
}
