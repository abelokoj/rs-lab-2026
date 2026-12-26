//! Progressive HTTP/HTTPS byte-range loading built on `ureq`.
//!
//! Probes `HEAD` for `Accept-Ranges: bytes` and `Content-Length`, fetches 64 KiB aligned chunks on
//! demand for linearized PDFs via `rupdf_pdf::syntax::Available`, prioritizes random-jump missing
//! ranges, and falls back to cancellable sequential streaming when byte ranges are unavailable.

use std::fmt;
use std::io::Read;
use std::ops::Range;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rupdf_core::CancelToken;
use rupdf_pdf::syntax::Available;

use crate::error::ViewerError;

/// Default aligned byte-range chunk size (64 KiB).
pub const DEFAULT_CHUNK_SIZE: usize = 64 * 1024;

/// Default hard cap on downloaded document size (256 MiB).
pub const DEFAULT_MAX_DOWNLOAD_BYTES: usize = 256 * 1024 * 1024;

/// Configuration for [`HttpRangeSource`].
#[derive(Debug, Clone)]
pub struct HttpConfig {
    /// Aligned range request chunk size in bytes.
    pub chunk_size: usize,
    /// Maximum permitted document size in bytes (prevents OOM on malicious responses).
    pub max_bytes: usize,
    /// Maximum number of HTTP redirects followed safely.
    pub max_redirects: u32,
    /// TCP/TLS connect timeout.
    pub connect_timeout: Duration,
    /// Per-read socket timeout.
    pub read_timeout: Duration,
    /// Total timeout for a single request.
    pub request_timeout: Duration,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            chunk_size: DEFAULT_CHUNK_SIZE,
            max_bytes: DEFAULT_MAX_DOWNLOAD_BYTES,
            max_redirects: 10,
            connect_timeout: Duration::from_secs(15),
            read_timeout: Duration::from_secs(15),
            request_timeout: Duration::from_secs(60),
        }
    }
}

/// Metadata obtained from an HTTP `HEAD` probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeInfo {
    /// Whether the server advertises `Accept-Ranges: bytes`.
    pub supports_ranges: bool,
    /// Known total byte length from `Content-Length`, if provided.
    pub content_length: Option<usize>,
    /// Optional `Content-Type` header value.
    pub content_type: Option<String>,
}

/// Response to a single byte-range fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeResponse {
    /// HTTP status code (`206` for partial content, `200` if server ignored `Range`).
    pub status: u16,
    /// Start offset of the returned bytes.
    pub start: usize,
    /// Optional total length parsed from `Content-Range` or `Content-Length`.
    pub total_len: Option<usize>,
    /// Payload bytes returned by the server.
    pub bytes: Vec<u8>,
}

/// Snapshot of progressive download progress for status bars and accessibility announcements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpProgress {
    /// Total unique bytes downloaded so far.
    pub downloaded_bytes: usize,
    /// Known total file length, if advertised by the server.
    pub total_bytes: Option<usize>,
    /// Whether byte-range on-demand loading is active.
    pub range_mode: bool,
    /// Whether the entire file has been fetched.
    pub complete: bool,
}

/// Pluggable HTTP transport enabling deterministic offline tests alongside live `ureq` I/O.
pub trait HttpTransport: Send + Sync {
    /// Sends an HTTP `HEAD` probe to `url`.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::Http`] on transport, TLS, redirect, or status error.
    fn head(&self, url: &str, cancel: &CancelToken) -> Result<ProbeInfo, ViewerError>;

    /// Requests bytes `start..end` (half-open; translated to inclusive `Range: bytes=start-(end-1)`).
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::Http`] or [`ViewerError::Cancelled`].
    fn fetch_range(
        &self,
        url: &str,
        range: Range<usize>,
        max_bytes: usize,
        cancel: &CancelToken,
    ) -> Result<RangeResponse, ViewerError>;

    /// Streams the full resource sequentially, checking `cancel` between chunks and stopping if
    /// `max_bytes` would be exceeded.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::Http`] or [`ViewerError::Cancelled`].
    fn download_stream(
        &self,
        url: &str,
        max_bytes: usize,
        cancel: &CancelToken,
        on_progress: &mut dyn FnMut(usize, Option<usize>),
    ) -> Result<Vec<u8>, ViewerError>;
}

