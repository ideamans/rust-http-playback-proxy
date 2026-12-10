//! Request log for playback mode (`playback --request-log <file>`).
//!
//! Every request the playback proxy answers is appended to the file as one JSON
//! object per line (JSON Lines). The log tells which requests a page made during
//! a replay, whether the recording had them and what the proxy answered, so two
//! replays (for example the original page and an edited one) can be compared
//! request by request without launching a separate browser to watch the network.
//!
//! - One line is written per request as soon as the response status is known,
//!   and the file is flushed after every line, so a proxy stopped by a signal
//!   leaves a complete log behind.
//! - The file is opened in append mode and created when missing. Callers that
//!   want one log per run delete it before starting the proxy.
//! - CONNECT requests are not logged: they only open a tunnel, and the request
//!   inside the tunnel is logged instead.

use bytes::Bytes;
use http_body_util::BodyExt;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::Mutex;
use std::time::Instant;

/// Bytes of the request body kept verbatim in `requestBody.head`.
pub const BODY_HEAD_BYTES: usize = 1024;

/// Bytes of the request body read (and hashed) at most. Anything beyond is
/// discarded and `requestBody.truncated` is set.
pub const BODY_MAX_BYTES: usize = 16 * 1024 * 1024;

/// How the proxy answered a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Served {
    /// The recording had the request and the proxy replayed it.
    Recorded,
    /// The host is in the recording but this request is not (404, or the
    /// real server's answer with `--passthrough`).
    Miss,
    /// The recording has nothing for this host (502).
    NoOrigin,
    /// Forwarded to the real server because of `--passthrough`.
    Passthrough,
    /// The proxy failed to produce an answer (400 / 500 / 502).
    Error,
}

/// Summary of a request body. Only present when the request had a body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestBodySummary {
    /// Body length in bytes (capped at `BODY_MAX_BYTES` when `truncated`).
    pub size: usize,
    /// Hex SHA-256 of the bytes read.
    pub sha256: String,
    /// The first `BODY_HEAD_BYTES` bytes, decoded as UTF-8 (lossy).
    pub head: String,
    /// True when the body was longer than `BODY_MAX_BYTES`.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// The request's Content-Type header.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    /// The request's Content-Encoding header. `head` is not decoded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_encoding: Option<String>,
}

/// One line of the request log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestLogEntry {
    /// Milliseconds since the playback proxy started, taken when the request arrived.
    pub elapsed_ms: u64,
    pub method: String,
    /// Absolute URL as the browser asked for it (`scheme://host[:port]/path?query`).
    pub url: String,
    /// True when the response came from the recording.
    pub matched: bool,
    pub served: Served,
    /// Status code returned to the client.
    pub status: u16,
    /// Content-Type of the response returned to the client.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_body: Option<RequestBodySummary>,
}

/// Append-only JSON Lines writer shared by every connection of the proxy.
pub struct RequestLog {
    file: Mutex<File>,
    started: Instant,
}

impl RequestLog {
    /// Open (or create) `path` for appending. Missing parent directories are created.
    pub fn open(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            file: Mutex::new(file),
            started: Instant::now(),
        })
    }

    /// Milliseconds since the log was opened (the proxy start).
    pub fn elapsed_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Write one entry as a single line and flush it.
    pub fn write(&self, entry: &RequestLogEntry) -> std::io::Result<()> {
        let mut line = serde_json::to_vec(entry).map_err(std::io::Error::other)?;
        line.push(b'\n');
        let mut file = self
            .file
            .lock()
            .map_err(|_| std::io::Error::other("request log lock poisoned"))?;
        file.write_all(&line)?;
        file.flush()
    }
}

/// Incrementally summarises a body: hashes everything up to `BODY_MAX_BYTES`
/// and keeps the first `BODY_HEAD_BYTES`.
#[derive(Default)]
pub struct BodySummarizer {
    hasher: Sha256,
    head: Vec<u8>,
    size: usize,
    truncated: bool,
}

impl BodySummarizer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed the next chunk. Returns false once the cap is reached and the rest
    /// of the body should not be read.
    pub fn update(&mut self, chunk: &[u8]) -> bool {
        let room = BODY_MAX_BYTES - self.size;
        let take = chunk.len().min(room);
        let part = &chunk[..take];
        self.hasher.update(part);
        if self.head.len() < BODY_HEAD_BYTES {
            let want = (BODY_HEAD_BYTES - self.head.len()).min(part.len());
            self.head.extend_from_slice(&part[..want]);
        }
        self.size += take;
        if take < chunk.len() {
            self.truncated = true;
            return false;
        }
        true
    }

    /// None when no byte was seen (no body).
    pub fn finish(
        self,
        content_type: Option<String>,
        content_encoding: Option<String>,
    ) -> Option<RequestBodySummary> {
        if self.size == 0 {
            return None;
        }
        Some(RequestBodySummary {
            size: self.size,
            sha256: hex::encode(self.hasher.finalize()),
            head: String::from_utf8_lossy(&self.head).into_owned(),
            truncated: self.truncated,
            content_type,
            content_encoding,
        })
    }
}

