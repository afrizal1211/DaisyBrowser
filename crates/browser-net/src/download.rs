//! Streaming download transport and on-disk helpers.
//!
//! [`super::HttpTransport`] returns a fully buffered body, so it cannot
//! back a download that must never hold the whole file in RAM. This
//! module adds [`StreamingHttpTransport`] (implemented for the
//! production [`ReqwestTransport`]) plus filename selection, numeric
//! suffix reservation, throttled progress, and atomic finalization.
//!
//! Downloads write to a temporary file in the destination directory,
//! flush and sync it, then rename it over a reserved final name. A
//! cancelled or failed download removes both files.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use browser_core::{sanitize_download_filename, DownloadId, Url};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};

use super::reqwest_transport::ReqwestTransport;
use super::{validate_http_url, BoxFuture, FetchRequest, NetError};

/// Minimum bytes written between progress events.
pub(crate) const PROGRESS_BYTES: u64 = 64 * 1024;
/// Minimum time between progress events.
pub(crate) const PROGRESS_INTERVAL: Duration = Duration::from_millis(100);
/// Highest numeric suffix tried when reserving a final name.
const MAX_DOWNLOAD_SUFFIX: u32 = 10_000;
/// Attempts before giving up on a unique temporary file.
const MAX_TEMP_ATTEMPTS: u32 = 100;

static NEXT_DOWNLOAD_ID: AtomicU64 = AtomicU64::new(1);
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Allocates a download identifier.
pub(crate) fn next_download_id() -> DownloadId {
    NEXT_DOWNLOAD_ID.fetch_add(1, Ordering::Relaxed)
}

/// Time/size throttle for [`browser_core::DownloadProgress`] events.
pub(crate) struct ProgressThrottle {
    last_bytes: u64,
    last_instant: Instant,
}

impl ProgressThrottle {
    /// Starts a throttle with no reported progress.
    pub(crate) fn new() -> Self {
        Self {
            last_bytes: 0,
            last_instant: Instant::now(),
        }
    }

    /// True when `downloaded` advanced by [`PROGRESS_BYTES`] or
    /// [`PROGRESS_INTERVAL`] elapsed since the last report.
    pub(crate) fn should_report(&mut self, downloaded: u64) -> bool {
        let now = Instant::now();
        if downloaded.saturating_sub(self.last_bytes) >= PROGRESS_BYTES
            || now.duration_since(self.last_instant) >= PROGRESS_INTERVAL
        {
            self.last_bytes = downloaded;
            self.last_instant = now;
            true
        } else {
            false
        }
    }
}

impl Default for ProgressThrottle {
    fn default() -> Self {
        Self::new()
    }
}

/// One streaming response body: chunks arrive as the server sends
/// them, so the caller never materializes the whole body.
pub type DownloadBody = Pin<Box<dyn Stream<Item = Result<Bytes, NetError>> + Send + 'static>>;

/// Response head plus a streaming body.
pub struct StreamingResponse {
    /// HTTP status code.
    pub status: u16,
    /// Header name/value pairs in wire order.
    pub headers: Vec<(String, String)>,
    /// URL the response came from (redirects are followed by the caller).
    pub final_url: Url,
    /// Body chunks.
    pub body: DownloadBody,
}

impl StreamingResponse {
    /// First value of a header, matched case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        header_value(&self.headers, name)
    }

    /// Declared body length when the server sent a valid `Content-Length`.
    #[must_use]
    pub fn content_length(&self) -> Option<u64> {
        content_length(&self.headers)
    }
}

/// Object-safe streaming counterpart of [`super::HttpTransport`].
///
/// A download consumes chunks through this trait instead of receiving a
/// `Vec<u8>` body, so a full-body buffer cannot be constructed on the
/// download path.
pub trait StreamingHttpTransport: Send + Sync {
    /// Sends one request and returns the response head plus its body
    /// stream.
    fn fetch_stream<'a>(
        &'a self,
        request: FetchRequest,
    ) -> BoxFuture<'a, Result<StreamingResponse, NetError>>;

    /// Like [`StreamingHttpTransport::fetch_stream`], but connects only to
    /// the already validated addresses when supported.
    fn fetch_stream_pinned<'a>(
        &'a self,
        request: FetchRequest,
        _resolved: Vec<std::net::SocketAddr>,
    ) -> BoxFuture<'a, Result<StreamingResponse, NetError>> {
        self.fetch_stream(request)
    }
}

