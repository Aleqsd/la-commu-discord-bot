//! F4 (source phase 1) and F12 (admin and probes): the page record, links and labels reaching
//! the prompt, degraded caps, a stored page skipping the refetch, STR-09/N10, and the probes
//! running the real F4/F5 path (CLI-33, CLI-34, P4, M1, design 5.3.8, F12).

mod common;

use common::world::*;
use la_commu_core::flow::admin;
use la_commu_core::flow::fetch_phase::PageRecord;
use la_commu_core::http::{AdminRoute, HttpReply};
use la_commu_core::io::Sql;
use la_commu_core::queue_msg::Message;
use la_commu_core::store_api::{Phase, SourceStart, StoreClient};
use serde_json::{json, Value};

const CAREERS: &str = "https://studio.example.com/careers";

fn record(w: &World, rid: &str, idx: u32) -> PageRecord {
    let ctx = w.ctx();
    let raw = run(&w.clock, StoreClient::new(&ctx.store).get_page(rid, idx))
        .unwrap()
        .unwrap();
    serde_json::from_slice(&raw).unwrap()
}

/// Delivers the first queued message of type `t`.
fn deliver(w: &World, t: &str) {
    let id = {
        let pending = w.queues.pending.borrow();
        pending
            .iter()
            .find(|q| q.body.contains(&format!("\"t\":\"{t}\"")))
            .unwrap()
            .id
            .clone()
    };
    for q in w.queues.pending.borrow_mut().iter_mut() {
        if q.id == id {
            q.due_ms = 0;
        }
    }
    w.step();
}

#[test]
fn page_links_reach_prompt() {
    // CLI-33: the links found in phase 1 are in the phase-2 prompt, job-looking ones first.
    let w = World::new();
    w.serve_html(
        CAREERS,
        "<main><p>Senior Game Designer, Lyon</p>\
         <a href=\"/about\">About us</a>\
         <a href=\"https://jobs.lever.co/studio/42\">Senior Game Designer</a></main>",
    );
    w.openai.push(openai_jobs(json!([])));
    let (id, _) = w.post(CAREERS);
    deliver(&w, "fetch");
    let rec = record(&w, &id, 0);
    assert_eq!(rec.final_url, CAREERS);
    assert_eq!(
        rec.text,
        "Senior Game Designer, Lyon\nAbout us\nSenior Game Designer"
    );
    assert_eq!(
        rec.https_links,
        [
            "https://studio.example.com/about",
            "https://jobs.lever.co/studio/42"
        ]
    );
    assert!(rec.notes.is_empty() && rec.debug.is_none());
    assert!(w.logs.contains(&format!("🌐 Parsing job page: {CAREERS}")));
    assert!(w
        .logs
        .contains(&format!("✅ Extracted text and 2 link(s) from {CAREERS}")));
    deliver(&w, "parse");
    let prompt = &w.openai.prompts()[0];
    let expected = format!(
        "Parse every distinct job posting present in the following page copy. Return the JSON object {{\"jobs\": [...]}} with one dictionary per job.\nSource URL: {CAREERS}\n{}\nSenior Game Designer, Lyon\nAbout us\nSenior Game Designer\n{}- https://jobs.lever.co/studio/42 | link text: Senior Game Designer\n- https://studio.example.com/about | link text: About us\n",
        "-".repeat(40),
        la_commu_core::links::LINKS_SECTION_HEADER
    );
    assert_eq!(prompt, &expected);
}

#[test]
fn link_texts_reach_prompt() {
    // CLI-34: labels pass through unchanged (first named anchor, title, aria-label).
    let w = World::new();
    w.serve_html(
        CAREERS,
        "<p>Jobs</p><a href=\"https://x.com/a\" title=\"Title label\"></a><a href=\"https://x.com/b\" aria-label=\"Aria label\"></a><a href=\"https://x.com/c\"></a>",
    );
    let (_, _) = w.post(CAREERS);
    deliver(&w, "fetch");
    deliver(&w, "parse");
    let prompt = &w.openai.prompts()[0];
    assert!(prompt.contains("- https://x.com/a | link text: Title label\n"));
    assert!(prompt.contains("- https://x.com/b | link text: Aria label\n"));
    assert!(prompt.ends_with("- https://x.com/c\n"));
}

#[test]
fn fetch_failure_and_empty_text_give_str_09() {
    let w = World::new();
    w.serve_html(CAREERS, "<script>only script</script>");
    let (id, _) = w.post(&format!("{CAREERS} https://down.example.com/x"));
    w.drain();
    let issues: Vec<String> = serde_json::from_str(&w.store.text(&format!(
        "SELECT issues FROM sources WHERE request_id = '{id}' AND idx = 0"
    )))
    .unwrap();
    assert_eq!(issues, [format!("Couldn't fetch content from {CAREERS}")]);
    assert!(w
        .logs
        .contains(&format!("⚠️ Empty text after parsing {CAREERS}")));
    let card = w.last_patch().unwrap();
    assert_eq!(
        card["embeds"][0]["fields"][0]["value"],
        format!("Couldn't fetch content from {CAREERS}\nCouldn't fetch content from https://down.example.com/x")
    );
    assert!(w.openai.requests.borrow().is_empty());
}

