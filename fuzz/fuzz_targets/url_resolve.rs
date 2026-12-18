#![no_main]

//! URL resolution fuzz target.
//!
//! Invariants: never panic on arbitrary input. Inputs above the
//! 64 KiB byte cap are ignored. Every input is parsed as an
//! absolute URL and resolved as a relative reference against a
//! small set of base URLs (https, http with port, file, and
//! credentialed https), using both `Url::join` and
//! `Url::options().base_url`. Parse and validation failures are
//! expected outcomes, not bugs.

use browser_core::Url;
use libfuzzer_sys::fuzz_target;

const MAX_INPUT_BYTES: usize = 65_536;
const BASE_URLS: [&str; 5] = [
    "https://example.com/a/b?q=1",
    "http://127.0.0.1:8080/",
    "file:///tmp/dir/index.html",
    "https://user:pass@example.com:8443/x/y",
    "https://example.com",
];

fn exercise(base: &Url, reference: &str) {
    if let Ok(joined) = base.join(reference) {
        let _ = browser_net::validate_http_url(&joined);
        let _ = joined.to_string();
        let _ = joined.scheme();
        let _ = joined.host_str();
        let _ = joined.path();
        let _ = joined.query();
    }
    let _ = Url::options().base_url(Some(base)).parse(reference);
}

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT_BYTES {
        return;
    }
    let text = String::from_utf8_lossy(data);
    if let Ok(url) = Url::parse(&text) {
        let _ = browser_net::validate_http_url(&url);
    }
    for base in BASE_URLS {
        if let Ok(base) = Url::parse(base) {
            exercise(&base, &text);
            exercise(&base, text.trim());
        }
    }
});