impl ReqwestTransport {
    fn fetch_stream_with_client<'a>(
        &'a self,
        request: FetchRequest,
        client: reqwest::Client,
    ) -> BoxFuture<'a, Result<StreamingResponse, NetError>> {
        Box::pin(async move {
            validate_http_url(&request.url)?;
            let method = http::Method::from_bytes(request.method.as_str().as_bytes())
                .map_err(|err| NetError::Transport(format!("invalid HTTP method: {err}")))?;
            let mut builder = client.request(method, request.url.clone());
            for (name, value) in &request.headers {
                let header_name = http::HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
                    NetError::Transport(format!("invalid header name {name:?}: {err}"))
                })?;
                let header_value = http::HeaderValue::from_str(value).map_err(|err| {
                    NetError::Transport(format!("invalid value for header {name:?}: {err}"))
                })?;
                builder = builder.header(header_name, header_value);
            }
            if let Some(body) = &request.body {
                builder = builder.body(body.clone());
            }
            let response = builder.send().await.map_err(|err| {
                if err.is_timeout() {
                    NetError::Timeout(self.limits().request_timeout)
                } else {
                    NetError::Transport(format!("request failed: {err}"))
                }
            })?;
            let status = response.status().as_u16();
            let final_url = response.url().clone();
            let mut headers: Vec<(String, String)> = Vec::new();
            for (name, value) in response.headers() {
                let text = match value.to_str() {
                    Ok(text) => text.to_owned(),
                    Err(_) => String::new(),
                };
                headers.push((name.to_string(), text));
            }
            if let Some(declared) = response.content_length() {
                let max = self.limits().max_response_bytes as u64;
                if declared > max {
                    return Err(NetError::ResponseTooLarge {
                        max: self.limits().max_response_bytes,
                    });
                }
            }
            let timeout = self.limits().request_timeout;
            let body = response
                .bytes_stream()
                .map(move |chunk| match chunk {
                    Ok(chunk) => Ok(chunk),
                    Err(error) => Err(if error.is_timeout() {
                        NetError::Timeout(timeout)
                    } else {
                        NetError::Transport(format!("response stream failed: {error}"))
                    }),
                })
                .boxed();
            Ok(StreamingResponse {
                status,
                headers,
                final_url,
                body,
            })
        })
    }
}

impl StreamingHttpTransport for ReqwestTransport {
    fn fetch_stream<'a>(
        &'a self,
        request: FetchRequest,
    ) -> BoxFuture<'a, Result<StreamingResponse, NetError>> {
        self.fetch_stream_with_client(request, self.client().clone())
    }

    fn fetch_stream_pinned<'a>(
        &'a self,
        request: FetchRequest,
        resolved: Vec<std::net::SocketAddr>,
    ) -> BoxFuture<'a, Result<StreamingResponse, NetError>> {
        if resolved.is_empty() {
            return self.fetch_stream(request);
        }
        let host = match request.url.host_str() {
            Some(host) => host.to_owned(),
            None => return self.fetch_stream(request),
        };
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(self.limits().request_timeout)
            .resolve_to_addrs(&host, &resolved)
            .build();
        match client {
            Ok(client) => self.fetch_stream_with_client(request, client),
            Err(err) => {
                Box::pin(
                    async move { Err(NetError::Transport(format!("pinned HTTP client: {err}"))) },
                )
            }
        }
    }
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn content_length(headers: &[(String, String)]) -> Option<u64> {
    header_value(headers, "content-length").and_then(|value| value.trim().parse().ok())
}

fn url_last_segment(url: &Url) -> &str {
    url.path_segments()
        .and_then(|mut segments| segments.next_back())
        .unwrap_or("")
}