#[test]
fn degrade_follows_fetch_starts() {
    // P4: each crashed fetch delivery halves, then quarters the caps (MAX_SCRAPE_BYTES too).
    let w = World::with_config(test_config(&[("MAX_SCRAPE_BYTES", "4000")]));
    w.serve_html(CAREERS, &format!("<p>{}</p>", "x".repeat(3_000)));
    let (id, _) = w.post(CAREERS);
    // Two deliveries crashed before finishing: fetch_starts = 2.
    let ctx = w.ctx();
    for _ in 0..2 {
        run(
            &w.clock,
            StoreClient::new(&ctx.store).source_start(&SourceStart {
                rid: id.clone(),
                idx: 0,
                phase: Phase::Fetch,
                max_phase_ms: 60_000,
                lanes: 2,
                jobs_max: 100,
            }),
        )
        .unwrap();
    }
    deliver(&w, "fetch");
    assert!(w
        .logs
        .contains(&format!("✂️ Stopped reading {CAREERS} at 1000 bytes")));
    assert_eq!(record(&w, &id, 0).text.len(), 1000 - 3);
}

#[test]
fn page_stored_skips_the_refetch() {
    // F4 step 1: a redelivery after the PUT only re-sends `parse`.
    let w = World::new();
    w.serve_html(CAREERS, "<p>Job</p>");
    let (_, _) = w.post(CAREERS);
    let fetch = w
        .queues
        .pending
        .borrow()
        .iter()
        .find(|q| q.body.contains("\"t\":\"fetch\""))
        .unwrap()
        .clone();
    deliver(&w, "fetch");
    assert_eq!(w.pages.urls().len(), 1);
    // The same message again (the ack was lost).
    w.queues.pending.borrow_mut().push_back(fetch);
    w.queues.clear_sent();
    deliver(&w, "fetch");
    assert_eq!(w.pages.urls().len(), 1);
    assert!(matches!(
        w.queues.sent_messages().as_slice(),
        [Message::Parse { attempt: 1, .. }]
    ));
}

#[test]
fn cap_note_reaches_the_issues() {
    // 5.4, STR-N10: a tag cap stops the scan; the note comes before the outcome issue.
    let w = World::with_config(test_config(&[("EXTRACT_MAX_TAGS", "20")]));
    let body: String = (0..50).map(|i| format!("<p>line {i}</p>")).collect();
    w.serve_html(CAREERS, &body);
    w.openai.push(openai_jobs(json!([])));
    let (id, _) = w.post(CAREERS);
    w.drain();
    let issues: Vec<String> = serde_json::from_str(&w.store.text(&format!(
        "SELECT issues FROM sources WHERE request_id = '{id}'"
    )))
    .unwrap();
    assert_eq!(
        issues,
        [
            format!(
                "Only part of {CAREERS} could be read; jobs further down the page may be missing."
            ),
            format!("Couldn't parse job details from {CAREERS}"),
        ]
    );
    assert!(w.logs.lines().iter().any(|l| l.starts_with(&format!(
        "✂️ Stopped parsing {CAREERS} after 20 tags at byte "
    ))));
}

#[test]
fn missing_page_record_is_an_internal_error() {
    // F5 step 2: a 404 for an active page source → STR-N3.
    let w = World::new();
    w.serve_html(CAREERS, "<p>Job</p>");
    let (id, _) = w.post(CAREERS);
    deliver(&w, "fetch");
    w.store
        .store
        .sql()
        .exec(&format!("DELETE FROM pages WHERE request_id = '{id}'"), &[])
        .unwrap();
    w.drain();
    assert!(w.last_patch().unwrap().to_string().contains(&format!(
        "Couldn't process {CAREERS} because of an internal error."
    )));
}

fn admin_call(w: &World, route: AdminRoute, query: &str, body: &str) -> (u16, Value) {
    let ctx = w.ctx();
    let reply: HttpReply = run(
        &w.clock,
        admin::handle(&ctx, route, query, body.as_bytes(), "0123456789abcdef"),
    );
    let v = serde_json::from_str(&reply.body).unwrap_or(Value::String(reply.body.clone()));
    (reply.status, v)
}