/// Validates that `url` uses a supported HTTP/HTTPS scheme and includes a non-empty authority.
///
/// When the `https` crate feature is enabled (the default), both `http://` and `https://` URLs
/// are accepted. When compiled without `https`, only `http://` URLs are permitted.
///
/// # Errors
///
/// Returns [`ViewerError::Http`] if the URL has a missing or unsupported scheme or no host.
pub fn validate_url_scheme(url: &str) -> Result<(), ViewerError> {
    let trimmed = url.trim();
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return Err(ViewerError::Http(format!(
            "invalid URL `{url}`: missing `http://` or `https://` scheme"
        )));
    };
    if rest.is_empty() || rest.starts_with('/') {
        return Err(ViewerError::Http(format!(
            "invalid URL `{url}`: missing host authority"
        )));
    }
    if scheme.eq_ignore_ascii_case("http") {
        return Ok(());
    }
    if scheme.eq_ignore_ascii_case("https") {
        #[cfg(feature = "https")]
        {
            return Ok(());
        }
        #[cfg(not(feature = "https"))]
        {
            return Err(ViewerError::Http(String::from(
                "HTTPS support is disabled (enable the `https` crate feature)",
            )));
        }
    }
    Err(ViewerError::Http(format!(
        "unsupported URL scheme `{scheme}` (expected `http` or `https`)"
    )))
}

/// Production [`HttpTransport`] backed by `ureq` with timeouts, redirect limits, and pure-Rust
/// `WebPKI` TLS 1.3 certificate verification (enabled by default via the `https` feature).
#[derive(Debug, Clone)]
pub struct UreqTransport {
    agent: ureq::Agent,
}

impl UreqTransport {
    /// Constructs a new [`UreqTransport`] honoring `config`.
    #[must_use]
    pub fn new(config: &HttpConfig) -> Self {
        let builder = ureq::config::Config::builder()
            .http_status_as_error(false)
            .max_redirects(config.max_redirects)
            .timeout_connect(Some(config.connect_timeout))
            .timeout_per_read(Some(config.read_timeout))
            .timeout_per_call(Some(config.request_timeout))
            .user_agent(concat!("rupdf-viewer/", env!("CARGO_PKG_VERSION")));
        #[cfg(feature = "https")]
        let builder = builder.tls_config(
            ureq::tls::TlsConfig::builder()
                .provider(ureq::tls::TlsProvider::Rustls)
                .unversioned_rustls_crypto_provider(Arc::new(rustls_pure::provider()))
                .build(),
        );
        let ureq_cfg = builder.build();
        Self {
            agent: ureq::Agent::new_with_config(ureq_cfg),
        }
    }
}

