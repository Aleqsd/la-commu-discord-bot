-- The Store database the deployed code (01b8dfe, schema v1) leaves when a finalize
-- delivery posts job 0, commits it with job 1's reservation, posts job 1 and dies before that
-- commit (dropped at its next Store call): request rj dispatching, cursor 1, plan_open 1,
-- plan_cursor 0, cursor_crashes 0. Written by that code's own flows (queue simulator).
-- now_ms=1795521600005
-- rj=1574756469964800001
-- finalize_id=msg-3
-- finalize_body={"t":"finalize","v":1,"rid":"1574756469964800001","stalls":0}
CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE history (key TEXT PRIMARY KEY, state INTEGER NOT NULL, owner TEXT, created_ms INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE rate_stamps (id INTEGER PRIMARY KEY, user_id TEXT NOT NULL, stamp_ms INTEGER NOT NULL);
CREATE TABLE requests (id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK (kind IN ('post','preview','probe')), guild_id TEXT NOT NULL, user_id TEXT NOT NULL, app_id TEXT NOT NULL, token TEXT NOT NULL, created_ms INTEGER NOT NULL, stamp_id INTEGER, pre_issues TEXT NOT NULL, sources_total INTEGER NOT NULL, sources_ended INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL, jobs_found INTEGER NOT NULL DEFAULT 0, jobs_total INTEGER NOT NULL DEFAULT 0, cursor INTEGER NOT NULL DEFAULT 0, outcomes TEXT NOT NULL DEFAULT '', lease_id TEXT, lease_until INTEGER NOT NULL DEFAULT 0, plan_open INTEGER NOT NULL DEFAULT 0, plan_cursor INTEGER NOT NULL DEFAULT -1, cursor_crashes INTEGER NOT NULL DEFAULT 0, interim_sent INTEGER NOT NULL DEFAULT 0, dlq_finalizes INTEGER NOT NULL DEFAULT 0, closed_ms INTEGER) WITHOUT ROWID;
CREATE TABLE sources (request_id TEXT NOT NULL, idx INTEGER NOT NULL, url TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('page','image')), host_key TEXT NOT NULL, status TEXT NOT NULL, claimed_by INTEGER, fetch_starts INTEGER NOT NULL DEFAULT 0, parse_starts INTEGER NOT NULL DEFAULT 0, issues TEXT NOT NULL DEFAULT '[]', retryable INTEGER NOT NULL DEFAULT 0, job_count INTEGER NOT NULL DEFAULT 0, jobs TEXT, PRIMARY KEY (request_id, idx)) WITHOUT ROWID;
CREATE TABLE pages (request_id TEXT NOT NULL, idx INTEGER NOT NULL, body BLOB NOT NULL, PRIMARY KEY (request_id, idx)) WITHOUT ROWID;
CREATE TABLE channels (guild_id TEXT NOT NULL, team TEXT NOT NULL, channel_id TEXT NOT NULL, name TEXT NOT NULL, verified_ms INTEGER NOT NULL, PRIMARY KEY (guild_id, team)) WITHOUT ROWID;
CREATE TABLE budget (day TEXT PRIMARY KEY, sources INTEGER NOT NULL DEFAULT 0, rows_est INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
CREATE INDEX rate_stamps_user ON rate_stamps(user_id, stamp_ms);
CREATE INDEX requests_created ON requests(created_ms);
INSERT INTO meta(k, v) VALUES ('gc_day', '2026-11-24');
INSERT INTO meta(k, v) VALUES ('schema_version', '1');
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/rj0', 1, NULL, 1795521600002);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/rj1', 0, '1574756469964800001:1', 1795521600004);
INSERT INTO rate_stamps(id, user_id, stamp_ms) VALUES (1, '42', 1795521600000);
INSERT INTO requests(id, kind, guild_id, user_id, app_id, token, created_ms, stamp_id, pre_issues, sources_total, sources_ended, state, jobs_found, jobs_total, cursor, outcomes, lease_id, lease_until, plan_open, plan_cursor, cursor_crashes, interim_sent, dlq_finalizes, closed_ms) VALUES ('1574756469964800001', 'post', '123', '42', '77', 'itok', 1795521600000, 1, '[]', 1, 1, 'dispatching', 3, 3, 1, '{"s":0,"p":1,"l":"• Rj 0 @ Pixel Forge → <#1>"}
', 'msg-3', 1795521780004, 1, 0, 0, 0, 0, NULL);
INSERT INTO sources(request_id, idx, url, kind, host_key, status, claimed_by, fetch_starts, parse_starts, issues, retryable, job_count, jobs) VALUES ('1574756469964800001', 0, 'https://cdn.example.com/rj.png', 'image', '', 'done', -1, 0, 1, '[]', 0, 3, '[{"company_name":"Pixel Forge","job_title":"Rj 0","job_url":"https://jobs.example.com/rj0","shared_link":false,"source_url":"https://cdn.example.com/rj.png","team":"art"},{"company_name":"Pixel Forge","job_title":"Rj 1","job_url":"https://jobs.example.com/rj1","shared_link":false,"source_url":"https://cdn.example.com/rj.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"Rj 2","job_url":"https://jobs.example.com/rj2","shared_link":false,"source_url":"https://cdn.example.com/rj.png","team":"art"}]');
INSERT INTO channels(guild_id, team, channel_id, name, verified_ms) VALUES ('123', 'art', '1', 'art-jobs', 1795521600003);
INSERT INTO channels(guild_id, team, channel_id, name, verified_ms) VALUES ('123', 'dev', '2', 'dev-jobs', 1795521600005);
INSERT INTO budget(day, sources, rows_est) VALUES ('2026-11-24', 1, 33);
