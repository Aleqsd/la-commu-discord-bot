-- The Store database as b85eb3d (schema v2) leaves it: written by that code's own routes
-- and flows (queue simulator), then dumped table by table. ba dispatching, handed over to its
-- continuation (28 of 40 posted); bs dispatching after three rate-limited handovers counted at
-- the cursor (stalls 3), its continuation queued; bc dispatching under msg-901 with three busy
-- copies queued; bd dispatching after nine counted dead-letter retries, one per job, its latest
-- retry queued; br ready; bk collecting. The history holds the synthetic posted_jobs sample.
-- now_ms=1795522299000
CREATE TABLE meta (k TEXT PRIMARY KEY, v TEXT NOT NULL) WITHOUT ROWID;
CREATE TABLE history (key TEXT PRIMARY KEY, state INTEGER NOT NULL, owner TEXT, created_ms INTEGER NOT NULL) WITHOUT ROWID;
CREATE TABLE rate_stamps (id INTEGER PRIMARY KEY, user_id TEXT NOT NULL, stamp_ms INTEGER NOT NULL);
CREATE TABLE requests (id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK (kind IN ('post','preview','probe')), guild_id TEXT NOT NULL, user_id TEXT NOT NULL, app_id TEXT NOT NULL, token TEXT NOT NULL, created_ms INTEGER NOT NULL, stamp_id INTEGER, pre_issues TEXT NOT NULL, sources_total INTEGER NOT NULL, sources_ended INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL, jobs_found INTEGER NOT NULL DEFAULT 0, jobs_total INTEGER NOT NULL DEFAULT 0, cursor INTEGER NOT NULL DEFAULT 0, outcomes TEXT NOT NULL DEFAULT '', lease_id TEXT, lease_until INTEGER NOT NULL DEFAULT 0, plan_open INTEGER NOT NULL DEFAULT 0, plan_cursor INTEGER NOT NULL DEFAULT -1, cursor_crashes INTEGER NOT NULL DEFAULT 0, interim_sent INTEGER NOT NULL DEFAULT 0, dlq_finalizes INTEGER NOT NULL DEFAULT 0, closed_ms INTEGER, lease_prev TEXT, dlq_last TEXT, died_cursor INTEGER NOT NULL DEFAULT -1, stalls INTEGER NOT NULL DEFAULT 0, stall_cursor INTEGER NOT NULL DEFAULT -1, admitted_ms INTEGER) WITHOUT ROWID;
CREATE TABLE sources (request_id TEXT NOT NULL, idx INTEGER NOT NULL, url TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('page','image')), host_key TEXT NOT NULL, status TEXT NOT NULL, claimed_by INTEGER, fetch_starts INTEGER NOT NULL DEFAULT 0, parse_starts INTEGER NOT NULL DEFAULT 0, issues TEXT NOT NULL DEFAULT '[]', retryable INTEGER NOT NULL DEFAULT 0, job_count INTEGER NOT NULL DEFAULT 0, jobs TEXT, PRIMARY KEY (request_id, idx)) WITHOUT ROWID;
CREATE TABLE pages (request_id TEXT NOT NULL, idx INTEGER NOT NULL, body BLOB NOT NULL, PRIMARY KEY (request_id, idx)) WITHOUT ROWID;
CREATE TABLE channels (guild_id TEXT NOT NULL, team TEXT NOT NULL, channel_id TEXT NOT NULL, name TEXT NOT NULL, verified_ms INTEGER NOT NULL, PRIMARY KEY (guild_id, team)) WITHOUT ROWID;
CREATE TABLE budget (day TEXT PRIMARY KEY, sources INTEGER NOT NULL DEFAULT 0, rows_est INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
CREATE INDEX rate_stamps_user ON rate_stamps(user_id, stamp_ms);
CREATE INDEX requests_created ON requests(created_ms);
INSERT INTO meta(k, v) VALUES ('gc_day', '2026-11-24');
INSERT INTO meta(k, v) VALUES ('lease_seq', '16');
INSERT INTO meta(k, v) VALUES ('schema_version', '2');
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://cdn.example.com/poster.png|pixel forge|concept artist', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/Env', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/0', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/1', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/10', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/11', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/12', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/13', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/14', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/15', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/16', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/17', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/18', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/19', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/2', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/20', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/21', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/22', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/23', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/24', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/25', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/26', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/3', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/4', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/5', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/6', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/7', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/8', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/ba/9', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/bd/0', 1, NULL, 1795521660000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/bd/1', 1, NULL, 1795521660000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/bd/2', 1, NULL, 1795521731000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/bd/3', 1, NULL, 1795521802000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/bd/4', 1, NULL, 1795521873000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/bd/5', 1, NULL, 1795521944000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/bd/6', 1, NULL, 1795522015000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/bd/7', 1, NULL, 1795522086000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/bd/8', 1, NULL, 1795522157000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/bd/9', 0, '1574756721623040004:9', 1795522228000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/bs/0', 0, '1574756469964800002:0', 1795521660000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/env', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://jobs.example.com/padded', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://studio.com/careers|voxel labs|senior 3d artist', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://studio.example.com/careers/old-role', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('https://www.studio.example.com/careers', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('voxel labs|environment artist|art', 1, NULL, 1795521600000);
INSERT INTO history(key, state, owner, created_ms) VALUES ('|voxel labs|environment artist', 1, NULL, 1795521600000);
INSERT INTO rate_stamps(id, user_id, stamp_ms) VALUES (1, '42', 1795521600000);
INSERT INTO rate_stamps(id, user_id, stamp_ms) VALUES (2, '42', 1795521600000);
INSERT INTO rate_stamps(id, user_id, stamp_ms) VALUES (3, '43', 1795521660000);
INSERT INTO rate_stamps(id, user_id, stamp_ms) VALUES (4, '44', 1795521660000);
INSERT INTO rate_stamps(id, user_id, stamp_ms) VALUES (5, '45', 1795522299000);
INSERT INTO rate_stamps(id, user_id, stamp_ms) VALUES (6, '46', 1795522299000);
INSERT INTO requests(id, kind, guild_id, user_id, app_id, token, created_ms, stamp_id, pre_issues, sources_total, sources_ended, state, jobs_found, jobs_total, cursor, outcomes, lease_id, lease_until, plan_open, plan_cursor, cursor_crashes, interim_sent, dlq_finalizes, closed_ms, lease_prev, dlq_last, died_cursor, stalls, stall_cursor, admitted_ms) VALUES ('1574756469964800001', 'post', '123', '42', '77', 'itok', 1795521600000, 1, '[]', 1, 1, 'dispatching', 40, 40, 27, '{"s":0,"p":1,"l":"• ba 0 @ Pixel Forge → <#1>"}
{"s":1,"p":1,"l":"• ba 1 @ Pixel Forge → <#2>"}
{"s":2,"p":1,"l":"• ba 2 @ Pixel Forge → <#1>"}
{"s":3,"p":1,"l":"• ba 3 @ Pixel Forge → <#2>"}
{"s":4,"p":1,"l":"• ba 4 @ Pixel Forge → <#1>"}
{"s":5,"p":1,"l":"• ba 5 @ Pixel Forge → <#2>"}
{"s":6,"p":1,"l":"• ba 6 @ Pixel Forge → <#1>"}
{"s":7,"p":1,"l":"• ba 7 @ Pixel Forge → <#2>"}
{"s":8,"p":1,"l":"• ba 8 @ Pixel Forge → <#1>"}
{"s":9,"p":1,"l":"• ba 9 @ Pixel Forge → <#2>"}
{"s":10,"p":1,"l":"• ba 10 @ Pixel Forge → <#1>"}
{"s":11,"p":1,"l":"• ba 11 @ Pixel Forge → <#2>"}
{"s":12,"p":1,"l":"• ba 12 @ Pixel Forge → <#1>"}
{"s":13,"p":1,"l":"• ba 13 @ Pixel Forge → <#2>"}
{"s":14,"p":1,"l":"• ba 14 @ Pixel Forge → <#1>"}
{"s":15,"p":1,"l":"• ba 15 @ Pixel Forge → <#2>"}
{"s":16,"p":1,"l":"• ba 16 @ Pixel Forge → <#1>"}
{"s":17,"p":1,"l":"• ba 17 @ Pixel Forge → <#2>"}
{"s":18,"p":1,"l":"• ba 18 @ Pixel Forge → <#1>"}
{"s":19,"p":1,"l":"• ba 19 @ Pixel Forge → <#2>"}
{"s":20,"p":1,"l":"• ba 20 @ Pixel Forge → <#1>"}
{"s":21,"p":1,"l":"• ba 21 @ Pixel Forge → <#2>"}
{"s":22,"p":1,"l":"• ba 22 @ Pixel Forge → <#1>"}
{"s":23,"p":1,"l":"• ba 23 @ Pixel Forge → <#2>"}
{"s":24,"p":1,"l":"• ba 24 @ Pixel Forge → <#1>"}
{"s":25,"p":1,"l":"• ba 25 @ Pixel Forge → <#2>"}
{"s":26,"p":1,"l":"• ba 26 @ Pixel Forge → <#1>"}
', 'cont-1', 1795521780000, 0, 0, 0, 0, 0, NULL, 'msg-3', NULL, -1, 0, -1, 1795521600000);
INSERT INTO requests(id, kind, guild_id, user_id, app_id, token, created_ms, stamp_id, pre_issues, sources_total, sources_ended, state, jobs_found, jobs_total, cursor, outcomes, lease_id, lease_until, plan_open, plan_cursor, cursor_crashes, interim_sent, dlq_finalizes, closed_ms, lease_prev, dlq_last, died_cursor, stalls, stall_cursor, admitted_ms) VALUES ('1574756469964800002', 'post', '123', '42', '77', 'itok', 1795521600000, 2, '[]', 1, 1, 'dispatching', 2, 2, 0, '', 'cont-4', 1795521840000, 0, 0, 0, 0, 0, NULL, 'cont-3', NULL, -1, 3, 0, 1795521600000);
INSERT INTO requests(id, kind, guild_id, user_id, app_id, token, created_ms, stamp_id, pre_issues, sources_total, sources_ended, state, jobs_found, jobs_total, cursor, outcomes, lease_id, lease_until, plan_open, plan_cursor, cursor_crashes, interim_sent, dlq_finalizes, closed_ms, lease_prev, dlq_last, died_cursor, stalls, stall_cursor, admitted_ms) VALUES ('1574756721623040003', 'post', '123', '43', '77', 'tok-1574756721623040003', 1795521660000, 3, '[]', 1, 1, 'dispatching', 2, 2, 0, '', 'msg-901', 1795521840000, 1, 0, 0, 0, 0, NULL, NULL, NULL, -1, 0, -1, 1795521660000);
INSERT INTO requests(id, kind, guild_id, user_id, app_id, token, created_ms, stamp_id, pre_issues, sources_total, sources_ended, state, jobs_found, jobs_total, cursor, outcomes, lease_id, lease_until, plan_open, plan_cursor, cursor_crashes, interim_sent, dlq_finalizes, closed_ms, lease_prev, dlq_last, died_cursor, stalls, stall_cursor, admitted_ms) VALUES ('1574756721623040004', 'post', '123', '44', '77', 'tok-1574756721623040004', 1795521660000, 4, '[]', 1, 1, 'dispatching', 12, 12, 9, '{"s":0,"p":1,"l":"• bd 0"}
{"s":1,"p":1,"l":"• bd 1"}
{"s":2,"p":1,"l":"• bd 2"}
{"s":3,"p":1,"l":"• bd 3"}
{"s":4,"p":1,"l":"• bd 4"}
{"s":5,"p":1,"l":"• bd 5"}
{"s":6,"p":1,"l":"• bd 6"}
{"s":7,"p":1,"l":"• bd 7"}
{"s":8,"p":1,"l":"• bd 8"}
', NULL, 0, 1, 8, 0, 0, 1, NULL, NULL, 'retry dead-1
retry dead-2
retry dead-3
retry dead-4
retry dead-5
retry dead-6
retry dead-7
retry dead-8', 8, 0, -1, 1795521660000);
INSERT INTO requests(id, kind, guild_id, user_id, app_id, token, created_ms, stamp_id, pre_issues, sources_total, sources_ended, state, jobs_found, jobs_total, cursor, outcomes, lease_id, lease_until, plan_open, plan_cursor, cursor_crashes, interim_sent, dlq_finalizes, closed_ms, lease_prev, dlq_last, died_cursor, stalls, stall_cursor, admitted_ms) VALUES ('1574759401783296005', 'post', '123', '45', '77', 'tok-1574759401783296005', 1795522299000, 5, '[]', 1, 1, 'ready', 1, 1, 0, '', NULL, 0, 0, -1, 0, 0, 0, NULL, NULL, NULL, -1, 0, -1, 1795522299000);
INSERT INTO requests(id, kind, guild_id, user_id, app_id, token, created_ms, stamp_id, pre_issues, sources_total, sources_ended, state, jobs_found, jobs_total, cursor, outcomes, lease_id, lease_until, plan_open, plan_cursor, cursor_crashes, interim_sent, dlq_finalizes, closed_ms, lease_prev, dlq_last, died_cursor, stalls, stall_cursor, admitted_ms) VALUES ('1574759401783296006', 'post', '123', '46', '77', 'tok-1574759401783296006', 1795522299000, 6, '[]', 1, 0, 'collecting', 0, 0, 0, '', NULL, 0, 0, -1, 0, 0, 0, NULL, NULL, NULL, -1, 0, -1, 1795522299000);
INSERT INTO sources(request_id, idx, url, kind, host_key, status, claimed_by, fetch_starts, parse_starts, issues, retryable, job_count, jobs) VALUES ('1574756469964800001', 0, 'https://cdn.example.com/ba.png', 'image', '', 'done', -1, 0, 1, '[]', 0, 40, '[{"company_name":"Pixel Forge","job_title":"ba 0","job_url":"https://jobs.example.com/ba/0","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 1","job_url":"https://jobs.example.com/ba/1","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 2","job_url":"https://jobs.example.com/ba/2","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 3","job_url":"https://jobs.example.com/ba/3","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 4","job_url":"https://jobs.example.com/ba/4","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 5","job_url":"https://jobs.example.com/ba/5","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 6","job_url":"https://jobs.example.com/ba/6","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 7","job_url":"https://jobs.example.com/ba/7","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 8","job_url":"https://jobs.example.com/ba/8","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 9","job_url":"https://jobs.example.com/ba/9","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 10","job_url":"https://jobs.example.com/ba/10","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 11","job_url":"https://jobs.example.com/ba/11","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 12","job_url":"https://jobs.example.com/ba/12","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 13","job_url":"https://jobs.example.com/ba/13","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 14","job_url":"https://jobs.example.com/ba/14","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 15","job_url":"https://jobs.example.com/ba/15","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 16","job_url":"https://jobs.example.com/ba/16","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 17","job_url":"https://jobs.example.com/ba/17","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 18","job_url":"https://jobs.example.com/ba/18","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 19","job_url":"https://jobs.example.com/ba/19","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 20","job_url":"https://jobs.example.com/ba/20","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 21","job_url":"https://jobs.example.com/ba/21","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 22","job_url":"https://jobs.example.com/ba/22","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 23","job_url":"https://jobs.example.com/ba/23","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 24","job_url":"https://jobs.example.com/ba/24","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 25","job_url":"https://jobs.example.com/ba/25","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 26","job_url":"https://jobs.example.com/ba/26","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 27","job_url":"https://jobs.example.com/ba/27","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 28","job_url":"https://jobs.example.com/ba/28","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 29","job_url":"https://jobs.example.com/ba/29","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 30","job_url":"https://jobs.example.com/ba/30","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 31","job_url":"https://jobs.example.com/ba/31","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 32","job_url":"https://jobs.example.com/ba/32","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 33","job_url":"https://jobs.example.com/ba/33","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 34","job_url":"https://jobs.example.com/ba/34","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 35","job_url":"https://jobs.example.com/ba/35","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 36","job_url":"https://jobs.example.com/ba/36","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 37","job_url":"https://jobs.example.com/ba/37","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"},{"company_name":"Pixel Forge","job_title":"ba 38","job_url":"https://jobs.example.com/ba/38","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"art"},{"company_name":"Pixel Forge","job_title":"ba 39","job_url":"https://jobs.example.com/ba/39","shared_link":false,"source_url":"https://cdn.example.com/ba.png","team":"dev"}]');
INSERT INTO sources(request_id, idx, url, kind, host_key, status, claimed_by, fetch_starts, parse_starts, issues, retryable, job_count, jobs) VALUES ('1574756469964800002', 0, 'https://cdn.example.com/bs.png', 'image', '', 'done', -1, 0, 1, '[]', 0, 2, '[{"company_name":"Pixel Forge","job_title":"bs 0","job_url":"https://jobs.example.com/bs/0","shared_link":false,"source_url":"https://cdn.example.com/bs.png","team":"art"},{"company_name":"Pixel Forge","job_title":"bs 2","job_url":"https://jobs.example.com/bs/2","shared_link":false,"source_url":"https://cdn.example.com/bs.png","team":"art"}]');
INSERT INTO sources(request_id, idx, url, kind, host_key, status, claimed_by, fetch_starts, parse_starts, issues, retryable, job_count, jobs) VALUES ('1574756721623040003', 0, 'https://cdn.example.com/1574756721623040003.png', 'image', '', 'done', -1, 0, 1, '[]', 0, 2, '[{"company_name":"Pixel Forge","job_title":"1574756721623040003 0","job_url":"https://jobs.example.com/1574756721623040003/0","team":"art"},{"company_name":"Pixel Forge","job_title":"1574756721623040003 1","job_url":"https://jobs.example.com/1574756721623040003/1","team":"dev"}]');
INSERT INTO sources(request_id, idx, url, kind, host_key, status, claimed_by, fetch_starts, parse_starts, issues, retryable, job_count, jobs) VALUES ('1574756721623040004', 0, 'https://cdn.example.com/1574756721623040004.png', 'image', '', 'done', -1, 0, 1, '[]', 0, 12, '[{"company_name":"Pixel Forge","job_title":"1574756721623040004 0","job_url":"https://jobs.example.com/1574756721623040004/0","team":"art"},{"company_name":"Pixel Forge","job_title":"1574756721623040004 1","job_url":"https://jobs.example.com/1574756721623040004/1","team":"dev"},{"company_name":"Pixel Forge","job_title":"1574756721623040004 2","job_url":"https://jobs.example.com/1574756721623040004/2","team":"art"},{"company_name":"Pixel Forge","job_title":"1574756721623040004 3","job_url":"https://jobs.example.com/1574756721623040004/3","team":"dev"},{"company_name":"Pixel Forge","job_title":"1574756721623040004 4","job_url":"https://jobs.example.com/1574756721623040004/4","team":"art"},{"company_name":"Pixel Forge","job_title":"1574756721623040004 5","job_url":"https://jobs.example.com/1574756721623040004/5","team":"dev"},{"company_name":"Pixel Forge","job_title":"1574756721623040004 6","job_url":"https://jobs.example.com/1574756721623040004/6","team":"art"},{"company_name":"Pixel Forge","job_title":"1574756721623040004 7","job_url":"https://jobs.example.com/1574756721623040004/7","team":"dev"},{"company_name":"Pixel Forge","job_title":"1574756721623040004 8","job_url":"https://jobs.example.com/1574756721623040004/8","team":"art"},{"company_name":"Pixel Forge","job_title":"1574756721623040004 9","job_url":"https://jobs.example.com/1574756721623040004/9","team":"dev"},{"company_name":"Pixel Forge","job_title":"1574756721623040004 10","job_url":"https://jobs.example.com/1574756721623040004/10","team":"art"},{"company_name":"Pixel Forge","job_title":"1574756721623040004 11","job_url":"https://jobs.example.com/1574756721623040004/11","team":"dev"}]');
INSERT INTO sources(request_id, idx, url, kind, host_key, status, claimed_by, fetch_starts, parse_starts, issues, retryable, job_count, jobs) VALUES ('1574759401783296005', 0, 'https://cdn.example.com/1574759401783296005.png', 'image', '', 'done', -1, 0, 1, '[]', 0, 1, '[{"company_name":"Pixel Forge","job_title":"1574759401783296005 0","job_url":"https://jobs.example.com/1574759401783296005/0","team":"art"}]');
INSERT INTO sources(request_id, idx, url, kind, host_key, status, claimed_by, fetch_starts, parse_starts, issues, retryable, job_count, jobs) VALUES ('1574759401783296006', 0, 'https://cdn.example.com/1574759401783296006.png', 'image', '', 'queued', -1, 0, 0, '[]', 0, 0, NULL);
INSERT INTO channels(guild_id, team, channel_id, name, verified_ms) VALUES ('123', 'art', '1', 'art-jobs', 1795521600000);
INSERT INTO channels(guild_id, team, channel_id, name, verified_ms) VALUES ('123', 'dev', '2', 'dev-jobs', 1795521600000);
INSERT INTO budget(day, sources, rows_est) VALUES ('2026-11-24', 6, 313);
