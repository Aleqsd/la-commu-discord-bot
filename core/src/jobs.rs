//! Job post-processing and the job model (spec §9): `JobPosting.from_dict` and its coercions,
//! `_https_url`, `resolve_page_job_url`, `resolve_image_job_url`, the shared-link rules and the
//! per-source job cap. Model output is arbitrary JSON: every function here is total (M3).

use rustc_hash::FxHashMap;
use serde_json::{Map, Value};

use crate::history::normalize_url;
use crate::{messages, pystr, pyurl};

/// A job object as the model returned it (after `_extract_jobs`), post-processed in place.
pub type JobObject = Map<String, Value>;

/// `JobPosting` (models.py).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobPosting {
    pub job_title: String,
    pub company_name: String,
    pub job_url: String,
    pub team: String,
    pub location: Option<String>,
    pub work_model: Option<String>,
    pub seniority: Option<String>,
    pub contract_type: Option<String>,
    pub remote_friendly: Option<bool>,
    pub compensation: Option<String>,
    pub description_summary: Option<String>,
    pub skills: Vec<String>,
    pub known_titles: Vec<String>,
    pub source_url: Option<String>,
    pub shared_link: bool,
}

/// Python `str(n)` for a JSON number: an integer's digits, a float's `repr` (`45000.0`,
/// `1e+21`).
pub fn py_number(n: &serde_json::Number) -> String {
    if let Some(i) = n.as_i64() {
        i.to_string()
    } else if let Some(u) = n.as_u64() {
        u.to_string()
    } else {
        pystr::float_repr(n.as_f64().unwrap_or(0.0))
    }
}

fn py_repr_str(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(s.len() + 2);
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python `repr(value)` of a decoded JSON value (`None`, `True`, `'text'`, `[1, 'a']`,
/// `{'k': 'v'}`).
pub fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => py_number(n),
        Value::String(s) => py_repr_str(s),
        Value::Array(items) => {
            let inner: Vec<String> = items.iter().map(py_repr).collect();
            format!("[{}]", inner.join(", "))
        }
        Value::Object(map) => {
            let inner: Vec<String> = map
                .iter()
                .map(|(k, v)| format!("{}: {}", py_repr_str(k), py_repr(v)))
                .collect();
            format!("{{{}}}", inner.join(", "))
        }
    }
}

/// Python `str(value)` of a decoded JSON value (a string is itself, anything else its repr).
pub fn py_str(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => py_repr(other),
    }
}

/// Python truthiness of a decoded JSON value.
pub fn py_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn is_container(value: &Value) -> bool {
    matches!(value, Value::Array(_) | Value::Object(_))
}

/// `_clean_text(value)`.
pub fn clean_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null | Value::Bool(_) | Value::Object(_) => None,
        Value::String(s) => {
            let t = pystr::strip(s);
            (!t.is_empty()).then(|| t.to_string())
        }
        Value::Number(n) => Some(py_number(n)),
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter(|item| !is_container(item))
                .filter_map(|item| clean_text(Some(item)))
                .collect();
            let joined = parts.join(messages::LIST_SEPARATOR);
            (!joined.is_empty()).then_some(joined)
        }
    }
}

