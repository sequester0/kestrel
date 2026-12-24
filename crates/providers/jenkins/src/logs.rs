//! [`LogStreamProvider`] implementation: Jenkins build logs via `progressiveText`.

use std::time::Duration;

use async_trait::async_trait;
use kestrel_core::{CoreError, CoreResult, LogLine, LogRequest, LogStreamProvider, ResourceKind};
use kestrel_provider_http::reqwest::{
    self,
    header::{HOST, HeaderMap},
};
use kestrel_provider_http::{HttpAuth, map_reqwest_error, map_status_error};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::path;
use crate::provider::JenkinsProvider;

/// Capacity of the bounded line channel; the UI drains it faster than Jenkins emits.
pub const LOG_CHANNEL_CAPACITY: usize = 1024;

/// Delay between progressive log polls while following a running build.
pub const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Label of the log target kind served by this provider.
const BUILD_LABEL: &str = "Build";

/// Maximum number of log bytes buffered from one response or partial line.
pub(crate) const MAX_BUFFERED_LOG_BYTES: usize = 256 * 1024;

#[async_trait]
impl LogStreamProvider for JenkinsProvider {
    async fn stream_logs(
        &self,
        request: LogRequest,
    ) -> CoreResult<mpsc::Receiver<CoreResult<LogLine>>> {
        let LogRequest {
            target,
            follow,
            tail_lines,
            cancel,
            ..
        } = request;
        if let Some(kind) = &target.kind
            && kind != &ResourceKind::Other(BUILD_LABEL.to_string())
        {
            return Err(CoreError::Unsupported(
                "Jenkins logs are only available for builds",
            ));
        }

        let job_path = target
            .namespace
            .as_deref()
            .map(str::trim)
            .filter(|namespace| !namespace.is_empty())
            .ok_or_else(|| {
                CoreError::InvalidProfile("Jenkins log target is missing the job path".to_string())
            })?;
        let build_number: u64 = target.name.trim().parse().map_err(|_| {
            CoreError::InvalidProfile(format!(
                "Jenkins build number `{}` is not a number",
                target.name
            ))
        })?;

        let build_url = path::build_url(self.base_url(), job_path, build_number);
        let (sender, receiver) = mpsc::channel(LOG_CHANNEL_CAPACITY);
        let stream = BuildLogStream {
            client: self.http_client().clone(),
            host_header: self.http_target().host_header.clone(),
            auth: self.http_target().auth.clone(),
            build_url,
            sender,
            follow,
            tail_lines,
            cancel,
        };
        tokio::spawn(stream.run());

        Ok(receiver)
    }
}

/// Per-build state of one streaming task.
struct BuildLogStream {
    client: reqwest::Client,
    host_header: String,
    auth: Option<HttpAuth>,
    build_url: String,
    sender: mpsc::Sender<CoreResult<LogLine>>,
    follow: bool,
    tail_lines: Option<usize>,
    cancel: CancellationToken,
}

impl BuildLogStream {
    async fn run(self) {
        let mut offset = 0u64;
        let mut buffer = LineBuffer::default();
        let mut first_chunk = true;

        loop {
            let url = path::progressive_log_api(&self.build_url, offset);
            let mut request = self.client.get(url).header(HOST, &self.host_header);
            if let Some(auth) = &self.auth {
                request = auth.apply(request);
            }

            // A closed tab must stop the poll even while the request is in flight.
            let response = tokio::select! {
                _ = self.cancel.cancelled() => return,
                response = request.send() => match response {
                    Ok(response) => response,
                    Err(err) => {
                        self.send_error(map_reqwest_error(err)).await;
                        return;
                    }
                },
            };

            let status = response.status();
            if !status.is_success() {
                let body = match self.response_text(response).await {
                    Some(Ok(body)) => body,
                    Some(Err(_)) => String::new(),
                    None => return,
                };
                self.send_error(map_status_error(status, &body)).await;
                return;
            }

            let headers = response.headers().clone();
            let more = header_is_true(&headers, "x-more-data");
            let next_offset = header_u64(&headers, "x-text-size");
            let (text, read_bytes) = match self.response_tail(response).await {
                Some(Ok(tail)) => tail,
                Some(Err(err)) => {
                    self.send_error(map_reqwest_error(err)).await;
                    return;
                }
                None => return,
            };

            let previous = offset;
            offset = next_offset.unwrap_or_else(|| previous.saturating_add(read_bytes as u64));

            // `tail_lines` only trims the first page; later pages continue where it ended.
            let tail = if first_chunk { self.tail_lines } else { None };
            first_chunk = false;

            for line in buffer.push_chunk(&text, tail) {
                if !self.send_line(line).await {
                    return;
                }
            }

            if !self.follow || !more {
                // Snapshot mode reads one pass and exits instead of looping while `more` stays
                // true; follow mode waits for new output while the build is still writing.
                break;
            }

            if offset <= previous && text.is_empty() {
                tracing::debug!(
                    build = %self.build_url,
                    "Jenkins log poll made no progress; waiting for the build"
                );
            }

            tokio::select! {
                _ = self.cancel.cancelled() => return,
                _ = tokio::time::sleep(POLL_INTERVAL) => {}
            }
        }

        if let Some(line) = buffer.finish() {
            let _ = self.send_line(line).await;
        }
    }