#[test]
fn probes_run_the_real_path_with_canned_openai() {
    // F12: a synthetic page and a real (fake) page, canned OpenAI, debug data kept.
    let w = World::new();
    // The real page arrives in 3 chunks; the debug data counts them (design 5.1, M1).
    let mut served = html("<p>Probe page</p><a href=\"/jobs/1\">One</a>");
    let body = served.chunks.remove(0);
    served.chunks = body.chunks(15).map(<[u8]>::to_vec).collect();
    assert_eq!(served.chunks.len(), 3);
    w.pages.serve(CAREERS, served);
    let (status, v) = admin_call(
        &w,
        AdminRoute::Probe,
        "",
        r#"{"pages": [{"synthetic": "dense"}, "https://studio.example.com/careers"], "openai": "canned", "accept_encoding": "identity"}"#,
    );
    assert_eq!(status, 200);
    assert_eq!(v["id"], "probe-0123456789abcdef");
    w.drain();
    assert!(w.openai.requests.borrow().is_empty());
    assert!(w.discord.requests.borrow().is_empty());
    assert!(w
        .pages
        .requests
        .borrow()
        .iter()
        .all(|r| r.identity_encoding));
    assert!(w
        .logs
        .contains("📚 probe probe-0123456789abcdef: jobs=6 issues="));
    let (status, view) = admin_call(
        &w,
        AdminRoute::ProbeGet("probe-0123456789abcdef".into()),
        "",
        "",
    );
    assert_eq!(status, 200);
    assert_eq!(view["sources"][0]["url"], "synthetic:dense");
    assert_eq!(view["sources"][0]["job_count"], 3);
    assert_eq!(view["sources"][1]["jobs"][0]["source_url"], CAREERS);
    let debug = &view["pages"][1]["record"]["debug"];
    assert_eq!(debug["links"][0], "https://studio.example.com/jobs/1");
    assert!(debug["kept_tags"].as_u64().unwrap() > 0);
    assert_eq!(debug["chunks"], 3);
    assert_eq!(debug["bytes"], 42);
    // A synthetic page is generated in-process: no stream.
    assert_eq!(view["pages"][0]["record"]["debug"]["chunks"], 0);
    assert!(
        view["pages"][0]["record"]["debug"]["bytes"]
            .as_u64()
            .unwrap()
            >= 3_000_000
    );
    assert_eq!(
        admin_call(&w, AdminRoute::ProbeGet("probe-none".into()), "", "").0,
        404
    );
    assert_eq!(
        admin_call(&w, AdminRoute::Probe, "", r#"{"pages": []}"#).0,
        400
    );
    assert_eq!(
        admin_call(
            &w,
            AdminRoute::Probe,
            "",
            r#"{"pages": ["https://a.com"], "openai": "free"}"#
        )
        .0,
        400
    );
}

#[test]
fn admin_history_and_cpu_routes() {
    let w = World::new();
    let (status, v) = admin_call(
        &w,
        AdminRoute::HistoryImport,
        "",
        "https://a.com/1\r\nhttps://a.com/2\n\nhttps://a.com/1\n",
    );
    assert_eq!(
        (status, v.clone()),
        (200, json!({"received": 3, "unique": 2, "upserted": 2}))
    );
    assert!(w.logs.contains("🗄️ History import: 3 line(s), 2 upserted"));
    let (_, v) = admin_call(&w, AdminRoute::HistoryCount, "", "");
    assert_eq!(v, json!({"posted": 2, "reserved": 0}));
    let (status, text) = admin_call(&w, AdminRoute::HistoryExport, "", "");
    assert_eq!(
        (status, text),
        (
            200,
            Value::String("https://a.com/1\nhttps://a.com/2\n".into())
        )
    );
    let (_, v) = admin_call(
        &w,
        AdminRoute::HistoryDelete,
        "key=https%3A%2F%2Fa.com%2F1",
        "",
    );
    assert_eq!(v, json!({"deleted": true}));
    assert_eq!(admin_call(&w, AdminRoute::HistoryDelete, "", "").0, 400);
    let (_, v) = admin_call(&w, AdminRoute::Requests, "", "");
    assert_eq!(
        v,
        json!({"collecting": 0, "ready": 0, "dispatching": 0, "closed_24h": 0})
    );
    for place in ["http", "queue", "do"] {
        let (status, _) = admin_call(
            &w,
            AdminRoute::ProbeCpu,
            "",
            &format!(r#"{{"iterations": 1000, "where": "{place}"}}"#),
        );
        assert_eq!(status, 200, "{place}");
    }
    assert!(matches!(
        w.queues.sent_messages().as_slice(),
        [Message::CpuProbe {
            iterations: 1000,
            ..
        }]
    ));
    w.drain();
    assert!(w.logs.contains("🧪 CPU probe of 1000 iterations done"));
    w.store.down.set(true);
    assert_eq!(admin_call(&w, AdminRoute::HistoryCount, "", "").0, 503);
}
