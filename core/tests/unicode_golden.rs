//! Python string semantics against CPython 3.13.2 dumps (design 7.1 "Unicode tables", P15).

mod common;

use common::{fixture, strings};
use la_commu_core::{pystr, pyurl, unicode_tables};

#[test]
fn tables_match_python_for_every_code_point() {
    let golden = fixture("unicode-golden.json");
    assert_eq!(
        golden["unidata_version"].as_str().unwrap(),
        unicode_tables::UNICODE_VERSION
    );
    let ws: std::collections::HashSet<u64> = golden["whitespace"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap())
        .collect();
    let folds = golden["casefold"].as_object().unwrap();
    for cp in 0..=0x10FFFFu32 {
        let Some(c) = char::from_u32(cp) else {
            continue;
        };
        assert_eq!(
            pystr::is_space(c),
            ws.contains(&u64::from(cp)),
            "isspace {cp:#x}"
        );
        let want = folds
            .get(&cp.to_string())
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| c.to_string());
        assert_eq!(pystr::casefold(&c.to_string()), want, "casefold {cp:#x}");
    }
    // _checknetloc: a non-ASCII netloc whose NFKC form has one of /?#@: is refused.
    for v in golden["nfkc_netloc"].as_array().unwrap() {
        let c = char::from_u32(u32::try_from(v.as_u64().unwrap()).unwrap()).unwrap();
        assert!(
            pyurl::urlsplit(&format!("https://a{c}b.com/"), "").is_err(),
            "{:#x}",
            c as u32
        );
    }
    assert!(pyurl::urlsplit("https://ex\u{e4}mple.com/", "").is_ok());
}

#[test]
fn strip_split_splitlines_casefold_lower() {
    let golden = fixture("unicode-golden.json");
    for row in golden["strings"].as_array().unwrap() {
        let s = row["in"].as_str().unwrap();
        assert_eq!(
            pystr::strip(s),
            row["strip"].as_str().unwrap(),
            "strip {s:?}"
        );
        assert_eq!(
            pystr::split_whitespace(s).collect::<Vec<_>>(),
            strings(&row["split"]),
            "split {s:?}"
        );
        assert_eq!(
            pystr::splitlines(s).collect::<Vec<_>>(),
            strings(&row["splitlines"]),
            "splitlines {s:?}"
        );
        assert_eq!(
            pystr::casefold(s),
            row["casefold"].as_str().unwrap(),
            "casefold {s:?}"
        );
        assert_eq!(
            pystr::lower(s),
            row["lower"].as_str().unwrap(),
            "lower {s:?}"
        );
        assert_eq!(
            pystr::char_len(s) as u64,
            row["len"].as_u64().unwrap(),
            "len {s:?}"
        );
    }
}

#[test]
fn float_repr_matches_python() {
    let golden = fixture("unicode-golden.json");
    let rows = golden["floats"].as_array().unwrap();
    assert!(rows.len() > 900);
    for row in rows {
        let x = f64::from_bits(row["bits"].as_u64().unwrap());
        assert_eq!(pystr::float_repr(x), row["repr"].as_str().unwrap(), "{x:e}");
    }
}
