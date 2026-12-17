#![no_main]

//! URL parsing and HTTP URL validation fuzz target.
//!
//! Invariants: never panic on arbitrary input. Inputs above the
//! 64 KiB byte cap are ignored before any allocation proportional
//! to input size. Lossy UTF-8 conversion is used, so invalid
//! sequences become U+FFFD instead of an error path. Parse and
//! validation failures are expected outcomes, not bugs.

use browser_core::{FetchRequest, Url};
use libfuzzer_sys::fuzz_target;

const MAX_INPUT_BYTES: usize = 65_536;
const MAX_FALLBACK_BYTES: usize = 4_096;

fn exercise(url: Url) {
    let _ = browser_net::validate_http_url(&url);
    let request = FetchRequest::get(url);
    let _ = request.header("accept");
    let _ = request.url.to_string();
    for name in [
        "Authorization",
        "Cookie",
        "Set-Cookie",
        "X-Api-Key",
        "Content-Type",
        "Accept",
    ] {
        let _ = browser_net::is_sensitive_header(name);
    }
}

fuzz_target!(|data: &[u8]| {
    if data.len() > MAX_INPUT_BYTES {
        return;
    }
    let text = String::from_utf8_lossy(data);
    let trimmed = text.trim();
    match Url::parse(trimmed) {
        Ok(url) => exercise(url),
        Err(_) => {
            if !trimmed.is_empty() && trimmed.len() < MAX_FALLBACK_BYTES {
                if let Ok(url) = Url::parse(&format!("https://{trimmed}")) {
                    exercise(url);
                }
            }
        }
    }
});