    /// Reads a response body while still honoring cancellation.
    async fn response_text(
        &self,
        response: reqwest::Response,
    ) -> Option<Result<String, reqwest::Error>> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => None,
            result = response.text() => Some(result),
        }
    }

    /// Streams a response body while honoring cancellation and retaining only its tail.
    ///
    /// Jenkins can serve a multi-megabyte build log in one `progressiveText` response. Keeping at
    /// most [`MAX_BUFFERED_LOG_BYTES`] of the end of that response preserves the most useful lines
    /// for diagnostics without risking an out-of-memory failure.
    async fn response_tail(
        &self,
        mut response: reqwest::Response,
    ) -> Option<Result<(String, usize), reqwest::Error>> {
        let mut tail = TailBuffer::default();
        loop {
            let chunk = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => return None,
                chunk = response.chunk() => match chunk {
                    Ok(chunk) => chunk,
                    Err(err) => return Some(Err(err)),
                },
            };
            let Some(chunk) = chunk else {
                break;
            };
            tail.push(&chunk);
        }
        let read_bytes = tail.total_bytes();
        Some(Ok((tail.into_string(), read_bytes)))
    }

    /// Sends one line, returning false when the consumer is gone or the stream was cancelled.
    async fn send_line(&self, line: String) -> bool {
        tokio::select! {
            _ = self.cancel.cancelled() => false,
            result = self.sender.send(Ok(LogLine::new(line))) => result.is_ok(),
        }
    }

    /// Sends a terminal error without blocking cancellation.
    async fn send_error(&self, error: CoreError) {
        tokio::select! {
            _ = self.cancel.cancelled() => {}
            _ = self.sender.send(Err(error)) => {}
        }
    }
}

/// Bounded byte buffer that keeps only the tail of a log response.
#[derive(Debug, Default)]
pub(crate) struct TailBuffer {
    bytes: Vec<u8>,
    total_bytes: usize,
}

impl TailBuffer {
    /// Appends `chunk`, discarding the oldest bytes once the buffer exceeds the cap.
    pub(crate) fn push(&mut self, chunk: &[u8]) {
        self.total_bytes = self.total_bytes.saturating_add(chunk.len());
        if chunk.len() >= MAX_BUFFERED_LOG_BYTES {
            self.bytes.clear();
            self.bytes
                .extend_from_slice(&chunk[chunk.len() - MAX_BUFFERED_LOG_BYTES..]);
            return;
        }
        let allowed_existing = MAX_BUFFERED_LOG_BYTES.saturating_sub(chunk.len());
        if self.bytes.len() > allowed_existing {
            let excess = self.bytes.len() - allowed_existing;
            self.bytes.drain(..excess);
        }
        self.bytes.extend_from_slice(chunk);
    }

    /// Total number of bytes pushed, including bytes already discarded.
    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Converts the retained tail into lossy UTF-8 text.
    pub(crate) fn into_string(self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

/// Trims `text` from the front so it fits in `max_bytes` on a UTF-8 boundary.
fn trim_to_tail(text: &mut String, max_bytes: usize) {
    if text.len() <= max_bytes {
        return;
    }
    let mut start = text.len() - max_bytes;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text.drain(..start);
}

/// Reassembles complete lines from arbitrary `progressiveText` chunks.
///
/// Jenkins may split a line across two responses, so the trailing partial line is kept until the
/// next chunk completes it (or [`LineBuffer::finish`] flushes it at the end of the build).
#[derive(Debug, Default)]
pub(crate) struct LineBuffer {
    pending: String,
}

impl LineBuffer {
    /// Appends `chunk` and returns the complete lines it finished.
    ///
    /// When `tail_lines` is set, only the last N complete lines of this chunk are returned. The
    /// pending partial line is never trimmed.
    pub(crate) fn push_chunk(&mut self, chunk: &str, tail_lines: Option<usize>) -> Vec<String> {
        let mut combined = std::mem::take(&mut self.pending);
        combined.push_str(chunk);

        let mut parts: Vec<&str> = combined.split('\n').collect();
        self.pending = parts.pop().unwrap_or_default().to_string();
        trim_to_tail(&mut self.pending, MAX_BUFFERED_LOG_BYTES);

        let mut lines: Vec<String> = parts
            .into_iter()
            .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
            .collect();

        if let Some(tail) = tail_lines
            && lines.len() > tail
        {
            let excess = lines.len() - tail;
            lines.drain(..excess);
        }

        lines
    }

    /// Trailing bytes that did not end with a newline yet.
    #[cfg(test)]
    pub(crate) fn pending(&self) -> &str {
        &self.pending
    }

    /// Flushes the last partial line at the end of the stream.
    pub(crate) fn finish(&mut self) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }
        let line = std::mem::take(&mut self.pending);
        Some(line.strip_suffix('\r').unwrap_or(&line).to_string())
    }
}

