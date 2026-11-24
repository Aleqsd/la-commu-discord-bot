//! Charset parity (P7, design 5.2): label resolution for every WHATWG label, every Python alias and
//! spelling variants; decoding exact for every codec except the documented approximations.

mod common;

use common::{base64_decode, fixture};
use la_commu_core::extract::charset::{self, Kind};

/// Codecs decoded with the closest WHATWG encoding, or with lossy UTF-8 where Python has a codec
/// that the port does not implement (design 8.4.11): outputs may differ on some bytes.
fn approximate(kind: Kind) -> bool {
    matches!(kind, Kind::Whatwg(_))
}

const DIVERGENT_FALLBACKS: [&str; 7] = [
    "hz",
    "iso2022_kr",
    "johab",
    "utf_7",
    "punycode",
    "unicode_escape",
    "raw_unicode_escape",
];

#[test]
fn labels_resolve_and_decode_like_python() {
    let golden = fixture("charset-golden.json");
    let samples: Vec<Vec<u8>> = golden["samples_b64"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| base64_decode(s.as_str().unwrap()))
        .collect();
    let decoded = golden["decoded"].as_object().unwrap();
    let mut mismatches = Vec::new();
    let mut exact_checked = 0;
    for row in golden["labels"].as_array().unwrap() {
        let label = row["label"].as_str().unwrap();
        let want_module = row["module"].as_str();
        let got = charset::lookup(label).map(|c| c.name);
        if got != want_module {
            mismatches.push(format!(
                "lookup({label:?}) = {got:?}, Python {want_module:?}"
            ));
            continue;
        }
        let codec = charset::codec_for(Some(label));
        if approximate(codec.kind) || want_module.is_some_and(|m| DIVERGENT_FALLBACKS.contains(&m))
        {
            continue;
        }
        let expected = decoded[want_module.unwrap_or("")].as_array().unwrap();
        for (sample, want) in samples.iter().zip(expected) {
            let out = charset::decode(sample, codec);
            if out != want.as_str().unwrap() {
                mismatches.push(format!("decode with {label:?} ({}) differs", codec.name));
                break;
            }
        }
        exact_checked += 1;
    }
    assert!(exact_checked > 450, "{exact_checked}");
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn approximated_codecs_agree_on_ascii() {
    for label in [
        "shift_jis",
        "euc-jp",
        "gbk",
        "gb18030",
        "big5",
        "euc-kr",
        "iso-2022-jp",
        "cp932",
    ] {
        let codec = charset::codec_for(Some(label));
        assert!(matches!(codec.kind, Kind::Whatwg(_)), "{label}");
        assert_eq!(
            charset::decode(b"<p>Jobs & co</p>", codec),
            "<p>Jobs & co</p>"
        );
    }
}

#[test]
fn content_type_charset_and_media_type_match_httpx() {
    let golden = fixture("charset-golden.json");
    for row in golden["content_types"].as_array().unwrap() {
        let ct = row["content_type"].as_str();
        assert_eq!(
            charset::media_type(ct),
            row["media_type"].as_str().unwrap(),
            "{ct:?}"
        );
        if let Some(ct) = ct {
            assert_eq!(
                charset::content_type_charset(ct).as_deref(),
                row["charset"].as_str(),
                "{ct:?}"
            );
        }
    }
}