/// Read a request body (up to `BODY_MAX_BYTES`) and summarise it.
///
/// The playback proxy never forwards request bodies (recorded responses do not
/// depend on them), so consuming the body here changes nothing downstream.
pub async fn summarize_body<B>(
    body: B,
    content_type: Option<String>,
    content_encoding: Option<String>,
) -> Option<RequestBodySummary>
where
    B: http_body::Body<Data = Bytes> + Unpin,
{
    let mut body = body;
    let mut summarizer = BodySummarizer::new();
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else { break };
        if let Some(data) = frame.data_ref()
            && !summarizer.update(data)
        {
            break;
        }
    }
    summarizer.finish(content_type, content_encoding)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::Full;
    use tempfile::TempDir;

    fn entry(url: &str, served: Served, status: u16) -> RequestLogEntry {
        RequestLogEntry {
            elapsed_ms: 12,
            method: "GET".to_string(),
            url: url.to_string(),
            matched: served == Served::Recorded,
            served,
            status,
            content_type: Some("text/html".to_string()),
            request_body: None,
        }
    }

    #[test]
    fn writes_one_json_object_per_line_and_appends() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("nested/requests.jsonl");

        let log = RequestLog::open(&path).unwrap();
        log.write(&entry("https://example.com/", Served::Recorded, 200))
            .unwrap();
        log.write(&entry("https://example.com/missing.js", Served::Miss, 404))
            .unwrap();
        drop(log);

        // Reopening appends instead of truncating
        let log = RequestLog::open(&path).unwrap();
        log.write(&entry("https://other.example/", Served::NoOrigin, 502))
            .unwrap();

        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0]["url"], "https://example.com/");
        assert_eq!(lines[0]["matched"], true);
        assert_eq!(lines[0]["served"], "recorded");
        assert_eq!(lines[0]["status"], 200);
        assert_eq!(lines[0]["elapsedMs"], 12);
        assert_eq!(lines[0]["contentType"], "text/html");
        assert!(lines[0].get("requestBody").is_none());
        assert_eq!(lines[1]["served"], "miss");
        assert_eq!(lines[1]["matched"], false);
        assert_eq!(lines[2]["served"], "no-origin");
        assert_eq!(lines[2]["status"], 502);
    }

    #[test]
    fn body_summary_hashes_and_keeps_the_head() {
        let mut s = BodySummarizer::new();
        assert!(s.update(b"id=123&ev="));
        assert!(s.update(b"PageView"));
        let summary = s
            .finish(Some("application/x-www-form-urlencoded".to_string()), None)
            .unwrap();
        assert_eq!(summary.size, 18);
        assert_eq!(summary.head, "id=123&ev=PageView");
        assert_eq!(
            summary.sha256,
            hex::encode(Sha256::digest(b"id=123&ev=PageView"))
        );
        assert!(!summary.truncated);

        let json = serde_json::to_value(&summary).unwrap();
        assert_eq!(json["contentType"], "application/x-www-form-urlencoded");
        assert!(json.get("truncated").is_none());
        assert!(json.get("contentEncoding").is_none());
    }

    #[test]
    fn body_head_is_capped() {
        let mut s = BodySummarizer::new();
        let body = vec![b'a'; BODY_HEAD_BYTES * 3];
        assert!(s.update(&body));
        let summary = s.finish(None, None).unwrap();
        assert_eq!(summary.size, BODY_HEAD_BYTES * 3);
        assert_eq!(summary.head.len(), BODY_HEAD_BYTES);
    }

    #[test]
    fn body_beyond_the_cap_is_truncated() {
        let mut s = BodySummarizer::new();
        let chunk = vec![b'x'; BODY_MAX_BYTES - 10];
        assert!(s.update(&chunk));
        assert!(!s.update(&[b'y'; 20]));
        let summary = s.finish(None, Some("gzip".to_string())).unwrap();
        assert_eq!(summary.size, BODY_MAX_BYTES);
        assert!(summary.truncated);
        let json = serde_json::to_value(&summary).unwrap();
        assert_eq!(json["truncated"], true);
        assert_eq!(json["contentEncoding"], "gzip");
    }

    #[test]
    fn empty_body_has_no_summary() {
        assert!(BodySummarizer::new().finish(None, None).is_none());
    }

    #[tokio::test]
    async fn summarize_body_reads_a_http_body() {
        let body = Full::new(Bytes::from_static(b"{\"a\":1}"));
        let summary = summarize_body(body, Some("application/json".to_string()), None)
            .await
            .unwrap();
        assert_eq!(summary.size, 7);
        assert_eq!(summary.head, "{\"a\":1}");

        let empty = Full::new(Bytes::new());
        assert!(summarize_body(empty, None, None).await.is_none());
    }
}