/// Reads an integer response header.
fn header_u64(headers: &HeaderMap, name: &str) -> Option<u64> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok())
}

/// Whether a header is present and equals `true` (case-insensitive).
fn header_is_true(headers: &HeaderMap, name: &str) -> bool {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("true"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_reassemble_mid_line() {
        let mut buffer = LineBuffer::default();

        assert_eq!(
            buffer.push_chunk("line one\nline t", None),
            vec!["line one".to_string()]
        );
        assert_eq!(buffer.pending(), "line t");

        assert_eq!(
            buffer.push_chunk("wo\nline three\n", None),
            vec!["line two".to_string(), "line three".to_string()]
        );
        assert_eq!(buffer.pending(), "");
        assert_eq!(buffer.finish(), None);
    }

    #[test]
    fn finish_flushes_the_remaining_partial_line() {
        let mut buffer = LineBuffer::default();
        assert!(buffer.push_chunk("no newline yet", None).is_empty());
        assert_eq!(buffer.finish(), Some("no newline yet".to_string()));
        assert_eq!(buffer.finish(), None);
    }

    #[test]
    fn tail_lines_keeps_the_last_complete_lines_of_the_first_chunk() {
        let mut buffer = LineBuffer::default();
        let lines = buffer.push_chunk("one\ntwo\nthree\npartial", Some(2));

        assert_eq!(lines, vec!["two".to_string(), "three".to_string()]);
        assert_eq!(buffer.pending(), "partial");

        // Later chunks are not trimmed by the first-chunk tail.
        assert_eq!(
            buffer.push_chunk(" line\nfour\n", None),
            vec!["partial line".to_string(), "four".to_string()]
        );
    }

    #[test]
    fn tail_lines_zero_drops_all_complete_lines_of_the_first_chunk() {
        let mut buffer = LineBuffer::default();
        assert!(buffer.push_chunk("one\ntwo\npartial", Some(0)).is_empty());
        assert_eq!(buffer.pending(), "partial");
    }

    #[test]
    fn crlf_line_endings_are_normalized() {
        let mut buffer = LineBuffer::default();
        assert_eq!(
            buffer.push_chunk("one\r\ntwo\r\n", None),
            vec!["one".to_string(), "two".to_string()]
        );
        assert!(buffer.push_chunk("three\r", None).is_empty());
        assert_eq!(buffer.pending(), "three\r");
        assert_eq!(buffer.finish(), Some("three".to_string()));
    }

    #[test]
    fn empty_chunks_do_not_produce_lines() {
        let mut buffer = LineBuffer::default();
        assert!(buffer.push_chunk("", None).is_empty());
        // An explicit newline is a real (empty) log line and must be preserved.
        assert_eq!(buffer.push_chunk("\n", None), vec![String::new()]);
        assert_eq!(buffer.pending(), "");
    }

    #[test]
    fn progress_headers_are_parsed() {
        let mut headers = HeaderMap::new();
        headers.insert("x-text-size", "2048".parse().unwrap());
        headers.insert("x-more-data", "true".parse().unwrap());

        assert_eq!(header_u64(&headers, "x-text-size"), Some(2048));
        assert!(header_is_true(&headers, "x-more-data"));
        assert!(!header_is_true(&headers, "missing"));
        assert_eq!(header_u64(&headers, "missing"), None);
    }

    #[test]
    fn tail_buffer_retains_only_the_last_buffered_bytes() {
        let mut tail = TailBuffer::default();
        let first = "first line\n";
        tail.push(first.as_bytes());
        let huge = vec![b'x'; MAX_BUFFERED_LOG_BYTES];
        tail.push(&huge);
        let ending = "the end\n";
        tail.push(ending.as_bytes());

        assert_eq!(
            tail.total_bytes(),
            first.len() + MAX_BUFFERED_LOG_BYTES + ending.len()
        );
        let text = tail.into_string();
        assert_eq!(text.len(), MAX_BUFFERED_LOG_BYTES);
        assert!(text.ends_with(ending));
        assert!(!text.contains("first line"));
    }

    #[test]
    fn tail_buffer_keeps_the_tail_of_a_single_oversized_chunk() {
        let mut tail = TailBuffer::default();
        let mut chunk = vec![b'a'; MAX_BUFFERED_LOG_BYTES + 32];
        chunk.extend_from_slice(b"tail-marker");
        tail.push(&chunk);

        assert_eq!(tail.total_bytes(), chunk.len());
        let text = tail.into_string();
        assert_eq!(text.len(), MAX_BUFFERED_LOG_BYTES);
        assert!(text.ends_with("tail-marker"));
    }

    #[test]
    fn line_buffer_caps_an_unterminated_partial_line() {
        let mut buffer = LineBuffer::default();
        let huge = "a".repeat(MAX_BUFFERED_LOG_BYTES + 1_024);
        assert!(buffer.push_chunk(&huge, None).is_empty());
        assert_eq!(buffer.pending().len(), MAX_BUFFERED_LOG_BYTES);
        assert_eq!(
            buffer.finish().map(|line| line.len()),
            Some(MAX_BUFFERED_LOG_BYTES)
        );
    }
}