impl HttpTransport for UreqTransport {
    fn head(&self, url: &str, cancel: &CancelToken) -> Result<ProbeInfo, ViewerError> {
        cancel.check()?;
        validate_url_scheme(url)?;
        let response = self
            .agent
            .head(url)
            .call()
            .map_err(|err| ViewerError::Http(format!("HEAD {url} failed: {err}")))?;
        let status = response.status().as_u16();
        if status >= 400 && status != 405 {
            return Err(ViewerError::Http(format!(
                "HEAD {url} returned HTTP {status}"
            )));
        }
        let supports_ranges = response
            .headers()
            .get("accept-ranges")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("bytes"));
        let content_length = response
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<usize>().ok());
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        Ok(ProbeInfo {
            supports_ranges,
            content_length,
            content_type,
        })
    }

    fn fetch_range(
        &self,
        url: &str,
        range: Range<usize>,
        max_bytes: usize,
        cancel: &CancelToken,
    ) -> Result<RangeResponse, ViewerError> {
        cancel.check()?;
        validate_url_scheme(url)?;
        if range.is_empty() {
            return Ok(RangeResponse {
                status: 206,
                start: range.start,
                total_len: None,
                bytes: Vec::new(),
            });
        }
        let end_inclusive = range.end.saturating_sub(1);
        let range_header = format!("bytes={}-{end_inclusive}", range.start);
        let mut response = self
            .agent
            .get(url)
            .header("Range", &range_header)
            .call()
            .map_err(|err| {
                ViewerError::Http(format!("GET {url} ({range_header}) failed: {err}"))
            })?;
        let status = response.status().as_u16();
        if status != 206 && status != 200 {
            return Err(ViewerError::Http(format!(
                "GET {url} ({range_header}) returned HTTP {status}"
            )));
        }
        let content_range = response
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range);
        let header_len = response
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<usize>().ok());

        let (start, total_len) = match (status, content_range) {
            (206, Some((cr_start, _cr_end, cr_total))) => (cr_start, cr_total),
            (206, None) => (range.start, None),
            _ => (0, header_len),
        };
        if let Some(total) = total_len
            && total > max_bytes
        {
            return Err(ViewerError::Http(format!(
                "remote document size {total} bytes exceeds limit of {max_bytes} bytes"
            )));
        }

        let mut reader = response
            .body_mut()
            .with_config()
            .limit(max_bytes as u64)
            .reader();
        let bytes = read_cancellable(&mut reader, max_bytes, cancel, &mut |_, _| {})?;
        Ok(RangeResponse {
            status,
            start,
            total_len,
            bytes,
        })
    }

    fn download_stream(
        &self,
        url: &str,
        max_bytes: usize,
        cancel: &CancelToken,
        on_progress: &mut dyn FnMut(usize, Option<usize>),
    ) -> Result<Vec<u8>, ViewerError> {
        cancel.check()?;
        validate_url_scheme(url)?;
        let mut response = self
            .agent
            .get(url)
            .call()
            .map_err(|err| ViewerError::Http(format!("GET {url} failed: {err}")))?;
        let status = response.status().as_u16();
        if status >= 400 {
            return Err(ViewerError::Http(format!(
                "GET {url} returned HTTP {status}"
            )));
        }
        let total_len = response
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<usize>().ok());
        if let Some(total) = total_len
            && total > max_bytes
        {
            return Err(ViewerError::Http(format!(
                "remote document size {total} bytes exceeds limit of {max_bytes} bytes"
            )));
        }
        let mut reader = response
            .body_mut()
            .with_config()
            .limit(max_bytes as u64)
            .reader();
        read_cancellable(&mut reader, max_bytes, cancel, &mut |done, _| {
            on_progress(done, total_len);
        })
    }
}

fn read_cancellable(
    reader: &mut impl Read,
    max_bytes: usize,
    cancel: &CancelToken,
    on_progress: &mut dyn FnMut(usize, Option<usize>),
) -> Result<Vec<u8>, ViewerError> {
    let mut out = Vec::new();
    let mut buf = [0_u8; 16 * 1024];
    loop {
        cancel.check()?;
        let n = reader
            .read(&mut buf)
            .map_err(|err| ViewerError::Http(format!("read failed: {err}")))?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > max_bytes {
            return Err(ViewerError::Http(format!(
                "download exceeded configured limit of {max_bytes} bytes"
            )));
        }
        out.extend_from_slice(&buf[..n]);
        on_progress(out.len(), None);
    }
    Ok(out)
}

/// Parses an RFC 9110 `Content-Range` header (`bytes <start>-<end>/<total|*>`) into
/// `(start, end_exclusive, total_len)`.
#[must_use]
pub fn parse_content_range(header: &str) -> Option<(usize, usize, Option<usize>)> {
    let trimmed = header.trim();
    let rest = trimmed
        .strip_prefix("bytes ")
        .or_else(|| trimmed.strip_prefix("BYTES "))?;
    let (span, total_str) = rest.trim().split_once('/')?;
    let (start_str, end_str) = span.trim().split_once('-')?;
    let start: usize = start_str.trim().parse().ok()?;
    let end_inclusive: usize = end_str.trim().parse().ok()?;
    if end_inclusive < start {
        return None;
    }
    let end_exclusive = end_inclusive.checked_add(1)?;
    let total = if total_str.trim() == "*" {
        None
    } else {
        Some(total_str.trim().parse::<usize>().ok()?)
    };
    Some((start, end_exclusive, total))
}

#[derive(Debug)]
struct InnerState {
    buffer: Vec<u8>,
    ranges: Vec<Range<usize>>,
    streamed_bytes: usize,
    total_len: Option<usize>,
    supports_ranges: bool,
    complete: bool,
}

