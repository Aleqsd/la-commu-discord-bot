//! `ipaddress.is_global` parity for the SSRF literal checks (spec §7.2, design 5.1).

mod common;

use common::fixture;
use la_commu_core::ssrf;

#[test]
fn is_global_matches_python_ipaddress() {
    let golden = fixture("ssrf-golden.json");
    let rows = golden.as_array().unwrap();
    assert!(rows.len() > 2000);
    for row in rows {
        let addr = row["addr"].as_str().unwrap();
        let ip: std::net::IpAddr = addr.parse().unwrap_or_else(|e| panic!("{addr}: {e}"));
        assert_eq!(
            ssrf::is_global(ip),
            row["global"].as_bool().unwrap(),
            "{addr}"
        );
    }
}

#[test]
fn scr_02_refuses_non_public_literals_before_any_request() {
    // The portable cases of TEST-SCR-02 (the DNS-based ones are dropped, design 7.4).
    for u in [
        "https://127.0.0.1/job",
        "https://localhost/job",
        "https://10.0.0.5/job",
        "https://192.168.1.10/job",
        "https://169.254.169.254/latest/meta-data",
        "https://[::1]/job",
        "https://[fe80::1]/job",
        "https://2130706433/job",
        "https://0x7f000001/job",
    ] {
        let url = url::Url::parse(u).unwrap();
        assert!(ssrf::check_url(&url).is_err(), "{u}");
    }
    // TEST-SCR-03: other schemes are refused with Python's message.
    for (u, scheme) in [
        ("ftp://jobs.example.com/x", "ftp"),
        ("file:///etc/passwd", "file"),
        ("gopher://x.com/", "gopher"),
    ] {
        let err = ssrf::check_url(&url::Url::parse(u).unwrap()).unwrap_err();
        assert_eq!(err.to_string(), format!("scheme '{scheme}' is not allowed"));
    }
}
