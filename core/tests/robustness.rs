//! M3: model output is arbitrary JSON. Deterministic random values fed into `from_dict`, the
//! embed builders, the post-processing and `_extract_jobs` never panic, and the embeds always
//! stay within Discord's limits. Also design 8.4.6 (serde_json rejects NaN and lone surrogates).

use la_commu_core::embeds::{self, job_embed};
use la_commu_core::history::{build_job_key, build_legacy_key, normalize_url};
use la_commu_core::jobs::{self, JobPosting};
use la_commu_core::openai::extract_jobs;
use la_commu_core::pystr::char_len;
use serde_json::{json, Map, Value};

/// xorshift64*: deterministic, no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn string(&mut self) -> String {
        const PIECES: [&str; 16] = [
            "a",
            " ",
            "\u{a0}",
            "é",
            "⚠️",
            "\n",
            "https://",
            "x.com",
            "/",
            "?utm_source=1",
            "#",
            "|",
            "`",
            "\u{2028}",
            "ß",
            "\u{0}",
        ];
        let n = self.below(12);
        (0..n)
            .map(|_| PIECES[self.below(16) as usize])
            .collect::<String>()
            .repeat(1 + self.below(3) as usize * (self.below(50) as usize))
    }

    fn value(&mut self, depth: u32) -> Value {
        match self.below(if depth > 3 { 5 } else { 8 }) {
            0 => Value::Null,
            1 => json!(self.below(2) == 1),
            2 => json!(self.next() as i64),
            3 => json!((self.next() % 100_000) as f64 / 7.0),
            4 => json!(self.string()),
            5 | 6 => Value::Array((0..self.below(5)).map(|_| self.value(depth + 1)).collect()),
            _ => {
                let mut m = Map::new();
                for _ in 0..self.below(5) {
                    let k = ["job_title", "team", "skills", "job_url", "x"][self.below(5) as usize];
                    m.insert(k.to_string(), self.value(depth + 1));
                }
                Value::Object(m)
            }
        }
    }

    fn job(&mut self) -> Value {
        let keys = [
            "job_title",
            "company_name",
            "job_url",
            "source_url",
            "location",
            "work_model",
            "seniority",
            "contract_type",
            "remote_friendly",
            "compensation",
            "description_summary",
            "skills",
            "team",
            "known_titles",
            "salary",
            "highlights",
            "portfolio_titles",
            "shared_link",
        ];
        let mut m = Map::new();
        for k in keys {
            if self.below(3) > 0 {
                m.insert(k.to_string(), self.value(0));
            }
        }
        Value::Object(m)
    }
}

#[test]
fn random_jobs_never_panic_and_embeds_stay_in_limits() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for _ in 0..3_000 {
        let value = if rng.below(10) == 0 {
            rng.value(0)
        } else {
            rng.job()
        };
        let job = JobPosting::from_dict(&value);
        let e = job_embed(&job);
        assert!(e.len() <= 6000);
        assert!(char_len(e.title.as_deref().unwrap_or("")) <= 256);
        assert!(e
            .fields
            .iter()
            .all(|f| char_len(&f.value) <= 1024 && !f.value.is_empty()));
        let _ = embeds::channel_post(&e, "lc1-0");
        let _ = build_job_key(&job);
        let _ = build_legacy_key(&job);
        let _ = normalize_url(&job.job_url);
        let mut items: Vec<Map<String, Value>> = (0..rng.below(4))
            .map(|_| match rng.job() {
                Value::Object(m) => m,
                _ => Map::new(),
            })
            .collect();
        jobs::post_process_page_jobs(&mut items, "https://studio.example.com/careers", |l| {
            l.len() % 2 == 0
        });
        jobs::post_process_image_jobs(&mut items, "https://cdn.example.com/p.png");
        let lines: Vec<String> = items
            .iter()
            .map(|i| JobPosting::from_map(i).job_title)
            .collect();
        let s = embeds::summary_embed(&lines, &lines);
        assert!(s.len() <= 6000);
        let p = embeds::preview_embed(&lines, lines.len(), &lines);
        assert!(p.len() <= 6000);
    }
}

#[test]
fn random_model_text_never_panics() {
    let mut rng = Rng(42);
    for _ in 0..3_000 {
        let mut text = String::new();
        for _ in 0..rng.below(6) {
            match rng.below(4) {
                0 => text.push_str(&rng.value(0).to_string()),
                1 => text.push_str(&rng.string()),
                2 => text.push_str(
                    [
                        "```json\n",
                        "```",
                        "{\"jobs\": [",
                        "[",
                        "{",
                        "\"",
                        "\\",
                        "]",
                        "}",
                    ][rng.below(9) as usize],
                ),
                _ => {
                    let v = rng.job().to_string();
                    let cut = rng.below(v.len() as u64 + 1) as usize;
                    let cut = (0..=cut).rev().find(|i| v.is_char_boundary(*i)).unwrap();
                    text.push_str(&v[..cut]);
                }
            }
        }
        let _ = extract_jobs(&text);
    }
}

#[test]
fn serde_json_divergences_are_pinned() {
    // 8.4.6: NaN, Infinity and lone surrogates make the payload unusable (Python accepts them).
    assert!(extract_jobs("{\"jobs\": [{\"job_title\": NaN}]}")
        .jobs
        .is_empty());
    assert!(extract_jobs("{\"jobs\": [{\"job_title\": \"\\ud800\"}]}")
        .jobs
        .is_empty());
    assert!(extract_jobs("[{\"job_title\": Infinity}]").jobs.is_empty());
    // Python-compatible otherwise: big numbers, duplicate keys (last wins).
    let jobs = extract_jobs(
        "{\"jobs\": [{\"job_title\": \"A\", \"job_title\": \"B\", \"compensation\": 45000.0}]}",
    )
    .jobs;
    assert_eq!(jobs[0]["job_title"], "B");
    assert_eq!(
        JobPosting::from_map(&jobs[0]).compensation.as_deref(),
        Some("45000.0")
    );
}
