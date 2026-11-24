//! Native front end of `la_commu_core::extract`, for `tools/compare_extract.py` and for looking at
//! a page by hand.
//!
//! ```text
//! extract-cli page --body <file> --final-url <url> [--media-type <type>] [--charset <label>]
//!                  [--source-url <url>] [--uncapped] [--whatwg-base]
//! extract-cli batch <manifest.json>      # [{"body": path, "final_url": ..., "media_type": ...,
//!                                        #   "charset": ..., "source_url": ...}, ...]
//! extract-cli synthetic <adversarial|dense|spa|warmup> [bytes]
//! ```
//!
//! `page` and `batch` print JSON: text, links, labels, the cap counters and the links section.

#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::todo,
    clippy::unimplemented
)]

use std::io::Write as _;
use std::process::ExitCode;

use la_commu_core::extract::{self, synthetic, Extracted, Limits, PageInput};
use serde_json::{json, Map, Value};

struct PageArgs {
    body: String,
    final_url: String,
    media_type: String,
    charset: Option<String>,
    source_url: Option<String>,
    uncapped: bool,
    whatwg_base: bool,
}

fn uncapped() -> Limits {
    Limits {
        max_kept_tags: usize::MAX,
        max_scanned_tags: usize::MAX,
        max_links: usize::MAX / 2,
        max_hrefs: usize::MAX,
        max_link_chars: usize::MAX,
        max_link_bytes: usize::MAX,
        max_depth: usize::MAX,
        ..Limits::DEFAULT
    }
}

fn to_json(out: &Extracted, base: &str, source: &str) -> Value {
    let mut labels = Map::new();
    for (link, label) in out.links.iter().zip(&out.labels) {
        if let Some(label) = label {
            labels.insert(link.clone(), Value::String(label.clone()));
        }
    }
    json!({
        "final_url": base,
        "source_url": source,
        "codec": out.codec,
        "text": out.text,
        "text_chars": out.text_chars,
        "text_truncated": out.text_truncated,
        "links": out.links,
        "labels": labels,
        "kept_tags": out.kept_tags,
        "scanned_tags": out.scanned_tags,
        "stop": out.stop.map(|s| s.as_str()),
        "stop_offset": out.stop_offset,
        "input_len": out.input_len,
        "links_capped": out.links_capped,
        "preferred_skipped": out.preferred_skipped,
        "hrefs_capped": out.hrefs_capped,
        "cap_note": out.needs_cap_note(),
        "cap_warnings": out.cap_warnings(source),
        "links_section": out.links_section(source),
    })
}

fn run_page(args: &PageArgs) -> Result<Value, String> {
    let body = std::fs::read(&args.body).map_err(|e| format!("cannot read {}: {e}", args.body))?;
    let base = if args.whatwg_base {
        url::Url::parse(&args.final_url)
            .map(String::from)
            .unwrap_or_else(|_| args.final_url.clone())
    } else {
        args.final_url.clone()
    };
    let source = args
        .source_url
        .clone()
        .unwrap_or_else(|| args.final_url.clone());
    let limits = if args.uncapped {
        uncapped()
    } else {
        Limits::DEFAULT
    };
    let input = PageInput {
        body: &body,
        media_type: &args.media_type,
        charset: args.charset.as_deref(),
        final_url: &base,
        source_url: &source,
    };
    let out = extract::extract(&input, &limits);
    Ok(to_json(&out, &base, &source))
}

fn parse_page_args(args: &[String]) -> Result<PageArgs, String> {
    let mut p = PageArgs {
        body: String::new(),
        final_url: String::new(),
        media_type: "text/html".to_string(),
        charset: None,
        source_url: None,
        uncapped: false,
        whatwg_base: false,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || {
            it.next()
                .cloned()
                .ok_or_else(|| format!("{flag} needs a value"))
        };
        match flag.as_str() {
            "--body" => p.body = value()?,
            "--final-url" => p.final_url = value()?,
            "--media-type" => p.media_type = value()?,
            "--charset" => p.charset = Some(value()?),
            "--source-url" => p.source_url = Some(value()?),
            "--uncapped" => p.uncapped = true,
            "--whatwg-base" => p.whatwg_base = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if p.body.is_empty() || p.final_url.is_empty() {
        return Err("page needs --body and --final-url".to_string());
    }
    Ok(p)
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    v.get(key).and_then(Value::as_str).map(str::to_string)
}

fn run_batch(manifest: &str) -> Result<Value, String> {
    let raw =
        std::fs::read_to_string(manifest).map_err(|e| format!("cannot read {manifest}: {e}"))?;
    let items: Vec<Value> = serde_json::from_str(&raw).map_err(|e| format!("bad manifest: {e}"))?;
    let mut results = Vec::with_capacity(items.len());
    for item in &items {
        let args = PageArgs {
            body: str_field(item, "body").ok_or("manifest item without body")?,
            final_url: str_field(item, "final_url").ok_or("manifest item without final_url")?,
            media_type: str_field(item, "media_type").unwrap_or_else(|| "text/html".to_string()),
            charset: str_field(item, "charset"),
            source_url: str_field(item, "source_url"),
            uncapped: item
                .get("uncapped")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            whatwg_base: item
                .get("whatwg_base")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        };
        results.push(run_page(&args)?);
    }
    Ok(Value::Array(results))
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.split_first() {
        Some((cmd, rest)) if cmd == "page" => parse_page_args(rest)
            .and_then(|p| run_page(&p))
            .map(|v| v.to_string()),
        Some((cmd, rest)) if cmd == "batch" => match rest.first() {
            Some(m) => run_batch(m).map(|v| v.to_string()),
            None => Err("batch needs a manifest path".to_string()),
        },
        Some((cmd, rest)) if cmd == "synthetic" => {
            let kind = rest.first().map_or("adversarial", String::as_str);
            let size = rest
                .get(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(synthetic::BENCH_BYTES);
            synthetic::page(kind, size).ok_or_else(|| format!("unknown synthetic page {kind}"))
        }
        _ => Err("usage: extract-cli page|batch|synthetic ... (see the source header)".to_string()),
    };
    match result {
        Ok(out) => {
            let mut stdout = std::io::stdout().lock();
            if stdout
                .write_all(out.as_bytes())
                .and_then(|()| stdout.write_all(b"\n"))
                .is_err()
            {
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("extract-cli: {e}");
            ExitCode::from(2)
        }
    }
}