impl InnerState {
    fn insert_slice(&mut self, start: usize, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let end = start.saturating_add(bytes.len());
        if self.buffer.len() < end {
            self.buffer.resize(end, 0);
        }
        self.buffer[start..end].copy_from_slice(bytes);
        self.ranges.push(start..end);
        self.ranges.sort_by_key(|r| r.start);
        let mut merged: Vec<Range<usize>> = Vec::with_capacity(self.ranges.len());
        for range in self.ranges.drain(..) {
            match merged.last_mut() {
                Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
                _ => merged.push(range),
            }
        }
        self.ranges = merged;
        if let Some(total) = self.total_len
            && matches!(self.ranges.as_slice(), [only] if only.start == 0 && only.end >= total)
        {
            self.complete = true;
        }
    }

    fn downloaded_bytes(&self) -> usize {
        let ranged: usize = self
            .ranges
            .iter()
            .map(|r| r.end.saturating_sub(r.start))
            .sum();
        ranged.max(self.streamed_bytes)
    }

    fn missing_subranges(&self, wanted: Range<usize>) -> Vec<Range<usize>> {
        let mut cursor = wanted.start;
        let mut missing = Vec::new();
        for present in &self.ranges {
            if present.end <= cursor {
                continue;
            }
            if present.start >= wanted.end {
                break;
            }
            if present.start > cursor {
                missing.push(cursor..present.start.min(wanted.end));
            }
            cursor = cursor.max(present.end);
            if cursor >= wanted.end {
                break;
            }
        }
        if cursor < wanted.end {
            missing.push(cursor..wanted.end);
        }
        missing
    }
}

/// Progressive HTTP/HTTPS document byte source supporting on-demand byte ranges and streaming
/// fallback. Thread-safe (`Send + Sync + 'static`).
pub struct HttpRangeSource {
    url: String,
    config: HttpConfig,
    transport: Arc<dyn HttpTransport>,
    state: Mutex<InnerState>,
}

impl fmt::Debug for HttpRangeSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let progress = self.progress();
        f.debug_struct("HttpRangeSource")
            .field("url", &self.url)
            .field("progress", &progress)
            .finish()
    }
}

impl HttpRangeSource {
    /// Creates a source targeting `url` using the default `ureq` transport.
    #[must_use]
    pub fn new(url: impl Into<String>, config: HttpConfig) -> Self {
        let transport = Arc::new(UreqTransport::new(&config));
        Self::with_transport(url, config, transport)
    }

    /// Creates a source backed by a custom [`HttpTransport`] (for tests or custom proxies).
    #[must_use]
    pub fn with_transport(
        url: impl Into<String>,
        config: HttpConfig,
        transport: Arc<dyn HttpTransport>,
    ) -> Self {
        Self {
            url: url.into(),
            config,
            transport,
            state: Mutex::new(InnerState {
                buffer: Vec::new(),
                ranges: Vec::new(),
                streamed_bytes: 0,
                total_len: None,
                supports_ranges: false,
                complete: false,
            }),
        }
    }

    /// Returns the source URL.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }

    /// Probes the server via `HEAD` and fetches the initial header chunk (for range-capable
    /// servers) or streams the full file sequentially when ranges are unsupported.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::Http`] or [`ViewerError::Cancelled`].
    pub fn initialize(&self, cancel: &CancelToken) -> Result<HttpProgress, ViewerError> {
        self.initialize_with_progress(cancel, |_| {})
    }

