#![no_main]

//! HTTP header and cookie parsing fuzz target.
//!
//! Invariants: never panic on arbitrary input. Inputs above the
//! 64 KiB byte cap are ignored before any allocation proportional
//! to input size. The first line is used as a request URL when it
//! parses; otherwise the whole input is treated as header text for
//! a fixed https origin. At most 64 header lines are processed.
//! Malformed headers, cookies and URLs are expected outcomes, not
//! bugs.

use browser_core::{FetchRequest, Url};
use browser_net::{CookieJar, RawHttpResponse};
use libfuzzer_sys::fuzz_target;

const MAX_INPUT_BYTES: usize = 65_536;
const MAX_HEADER_LINES: usize = 64;

fn exercise_header(jar: &mut CookieJar, request: &FetchRequest, url: &Url, line: &str) {
    jar.set_from_header(line, url);

    let response = RawHttpResponse {
        status: 200,
        headers: vec![("set-cookie".to_owned(), line.to_owned())],
        body: Vec::new(),
        final_url: url.clone(),
    };
    let _ = response.header("set-cookie");

    if let Some((name, value)) = line.split_once(':') {
        let name = name.trim();
        let _ = browser_net::is_sensitive_header(name);
        let _ = request.header(name);
        let _ = request.header(value.trim());
    }
}

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT_BYTES {
        return;
    }
    let text = String::from_utf8_lossy(data);
    let Ok(fallback) = Url::parse("https://example.com/") else {
        return;
    };
    let (url, headers) = text
        .split_once('\n')
        .and_then(|(first, rest)| Url::parse(first.trim()).ok().map(|url| (url, rest)))
        .unwrap_or((fallback, text.as_ref()));

    let request = FetchRequest::get(url.clone());
    let mut jar = CookieJar::new();
    for line in headers.split('\n').take(MAX_HEADER_LINES) {
        exercise_header(&mut jar, &request, &url, line);
    }
    jar.clear_expired();
    let cookie_header = jar.header_for(&url);
    let _ = (cookie_header.len(), jar.len(), jar.is_empty());
});