/// `_clean_bool(value)`.
pub fn clean_bool(value: Option<&Value>) -> Option<bool> {
    match value? {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => Some(n.as_f64().is_some_and(|f| f != 0.0)),
        Value::String(s) => match pystr::lower(pystr::strip(s)).as_str() {
            "true" | "yes" | "1" => Some(true),
            "false" | "no" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// `_clean_team(value)`: the first non-blank string of a list, cleaned, lowercased, spaces to
/// underscores; `dev` when missing or blank.
pub fn clean_team(value: Option<&Value>) -> String {
    let picked: Option<&Value> = match value {
        Some(Value::Array(items)) => items
            .iter()
            .find(|item| item.as_str().is_some_and(|s| !pystr::strip(s).is_empty())),
        other => other,
    };
    let team = clean_text(picked).unwrap_or_else(|| "dev".to_string());
    pystr::lower(&team).replace(' ', "_")
}

/// `_ensure_list(value)`.
pub fn ensure_list(value: Option<&Value>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    if !py_truthy(value) || value.is_boolean() {
        return Vec::new();
    }
    match value {
        Value::String(s) => s
            .split(',')
            .map(pystr::strip)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect(),
        Value::Number(n) => vec![py_number(n)],
        Value::Array(items) => items
            .iter()
            .filter(|item| !is_container(item))
            .filter_map(|item| clean_text(Some(item)))
            .collect(),
        _ => Vec::new(),
    }
}

impl JobPosting {
    /// `JobPosting.from_dict(data)`; anything but an object is read as `{}`.
    pub fn from_dict(data: &Value) -> JobPosting {
        match data {
            Value::Object(m) => JobPosting::from_map(m),
            _ => JobPosting::from_map(&Map::new()),
        }
    }

    /// [`JobPosting::from_dict`] for an object.
    pub fn from_map(data: &Map<String, Value>) -> JobPosting {
        let get = |k: &str| data.get(k);
        let job_url = clean_text(get("job_url"));
        let source_url = clean_text(get("source_url"));
        let known_titles = match get("known_titles") {
            Some(v) if py_truthy(v) => Some(v),
            _ => get("portfolio_titles"),
        };
        JobPosting {
            job_title: clean_text(get("job_title"))
                .unwrap_or_else(|| messages::UNKNOWN_ROLE.to_string()),
            company_name: clean_text(get("company_name"))
                .unwrap_or_else(|| messages::UNKNOWN_STUDIO.to_string()),
            job_url: job_url.or_else(|| source_url.clone()).unwrap_or_default(),
            team: clean_team(get("team")),
            location: clean_text(get("location")),
            work_model: clean_text(get("work_model")),
            seniority: clean_text(get("seniority")),
            contract_type: clean_text(get("contract_type")),
            remote_friendly: clean_bool(get("remote_friendly")),
            compensation: clean_text(get("compensation")).or_else(|| clean_text(get("salary"))),
            description_summary: clean_text(get("description_summary"))
                .or_else(|| clean_text(get("highlights"))),
            skills: ensure_list(get("skills")),
            known_titles: ensure_list(known_titles),
            source_url,
            shared_link: matches!(get("shared_link"), Some(Value::Bool(true))),
        }
    }

    /// The job as the golden vectors print `dataclasses.asdict(job)`.
    pub fn to_value(&self) -> Value {
        let opt = |o: &Option<String>| o.clone().map_or(Value::Null, Value::String);
        serde_json::json!({
            "job_title": self.job_title,
            "company_name": self.company_name,
            "job_url": self.job_url,
            "team": self.team,
            "location": opt(&self.location),
            "work_model": opt(&self.work_model),
            "seniority": opt(&self.seniority),
            "contract_type": opt(&self.contract_type),
            "remote_friendly": self.remote_friendly,
            "compensation": opt(&self.compensation),
            "description_summary": opt(&self.description_summary),
            "skills": self.skills,
            "known_titles": self.known_titles,
            "source_url": opt(&self.source_url),
            "shared_link": self.shared_link,
        })
    }
}

/// `_https_url(candidate)`: the stripped candidate when it is an absolute https URL with a host,
/// no credentials, no backslash and no whitespace; `None` otherwise. The original case is kept.
pub fn https_url(candidate: Option<&Value>) -> Option<String> {
    let s = candidate?.as_str()?;
    https_url_str(s).map(str::to_string)
}

/// [`https_url`] for a string.
pub fn https_url_str(candidate: &str) -> Option<&str> {
    let value = pystr::strip(candidate);
    if value.is_empty() || value.contains('\\') || value.chars().any(pystr::is_space) {
        return None;
    }
    let parts = pyurl::urlsplit(value, "").ok()?;
    parts.port().ok()?;
    if pystr::lower(&parts.scheme) != "https" || parts.hostname().is_none() {
        return None;
    }
    // `username`/`password` are set whenever the netloc has an `@`.
    if parts.netloc.contains('@') {
        return None;
    }
    Some(value)
}

/// The page links that `resolve_page_job_url` can match: only links starting with `https://`
/// (any case) can equal an accepted candidate.
pub fn is_https_link(link: &str) -> bool {
    link.as_bytes()
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"https://"))
}

/// `resolve_page_job_url(candidate, source_url, page_links)` (spec §9.1).
pub fn resolve_page_job_url<F>(
    candidate: Option<&Value>,
    source_url: &str,
    is_page_link: F,
) -> String
where
    F: Fn(&str) -> bool,
{
    let Some(url) = https_url(candidate) else {
        return source_url.to_string();
    };
    if let Ok((defrag, _)) = pyurl::urldefrag(&url) {
        if is_page_link(&defrag) {
            return url;
        }
    }
    let source_host = match pyurl::urlsplit(source_url, "") {
        Ok(p) => p.hostname().map(|h| pystr::lower(&h)).unwrap_or_default(),
        Err(_) => String::new(),
    };
    let base_host = source_host
        .strip_prefix("www.")
        .unwrap_or(&source_host)
        .to_string();
    if !base_host.is_empty() {
        let host = match pyurl::urlsplit(&url, "") {
            Ok(p) => p.hostname().map(|h| pystr::lower(&h)).unwrap_or_default(),
            Err(_) => String::new(),
        };
        if host == source_host || host == base_host || host.ends_with(&format!(".{base_host}")) {
            return url;
        }
    }
    source_url.to_string()
}

/// `resolve_image_job_url(candidate, source_ref)`: any absolute https URL, else the image.
pub fn resolve_image_job_url(candidate: Option<&Value>, source_ref: &str) -> String {
    https_url(candidate).unwrap_or_else(|| source_ref.to_string())
}

/// `normalize_url(str(item.get("job_url") or ""))`.
fn job_url_key(item: &JobObject) -> String {
    match item.get("job_url") {
        Some(v) if py_truthy(v) => normalize_url(&py_str(v)),
        _ => String::new(),
    }
}

/// `_reset_links_shared_by_page_jobs(items, source_url)`: jobs of one page that share a link
/// (other than the page itself) point to the page instead. Returns the WARNING lines.
pub fn reset_links_shared_by_page_jobs(items: &mut [JobObject], source_url: &str) -> Vec<String> {
    let source_key = normalize_url(source_url);
    let keys: Vec<String> = items.iter().map(job_url_key).collect();
    let mut counts: FxHashMap<&str, usize> = FxHashMap::default();
    for k in &keys {
        *counts.entry(k.as_str()).or_insert(0) += 1;
    }
    let mut warnings = Vec::new();
    for (item, key) in items.iter_mut().zip(&keys) {
        if !key.is_empty()
            && *key != source_key
            && counts.get(key.as_str()).copied().unwrap_or(0) > 1
        {
            let title = item.get("job_title").map_or("None".to_string(), py_str);
            let job_url = item.get("job_url").map_or("None".to_string(), py_str);
            warnings.push(format!(
                "🔗 '{title}' shared link {job_url} with other jobs from {source_url}; using the page instead"
            ));
            item.insert("job_url".to_string(), Value::String(source_url.to_string()));
        }
    }
    warnings
}

/// `_mark_shared_job_urls(items)`: `shared_link` is always recomputed (the model cannot set it).
pub fn mark_shared_job_urls(items: &mut [JobObject]) {
    let keys: Vec<String> = items.iter().map(job_url_key).collect();
    let mut counts: FxHashMap<&str, usize> = FxHashMap::default();
    for k in &keys {
        *counts.entry(k.as_str()).or_insert(0) += 1;
    }
    for (item, key) in items.iter_mut().zip(&keys) {
        let shared = counts.get(key.as_str()).copied().unwrap_or(0) > 1;
        item.insert("shared_link".to_string(), Value::Bool(shared));
    }
}

/// Post-processing of page jobs (`_parse_page_jobs`): validated links, `source_url`, then the
/// shared-link rules. Returns the WARNING lines.
pub fn post_process_page_jobs<F>(
    items: &mut [JobObject],
    source_url: &str,
    is_page_link: F,
) -> Vec<String>
where
    F: Fn(&str) -> bool,
{
    for item in items.iter_mut() {
        let job_url = resolve_page_job_url(item.get("job_url"), source_url, &is_page_link);
        item.insert("job_url".to_string(), Value::String(job_url));
        item.insert(
            "source_url".to_string(),
            Value::String(source_url.to_string()),
        );
    }
    let warnings = reset_links_shared_by_page_jobs(items, source_url);
    mark_shared_job_urls(items);
    warnings
}

/// Post-processing of image jobs (`_parse_image_jobs`): no reset step for images.
pub fn post_process_image_jobs(items: &mut [JobObject], image_url: &str) {
    for item in items.iter_mut() {
        let job_url = resolve_image_job_url(item.get("job_url"), image_url);
        item.insert("job_url".to_string(), Value::String(job_url));
        item.insert(
            "source_url".to_string(),
            Value::String(image_url.to_string()),
        );
    }
    mark_shared_job_urls(items);
}

/// The per-source cap (`MAX_JOBS_PER_SOURCE`, design F5 step 4): keeps the first `max` jobs and
/// returns how many were dropped.
pub fn cap_jobs(items: &mut Vec<JobObject>, max: usize) -> usize {
    let n = items.len();
    if n > max {
        items.truncate(max);
        n - max
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn obj(v: Value) -> JobObject {
        match v {
            Value::Object(m) => m,
            _ => panic!("not an object"),
        }
    }

    #[test]
    fn mod_01_to_04() {
        let j = JobPosting::from_dict(&json!({
            "job_title": "Senior Programmer", "company_name": "Space Cats",
            "job_url": "https://jobs.example.com/123", "team": "Dev",
            "skills": ["C++", "UE5"], "known_titles": "Space Quest, Astro Cats"
        }));
        assert_eq!(j.team, "dev");
        assert_eq!(j.skills, ["C++", "UE5"]);
        assert_eq!(j.known_titles, ["Space Quest", "Astro Cats"]);
        let j = JobPosting::from_dict(&json!({}));
        assert_eq!(
            (
                j.job_title.as_str(),
                j.company_name.as_str(),
                j.team.as_str(),
                j.job_url.as_str()
            ),
            ("Unknown Role", "Unknown Studio", "dev", "")
        );
        let j =
            JobPosting::from_dict(&json!({"team": 3, "remote_friendly": "No", "job_title": ""}));
        assert_eq!(j.team, "3");
        assert_eq!(j.remote_friendly, Some(false));
        assert_eq!(j.job_title, "Unknown Role");
        let j = JobPosting::from_dict(&json!("not a dict"));
        assert_eq!(j.job_title, "Unknown Role");
    }

    #[test]
    fn cli_15_to_17() {
        let src = "https://www.studio.example.com/careers";
        let none = |_: &str| false;
        assert_eq!(
            resolve_page_job_url(
                Some(&json!("https://studio.example.com.evil.net/x")),
                src,
                none
            ),
            src
        );
        assert_eq!(
            resolve_page_job_url(
                Some(&json!("https://studio.example.com@evil.net/x")),
                src,
                none
            ),
            src
        );
        let links = [
            "https://jobs.lever.co/studio/123",
            "http://boards.example.com/1",
        ];
        let on_page = |l: &str| links.contains(&l);
        let src = "https://studio.example.com/careers";
        for (cand, want) in [
            (
                "https://jobs.lever.co/studio/123",
                "https://jobs.lever.co/studio/123",
            ),
            (
                "https://jobs.lever.co/studio/123#apply",
                "https://jobs.lever.co/studio/123#apply",
            ),
            ("https://jobs.lever.co/other/999", src),
            ("http://boards.example.com/1", src),
            ("https://jobs.lever.co/studio/123/", src),
        ] {
            assert_eq!(
                resolve_page_job_url(Some(&json!(cand)), src, on_page),
                want,
                "{cand}"
            );
        }
        let poster = "https://cdn.example.com/p.png";
        assert_eq!(
            resolve_image_job_url(Some(&json!("https://x.com/a")), poster),
            "https://x.com/a"
        );
        for bad in [
            json!("http://x.com"),
            json!("x.com/a"),
            json!("mailto:a@b.c"),
            json!(""),
            json!(null),
            json!(3),
        ] {
            assert_eq!(resolve_image_job_url(Some(&bad), poster), poster);
        }
    }

    #[test]
    fn shared_links_cli_12_and_13() {
        let page = "https://studio.example.com/careers";
        // CLI-12: two jobs share an on-site apply link: both point to the page, both shared.
        let mut items = vec![
            obj(json!({"job_title": "A", "job_url": "https://studio.example.com/apply"})),
            obj(json!({"job_title": "B", "job_url": "https://studio.example.com/apply"})),
        ];
        let warnings = post_process_page_jobs(&mut items, page, |_| false);
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].starts_with("🔗 'A' shared link https://studio.example.com/apply"));
        for item in &items {
            assert_eq!(item["job_url"], page);
            assert_eq!(item["shared_link"], true);
            assert_eq!(item["source_url"], page);
        }
        // CLI-13: a LinkedIn job link shared (with a tracking variant) by three jobs.
        let links = [
            "https://www.linkedin.com/jobs/view/4012345678",
            "https://www.linkedin.com/jobs/view/4012345678?trackingId=abc",
            "https://jobs.lever.co/studio/level-designer",
        ];
        let on_page = |l: &str| links.contains(&l);
        let mut items = vec![
            obj(json!({"job_title": "A", "job_url": links[0]})),
            obj(json!({"job_title": "B", "job_url": links[0]})),
            obj(json!({"job_title": "C", "job_url": links[1]})),
            obj(json!({"job_title": "D", "job_url": links[2]})),
        ];
        post_process_page_jobs(&mut items, page, on_page);
        let urls: Vec<&str> = items
            .iter()
            .map(|i| i["job_url"].as_str().unwrap())
            .collect();
        assert_eq!(urls, [page, page, page, links[2]]);
        let shared: Vec<bool> = items
            .iter()
            .map(|i| i["shared_link"].as_bool().unwrap())
            .collect();
        assert_eq!(shared, [true, true, true, false]);
    }

    #[test]
    fn model_cannot_mark_shared() {
        // CLI-28.
        let mut items = vec![obj(json!({"job_title": "A", "shared_link": true}))];
        post_process_image_jobs(&mut items, "https://cdn.example.com/p.png");
        assert_eq!(items[0]["shared_link"], false);
        assert_eq!(items[0]["job_url"], "https://cdn.example.com/p.png");
    }

    #[test]
    fn python_repr_of_values() {
        assert_eq!(
            py_repr(&json!({"a": [1, 2.5, null, true, "x'y"]})),
            "{'a': [1, 2.5, None, True, \"x'y\"]}"
        );
        assert_eq!(py_str(&json!(45000.0)), "45000.0");
        assert_eq!(py_str(&json!("t")), "t");
    }

    #[test]
    fn per_source_cap() {
        let mut items: Vec<JobObject> = (0..5).map(|i| obj(json!({"job_title": i}))).collect();
        assert_eq!(cap_jobs(&mut items, 3), 2);
        assert_eq!(items.len(), 3);
        assert_eq!(cap_jobs(&mut items, 3), 0);
    }
}
