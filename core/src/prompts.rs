//! Prompts and the Responses API request body (spec §8.2-8.3, design 6.2). The prompts are
//! verbatim; `store: false` is added (design 6.2).

use serde::Serialize;

use crate::config::OpenAiConfig;
use crate::extract::MAX_PROMPT_CHARS;
use crate::pystr;

/// `SYSTEM_PROMPT` (a single line).
pub const SYSTEM_PROMPT: &str = "You extract structured summaries from video game industry job postings. Always answer with a single JSON object of the form {\"jobs\": [...]}, where \"jobs\" is an array with one object per distinct job posting (an empty array when there is none). Each job object can contain: job_title, company_name, job_url (absolute URL of that specific posting, only when the source gives one), source_url, location, work_model (Remote, Hybrid, Onsite), seniority (Junior, Mid, Senior, Lead, Director), contract_type, remote_friendly (boolean), compensation, description_summary, skills (array of short phrases), team (art, game_design, dev, others), known_titles (array). Omit keys when information is unavailable. Keep values concise and human friendly.";

/// `MAX_OUTPUT_TOKENS`.
pub const MAX_OUTPUT_TOKENS: u32 = 16_000;

const TEXT_PROMPT_HEAD: &str = "Parse every distinct job posting present in the following page copy. Return the JSON object {\"jobs\": [...]} with one dictionary per job.\nSource URL: ";
const SEPARATOR: &str = "----------------------------------------";
const IMAGE_PROMPT_HEAD: &str = "Parse every distinct job posting present in this image capture. Return the JSON object {\"jobs\": [...]}; if multiple jobs exist, include them all in the \"jobs\" array.\nSource Reference: ";

/// `TEXT_PROMPT_TEMPLATE.format(url, content[:30000])` followed by the links section (which is
/// `""` without usable links, so the prompt then equals the template, TEST-OAI-29).
pub fn text_prompt(url: &str, content: &str, links_section: &str) -> String {
    let content = pystr::prefix_chars(content, MAX_PROMPT_CHARS);
    let mut out = String::with_capacity(
        TEXT_PROMPT_HEAD.len()
            + url.len()
            + SEPARATOR.len()
            + content.len()
            + links_section.len()
            + 4,
    );
    out.push_str(TEXT_PROMPT_HEAD);
    out.push_str(url);
    out.push('\n');
    out.push_str(SEPARATOR);
    out.push('\n');
    out.push_str(content);
    out.push('\n');
    out.push_str(links_section);
    out
}

/// `IMAGE_PROMPT_TEMPLATE.format(url)` (no trailing newline).
pub fn image_prompt(url: &str) -> String {
    format!("{IMAGE_PROMPT_HEAD}{url}")
}