fn strip_quotes(value: &str) -> &str {
    let trimmed = value.trim();
    match trimmed.strip_prefix('"') {
        Some(inner) => match inner.strip_suffix('"') {
            Some(unquoted) => unquoted,
            None => inner,
        },
        None => trimmed,
    }
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'%' {
            let high = bytes.get(index + 1).copied().and_then(hex_digit);
            let low = bytes.get(index + 2).copied().and_then(hex_digit);
            if let (Some(high), Some(low)) = (high, low) {
                decoded.push(high.saturating_mul(16).saturating_add(low));
                index += 3;
                continue;
            }
        }
        decoded.push(byte);
        index += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn content_disposition_filename(value: &str) -> Option<String> {
    let mut plain: Option<String> = None;
    for part in value.split(';').skip(1) {
        let Some((key, raw)) = part.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let raw = strip_quotes(raw);
        if key.eq_ignore_ascii_case("filename*") {
            let encoded = match raw.splitn(3, '\'').nth(2) {
                Some(encoded) => encoded,
                None => raw,
            };
            return Some(percent_decode(encoded));
        }
        if key.eq_ignore_ascii_case("filename") && plain.is_none() {
            plain = Some(raw.to_owned());
        }
    }
    plain
}

/// Picks the download name: `Content-Disposition` filename when
/// present, else the URL's last path segment, else the caller's
/// suggested name. The result always passes
/// [`sanitize_download_filename`].
#[must_use]
pub(crate) fn response_filename(
    headers: &[(String, String)],
    url: &Url,
    suggested_name: &str,
) -> String {
    let from_header = header_value(headers, "content-disposition")
        .and_then(content_disposition_filename)
        .filter(|name| !name.trim().is_empty());
    let candidate = match from_header {
        Some(name) => name,
        None => {
            let segment = url_last_segment(url);
            if segment.trim().is_empty() {
                suggested_name.to_owned()
            } else {
                segment.to_owned()
            }
        }
    };
    sanitize_download_filename(&candidate)
}

fn io_error(error: std::io::Error) -> NetError {
    NetError::Transport(format!("download file error: {error}"))
}

fn split_name(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(index) if index > 0 => (&name[..index], &name[index..]),
        _ => (name, ""),
    }
}

fn reserve_final_path(directory: &Path, name: &str) -> Result<(PathBuf, File), NetError> {
    let (stem, extension) = split_name(name);
    for index in 0..=MAX_DOWNLOAD_SUFFIX {
        let candidate_name = if index == 0 {
            name.to_owned()
        } else {
            format!("{stem}-{index}{extension}")
        };
        let candidate = directory.join(candidate_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io_error(error)),
        }
    }
    Err(NetError::Transport(
        "could not reserve a unique download file name".to_owned(),
    ))
}