    /// Probes the server via `HEAD` and fetches the initial chunk (or streams the full file),
    /// reporting live [`HttpProgress`] updates via `on_progress`.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::Http`] or [`ViewerError::Cancelled`].
    pub fn initialize_with_progress(
        &self,
        cancel: &CancelToken,
        mut on_progress: impl FnMut(HttpProgress),
    ) -> Result<HttpProgress, ViewerError> {
        let probe = self.transport.head(&self.url, cancel)?;
        if let Some(total) = probe.content_length
            && total > self.config.max_bytes
        {
            return Err(ViewerError::Http(format!(
                "remote file size {total} bytes exceeds limit of {} bytes",
                self.config.max_bytes
            )));
        }

        if probe.supports_ranges
            && let Some(total) = probe.content_length
            && total > 0
        {
            {
                let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                st.supports_ranges = true;
                st.total_len = Some(total);
                st.buffer.resize(total, 0);
            }
            on_progress(self.progress());
            let head_end = self.config.chunk_size.min(total);
            let progress = self.ensure_range(0..head_end, cancel)?;
            on_progress(progress);
            return Ok(progress);
        }

        if let Some(total) = probe.content_length {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.total_len = Some(total);
        }
        on_progress(self.progress());

        // Server does not advertise Accept-Ranges: bytes (or length is unknown); stream sequentially.
        let mut report = |done: usize, total: Option<usize>| {
            let snap = {
                let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                st.streamed_bytes = done;
                if let Some(t) = total {
                    st.total_len = Some(t);
                }
                HttpProgress {
                    downloaded_bytes: st.downloaded_bytes(),
                    total_bytes: st.total_len,
                    range_mode: false,
                    complete: false,
                }
            };
            on_progress(snap);
        };
        let full = self.transport.download_stream(
            &self.url,
            self.config.max_bytes,
            cancel,
            &mut report,
        )?;
        let len = full.len();
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.buffer = full;
        st.ranges = if len > 0 {
            std::iter::once(0..len).collect()
        } else {
            Vec::new()
        };
        st.streamed_bytes = len;
        st.total_len = Some(len);
        st.supports_ranges = false;
        st.complete = true;
        drop(st);
        let final_progress = self.progress();
        on_progress(final_progress);
        Ok(final_progress)
    }

    /// Ensures every byte in `wanted` has been downloaded, issuing chunk-aligned HTTP `Range`
    /// requests only for missing gaps.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::Http`] or [`ViewerError::Cancelled`].
    pub fn ensure_range(
        &self,
        wanted: Range<usize>,
        cancel: &CancelToken,
    ) -> Result<HttpProgress, ViewerError> {
        cancel.check()?;
        let (gaps, supports_ranges, total_len) = {
            let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.complete {
                return Ok(HttpProgress {
                    downloaded_bytes: st.downloaded_bytes(),
                    total_bytes: st.total_len,
                    range_mode: st.supports_ranges,
                    complete: true,
                });
            }
            let clamped_end = st
                .total_len
                .map_or(wanted.end, |total| wanted.end.min(total));
            let clamped = wanted.start.min(clamped_end)..clamped_end;
            (
                st.missing_subranges(clamped),
                st.supports_ranges,
                st.total_len,
            )
        };

        if gaps.is_empty() {
            return Ok(self.progress());
        }
        if !supports_ranges {
            return self.download_remaining(cancel);
        }

        let chunk = self.config.chunk_size.max(4096);
        for gap in gaps {
            cancel.check()?;
            let aligned_start = (gap.start / chunk) * chunk;
            let mut aligned_end = gap.end.div_ceil(chunk).saturating_mul(chunk);
            if let Some(total) = total_len {
                aligned_end = aligned_end.min(total);
            }
            let resp = self.transport.fetch_range(
                &self.url,
                aligned_start..aligned_end,
                self.config.max_bytes,
                cancel,
            )?;
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if resp.status == 200 {
                // Server ignored Range and sent the full payload.
                let len = resp.bytes.len();
                st.buffer = resp.bytes;
                st.ranges = if len > 0 {
                    std::iter::once(0..len).collect()
                } else {
                    Vec::new()
                };
                st.total_len = Some(len);
                st.supports_ranges = false;
                st.complete = true;
                break;
            }
            if let Some(total) = resp.total_len
                && total <= self.config.max_bytes
            {
                st.total_len = Some(total);
                if st.buffer.len() < total {
                    st.buffer.resize(total, 0);
                }
            }
            st.insert_slice(resp.start, &resp.bytes);
        }

        Ok(self.progress())
    }