#[derive(Serialize)]
#[serde(untagged)]
enum Content<'a> {
    Text(&'a str),
    Parts([Part<'a>; 2]),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Part<'a> {
    InputText { text: &'a str },
    InputImage { image_url: &'a str },
}

#[derive(Serialize)]
struct Message<'a> {
    role: &'static str,
    content: Content<'a>,
}

#[derive(Serialize)]
struct Format {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct TextOptions {
    format: Format,
}

#[derive(Serialize)]
struct Reasoning<'a> {
    effort: &'a str,
}

#[derive(Serialize)]
struct Body<'a> {
    model: &'a str,
    input: [Message<'a>; 2],
    max_output_tokens: u32,
    text: TextOptions,
    store: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<Reasoning<'a>>,
}

fn body(config: &OpenAiConfig, model: &str, user: Content<'_>) -> String {
    let body = Body {
        model,
        input: [
            Message {
                role: "system",
                content: Content::Text(SYSTEM_PROMPT),
            },
            Message {
                role: "user",
                content: user,
            },
        ],
        max_output_tokens: MAX_OUTPUT_TOKENS,
        text: TextOptions {
            format: Format {
                kind: "json_object",
            },
        },
        store: false,
        temperature: config.temperature,
        reasoning: config
            .reasoning_effort
            .as_deref()
            .map(|effort| Reasoning { effort }),
    };
    serde_json::to_string(&body).unwrap_or_default()
}

/// The request body of a page: `OPENAI_MODEL`, system + user prompt.
pub fn text_request(config: &OpenAiConfig, prompt: &str) -> String {
    body(config, &config.model, Content::Text(prompt))
}

/// The request body of an image: `OPENAI_IMAGE_MODEL`, `input_text` + `input_image` (no
/// `detail`, so `auto` applies).
pub fn image_request(config: &OpenAiConfig, prompt: &str, image_url: &str) -> String {
    body(
        config,
        &config.image_model,
        Content::Parts([
            Part::InputText { text: prompt },
            Part::InputImage { image_url },
        ]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, RawConfig};
    use serde_json::{json, Value};

    fn openai(raw: RawConfig) -> OpenAiConfig {
        Config::parse(&raw).unwrap().0.openai
    }

    #[test]
    fn oai_10_to_13_and_17() {
        let cfg = openai(crate::config::test_raw_config());
        let v: Value = serde_json::from_str(&text_request(&cfg, "p")).unwrap();
        // OAI-10: no temperature by default; OAI-17: 16000 tokens; store false.
        assert_eq!(v["model"], "gpt-6.1-terra");
        assert!(v.get("temperature").is_none());
        assert!(v.get("reasoning").is_none());
        assert_eq!(v["max_output_tokens"], 16000);
        assert_eq!(v["store"], false);
        assert_eq!(v["text"], json!({"format": {"type": "json_object"}}));
        assert_eq!(
            v["input"][0],
            json!({"role": "system", "content": SYSTEM_PROMPT})
        );
        assert_eq!(v["input"][1], json!({"role": "user", "content": "p"}));
        // OAI-11.
        let cfg = openai(
            crate::config::test_raw_config()
                .with("OPENAI_TEMPERATURE", "0.1")
                .with("OPENAI_REASONING_EFFORT", "low"),
        );
        let v: Value = serde_json::from_str(&text_request(&cfg, "p")).unwrap();
        assert_eq!(v["temperature"], 0.1);
        assert_eq!(v["reasoning"], json!({"effort": "low"}));
        // OAI-12: image request; both serialized inputs mention JSON and {"jobs": [...]}.
        let v: Value = serde_json::from_str(&image_request(
            &cfg,
            &image_prompt("https://c/p.png"),
            "https://c/p.png",
        ))
        .unwrap();
        assert_eq!(
            v["input"][1]["content"],
            json!([{"type": "input_text", "text": image_prompt("https://c/p.png")},
                   {"type": "input_image", "image_url": "https://c/p.png"}])
        );
        for prompt in [image_prompt("u"), text_prompt("u", "c", "")] {
            let input = serde_json::to_string(&json!([SYSTEM_PROMPT, prompt])).unwrap();
            assert!(input.contains("JSON"));
            assert!(prompt.contains("{\"jobs\": [...]}"));
        }
    }

    #[test]
    fn oai_13_and_29_text_prompt() {
        let content = format!("{}MARKER{}", "a".repeat(29_000), "b".repeat(5_000));
        let prompt = text_prompt("https://s.example/c", &content, "");
        assert!(prompt.contains("MARKER"));
        let expected = format!(
            "Parse every distinct job posting present in the following page copy. Return the JSON object {{\"jobs\": [...]}} with one dictionary per job.\nSource URL: https://s.example/c\n{}\n{}\n",
            "-".repeat(40),
            pystr::prefix_chars(&content, 30_000)
        );
        assert_eq!(prompt, expected);
        assert!(!prompt.contains("Links found on the page"));
        assert_eq!(
            image_prompt("https://x/y.png"),
            "Parse every distinct job posting present in this image capture. Return the JSON object {\"jobs\": [...]}; if multiple jobs exist, include them all in the \"jobs\" array.\nSource Reference: https://x/y.png"
        );
    }

    #[test]
    fn oai_30_and_32_links_after_text() {
        let section = crate::links::build_links_section(
            [
                "https://studio.example.com/about",
                "https://jobs.lever.co/studio/42",
            ],
            "https://studio.example.com/careers",
            |l| (l == "https://jobs.lever.co/studio/42").then_some("Game Designer"),
        );
        let base = text_prompt("https://studio.example.com/careers", "page", "");
        let prompt = text_prompt("https://studio.example.com/careers", "page", &section);
        assert!(prompt.starts_with(&base));
        assert!(prompt.find("lever").unwrap() < prompt.find("/about").unwrap());
        assert!(pystr::char_len(&prompt) <= pystr::char_len(&base) + 9000);
        assert!(prompt
            .trim_end()
            .ends_with("- https://studio.example.com/about"));
        let only = crate::links::build_links_section(
            ["https://jobs.lever.co/studio/42"],
            "https://studio.example.com/careers",
            |_| Some("Game Designer"),
        );
        assert!(text_prompt("u", "c", &only)
            .ends_with("- https://jobs.lever.co/studio/42 | link text: Game Designer\n"));
    }
}