fn create_temp_file(directory: &Path) -> Result<(PathBuf, File), NetError> {
    for _ in 0..MAX_TEMP_ATTEMPTS {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let candidate = directory.join(format!(".download-{}-{counter}.part", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(file) => return Ok((candidate, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io_error(error)),
        }
    }
    Err(NetError::Transport(
        "could not create a temporary download file".to_owned(),
    ))
}

/// A reserved final path plus an open temporary file in the same
/// directory, so the final rename stays on one filesystem.
pub(crate) struct DownloadTarget {
    final_path: PathBuf,
    temp_path: PathBuf,
    temp: File,
    reserved: Option<File>,
    written: u64,
    finished: bool,
}

impl DownloadTarget {
    /// Creates the directory, reserves the first free final name
    /// (`name`, `name-1`, `name-2`, ...), and opens a unique temp file.
    pub(crate) fn create(directory: &Path, name: &str) -> Result<Self, NetError> {
        if !directory.as_os_str().is_empty() {
            std::fs::create_dir_all(directory).map_err(io_error)?;
        }
        let (temp_path, temp) = create_temp_file(directory)?;
        let (final_path, reserved) = match reserve_final_path(directory, name) {
            Ok(pair) => pair,
            Err(error) => {
                let _ = std::fs::remove_file(&temp_path);
                return Err(error);
            }
        };
        Ok(Self {
            final_path,
            temp_path,
            temp,
            reserved: Some(reserved),
            written: 0,
            finished: false,
        })
    }

    /// Final path shown in download events.
    pub(crate) fn final_path(&self) -> &Path {
        &self.final_path
    }

    /// Writes one chunk, enforcing `max_bytes` across the whole file.
    pub(crate) fn write_chunk(&mut self, chunk: &[u8], max_bytes: usize) -> Result<u64, NetError> {
        let next = self.written.saturating_add(chunk.len() as u64);
        if next > max_bytes as u64 {
            return Err(NetError::ResponseTooLarge { max: max_bytes });
        }
        self.temp.write_all(chunk).map_err(io_error)?;
        self.written = next;
        Ok(next)
    }

    /// Flushes, syncs, and renames the temp file onto the reserved
    /// final path.
    pub(crate) fn finalize(mut self) -> Result<PathBuf, NetError> {
        self.temp.flush().map_err(io_error)?;
        self.temp.sync_all().map_err(io_error)?;
        drop(self.reserved.take());
        match std::fs::rename(&self.temp_path, &self.final_path) {
            Ok(()) => {
                self.finished = true;
                Ok(self.final_path.clone())
            }
            Err(first_error) => {
                // Windows refuses to replace an existing file. The
                // reserved placeholder is ours, so remove it and retry.
                if std::fs::remove_file(&self.final_path).is_ok()
                    && std::fs::rename(&self.temp_path, &self.final_path).is_ok()
                {
                    self.finished = true;
                    Ok(self.final_path.clone())
                } else {
                    Err(io_error(first_error))
                }
            }
        }
    }
}

impl Drop for DownloadTarget {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let _ = std::fs::remove_file(&self.temp_path);
        let _ = std::fs::remove_file(&self.final_path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> Option<PathBuf> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
        let directory = std::env::temp_dir().join(format!(
            "browser-net-download-{label}-{}-{counter}",
            std::process::id()
        ));
        match std::fs::create_dir_all(&directory) {
            Ok(()) => Some(directory),
            Err(_) => None,
        }
    }

    fn parse(text: &str) -> Option<Url> {
        Url::parse(text).ok()
    }

    fn entry_count(directory: &Path) -> usize {
        std::fs::read_dir(directory)
            .map(|entries| entries.count())
            .unwrap_or(usize::MAX)
    }

    #[test]
    fn content_disposition_name_is_sanitized() {
        let Some(url) = parse("https://example.com/fallback.bin") else {
            return;
        };
        let headers = vec![(
            "Content-Disposition".to_owned(),
            "attachment; filename=\"../../etc/passwd\"".to_owned(),
        )];
        assert_eq!(response_filename(&headers, &url, "suggested"), "passwd");
        let windows = vec![(
            "content-disposition".to_owned(),
            "attachment; filename=CON.txt".to_owned(),
        )];
        assert_eq!(response_filename(&windows, &url, "suggested"), "_CON.txt");
        let encoded = vec![(
            "Content-Disposition".to_owned(),
            "attachment; filename*=UTF-8''report%20final.pdf".to_owned(),
        )];
        assert_eq!(
            response_filename(&encoded, &url, "suggested"),
            "report final.pdf"
        );
    }

    #[test]
    fn url_segment_is_sanitized_without_header() {
        let Some(url) = parse("https://example.com/files/a%3Cb%3Ec.txt") else {
            return;
        };
        assert_eq!(response_filename(&[], &url, "suggested"), "a%3Cb%3Ec.txt");
        let Some(trailing) = parse("https://example.com/files/") else {
            return;
        };
        assert_eq!(
            response_filename(&[], &trailing, "suggested.bin"),
            "suggested.bin"
        );
    }

    #[test]
    fn target_reserves_numeric_suffixes() {
        let Some(directory) = temp_dir("suffix") else {
            return;
        };
        let first = DownloadTarget::create(&directory, "report.txt");
        let second = DownloadTarget::create(&directory, "report.txt");
        let third = DownloadTarget::create(&directory, "report.txt");
        let (Ok(first), Ok(second), Ok(third)) = (first, second, third) else {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        };
        let name = |target: &DownloadTarget| {
            target
                .final_path()
                .file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        };
        assert_eq!(name(&first), Some("report.txt".to_owned()));
        assert_eq!(name(&second), Some("report-1.txt".to_owned()));
        assert_eq!(name(&third), Some("report-2.txt".to_owned()));
        drop((first, second, third));
        assert_eq!(entry_count(&directory), 0);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn finalize_writes_and_keeps_the_file() {
        let Some(directory) = temp_dir("finalize") else {
            return;
        };
        let Ok(mut target) = DownloadTarget::create(&directory, "data.bin") else {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        };
        assert!(target.write_chunk(b"hello", 16).is_ok());
        let Ok(path) = target.finalize() else {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        };
        assert_eq!(std::fs::read(&path).ok(), Some(b"hello".to_vec()));
        assert_eq!(entry_count(&directory), 1);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn size_cap_removes_the_partial_download() {
        let Some(directory) = temp_dir("cap") else {
            return;
        };
        let Ok(mut target) = DownloadTarget::create(&directory, "big.bin") else {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        };
        assert!(target.write_chunk(b"123456", 10).is_ok());
        assert!(matches!(
            target.write_chunk(b"78901", 10),
            Err(NetError::ResponseTooLarge { max: 10 })
        ));
        drop(target);
        assert_eq!(entry_count(&directory), 0);
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn dropping_unfinished_target_removes_both_files() {
        let Some(directory) = temp_dir("drop") else {
            return;
        };
        let Ok(mut target) = DownloadTarget::create(&directory, "partial.bin") else {
            let _ = std::fs::remove_dir_all(&directory);
            return;
        };
        assert!(target.write_chunk(b"partial", 16).is_ok());
        assert_eq!(entry_count(&directory), 2);
        drop(target);
        assert_eq!(entry_count(&directory), 0);
        let _ = std::fs::remove_dir_all(&directory);
    }
}