    /// Downloads the entire file sequentially (fallback for non-linearized or range-less files).
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::Http`] or [`ViewerError::Cancelled`].
    pub fn download_remaining(&self, cancel: &CancelToken) -> Result<HttpProgress, ViewerError> {
        self.download_remaining_with_progress(cancel, |_| {})
    }

    /// Downloads the entire file sequentially while emitting live [`HttpProgress`] updates.
    ///
    /// # Errors
    ///
    /// Returns [`ViewerError::Http`] or [`ViewerError::Cancelled`].
    pub fn download_remaining_with_progress(
        &self,
        cancel: &CancelToken,
        mut on_progress: impl FnMut(HttpProgress),
    ) -> Result<HttpProgress, ViewerError> {
        let mut report = |done: usize, total: Option<usize>| {
            let snap = {
                let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                st.streamed_bytes = st.streamed_bytes.max(done);
                if let Some(t) = total {
                    st.total_len = Some(t);
                }
                HttpProgress {
                    downloaded_bytes: st.downloaded_bytes(),
                    total_bytes: st.total_len,
                    range_mode: st.supports_ranges,
                    complete: false,
                }
            };
            on_progress(snap);
        };
        let data = self.transport.download_stream(
            &self.url,
            self.config.max_bytes,
            cancel,
            &mut report,
        )?;
        let len = data.len();
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.buffer = data;
        st.ranges = if len > 0 {
            std::iter::once(0..len).collect()
        } else {
            Vec::new()
        };
        st.streamed_bytes = len;
        st.total_len = Some(len);
        st.complete = true;
        drop(st);
        let final_progress = self.progress();
        on_progress(final_progress);
        Ok(final_progress)
    }

    /// Returns a snapshot of the downloaded byte buffer and its [`Available`] range map (or `None`
    /// when the file is already complete and can be opened without progressive tracking).
    #[must_use]
    pub fn snapshot(&self) -> (Arc<[u8]>, Option<Available>) {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let bytes: Arc<[u8]> = Arc::from(st.buffer.as_slice());
        if st.complete {
            (bytes, None)
        } else {
            let total_len = st.total_len.unwrap_or(st.buffer.len());
            (
                bytes,
                Some(Available {
                    total_len,
                    ranges: st.ranges.clone(),
                }),
            )
        }
    }

    /// Returns current download progress statistics.
    #[must_use]
    pub fn progress(&self) -> HttpProgress {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        HttpProgress {
            downloaded_bytes: st.downloaded_bytes(),
            total_bytes: st.total_len,
            range_mode: st.supports_ranges,
            complete: st.complete,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct MockHttp {
        data: Vec<u8>,
        supports_ranges: bool,
        range_calls: AtomicUsize,
        stream_calls: AtomicUsize,
    }

    impl HttpTransport for MockHttp {
        fn head(&self, _url: &str, cancel: &CancelToken) -> Result<ProbeInfo, ViewerError> {
            cancel.check()?;
            Ok(ProbeInfo {
                supports_ranges: self.supports_ranges,
                content_length: Some(self.data.len()),
                content_type: Some("application/pdf".to_owned()),
            })
        }

        fn fetch_range(
            &self,
            _url: &str,
            range: Range<usize>,
            _max_bytes: usize,
            cancel: &CancelToken,
        ) -> Result<RangeResponse, ViewerError> {
            cancel.check()?;
            self.range_calls.fetch_add(1, Ordering::Relaxed);
            let start = range.start.min(self.data.len());
            let end = range.end.min(self.data.len());
            Ok(RangeResponse {
                status: 206,
                start,
                total_len: Some(self.data.len()),
                bytes: self.data[start..end].to_vec(),
            })
        }

        fn download_stream(
            &self,
            _url: &str,
            max_bytes: usize,
            cancel: &CancelToken,
            on_progress: &mut dyn FnMut(usize, Option<usize>),
        ) -> Result<Vec<u8>, ViewerError> {
            cancel.check()?;
            self.stream_calls.fetch_add(1, Ordering::Relaxed);
            if self.data.len() > max_bytes {
                return Err(ViewerError::Http("exceeds max_bytes".to_owned()));
            }
            on_progress(self.data.len(), Some(self.data.len()));
            Ok(self.data.clone())
        }
    }

    #[test]
    fn parses_content_range_headers() {
        assert_eq!(
            parse_content_range("bytes 0-1023/4096"),
            Some((0, 1024, Some(4096)))
        );
        assert_eq!(
            parse_content_range("bytes 100-199/*"),
            Some((100, 200, None))
        );
        assert_eq!(parse_content_range("bytes 50-10/100"), None);
        assert_eq!(parse_content_range("items 0-5/10"), None);
    }

    #[test]
    fn progressive_range_fetch_and_random_jump_skip_middle() {
        let payload: Vec<u8> = (0..20_000_u32).map(|i| (i % 251) as u8).collect();
        let mock = Arc::new(MockHttp {
            data: payload.clone(),
            supports_ranges: true,
            range_calls: AtomicUsize::new(0),
            stream_calls: AtomicUsize::new(0),
        });
        let cfg = HttpConfig {
            chunk_size: 4096,
            ..HttpConfig::default()
        };
        let src = HttpRangeSource::with_transport("https://example.com/doc.pdf", cfg, mock.clone());
        let cancel = CancelToken::new();

        let p1 = src.initialize(&cancel).expect("init");
        assert!(p1.range_mode);
        assert!(!p1.complete);
        assert_eq!(p1.downloaded_bytes, 4096);

        // Random jump to tail without downloading middle chunks.
        let p2 = src.ensure_range(16_384..20_000, &cancel).expect("tail");
        assert_eq!(mock.range_calls.load(Ordering::Relaxed), 2);
        assert!(!p2.complete);
        let (buf, avail) = src.snapshot();
        let avail = avail.expect("partial");
        assert_eq!(avail.ranges, vec![0..4096, 16_384..20_000]);
        assert_eq!(&buf[0..4096], &payload[0..4096]);
        assert_eq!(&buf[16_384..20_000], &payload[16_384..20_000]);

        // Requesting an already-cached slice triggers zero extra HTTP calls.
        let _ = src.ensure_range(100..500, &cancel).expect("cached");
        assert_eq!(mock.range_calls.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn falls_back_to_streaming_and_enforces_limits_and_cancel() {
        let payload = vec![42_u8; 8192];
        let mock = Arc::new(MockHttp {
            data: payload.clone(),
            supports_ranges: false,
            range_calls: AtomicUsize::new(0),
            stream_calls: AtomicUsize::new(0),
        });
        let src = HttpRangeSource::with_transport(
            "http://example.com/non-range.pdf",
            HttpConfig::default(),
            mock.clone(),
        );
        let p = src.initialize(&CancelToken::new()).expect("stream");
        assert!(p.complete);
        assert_eq!(mock.stream_calls.load(Ordering::Relaxed), 1);
        assert_eq!(src.snapshot().0.as_ref(), payload.as_slice());

        // Oversized document fails before allocating.
        let tiny_cfg = HttpConfig {
            max_bytes: 1024,
            ..HttpConfig::default()
        };
        let limited =
            HttpRangeSource::with_transport("http://example.com/big.pdf", tiny_cfg, mock.clone());
        assert!(limited.initialize(&CancelToken::new()).is_err());

        // Cancelled token stops cleanly.
        let cancelled = CancelToken::new();
        cancelled.cancel();
        let src2 = HttpRangeSource::with_transport(
            "http://example.com/x.pdf",
            HttpConfig::default(),
            mock,
        );
        assert!(matches!(
            src2.initialize(&cancelled),
            Err(ViewerError::Cancelled)
        ));
    }

    #[test]
    fn ureq_transport_initializes_pure_rust_tls_and_validates_https_urls() {
        let transport = UreqTransport::new(&HttpConfig::default());
        assert_eq!(transport.agent.config().max_redirects(), 10);
        assert!(!transport.agent.config().http_status_as_error());

        assert!(validate_url_scheme("http://example.com/document.pdf").is_ok());
        assert!(validate_url_scheme("ftp://example.com/document.pdf").is_err());
        assert!(validate_url_scheme("file:///tmp/document.pdf").is_err());
        assert!(validate_url_scheme("https:///missing-host").is_err());
        assert!(validate_url_scheme("missing-scheme.pdf").is_err());

        #[cfg(feature = "https")]
        {
            let tls = transport.agent.config().tls_config();
            assert_eq!(tls.provider(), ureq::tls::TlsProvider::Rustls);
            assert!(!tls.disable_verification());
            let crypto = tls
                .unversioned_rustls_crypto_provider()
                .as_ref()
                .expect("pure-Rust TLS crypto provider configured");
            assert!(!crypto.cipher_suites.is_empty());
            assert!(validate_url_scheme("https://example.com/document.pdf").is_ok());
            assert!(validate_url_scheme("HTTPS://EXAMPLE.COM/range.pdf").is_ok());
        }

        #[cfg(not(feature = "https"))]
        {
            assert!(validate_url_scheme("https://example.com/document.pdf").is_err());
        }
    }
}
