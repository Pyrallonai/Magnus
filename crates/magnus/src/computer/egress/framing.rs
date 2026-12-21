//! HTTP/1.1 framing helpers for the computer egress proxy: interim `1xx`
//! handling, deterministic response body termination (`Content-Length`,
//! `Transfer-Encoding: chunked`, `204`/`304`/`HEAD`), and strict chunked
//! request-body forwarding.

use anyhow::{bail, Context, Result};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub(super) const MAX_HEAD_BYTES: usize = 64 << 10;
pub(super) const MAX_BODY_BYTES: u64 = 256 << 20;
pub(super) const COPY_BUFFER_BYTES: usize = 64 << 10;
const MAX_INTERIM_RESPONSES: usize = 8;
const MAX_CHUNK_LINE_BYTES: usize = 4 << 10;

/// How an HTTP/1.1 request body is framed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RequestBody {
    Fixed(u64),
    Chunked,
}

/// How an HTTP/1.1 response body ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BodyMode {
    None,
    Fixed(u64),
    Chunked,
    UntilEof,
}

/// One response head, through the blank line that ends it (`\r\n` or bare `\n`).
pub(super) async fn read_response_head(from: &mut (impl AsyncBufRead + Unpin)) -> Result<Vec<u8>> {
    let mut head = Vec::new();
    loop {
        let before = head.len();
        if from.read_until(b'\n', &mut head).await? == 0 || head[before..] == *b"\r\n" || head[before..] == *b"\n" {
            return Ok(head);
        }
        anyhow::ensure!(head.len() <= MAX_HEAD_BYTES, "a response head is too long");
    }
}

/// Extracts the 3-digit HTTP status code from a status line (e.g. `HTTP/1.1 200 OK`).
pub(super) fn status_code(head_text: &str) -> &str {
    head_text.lines().next().unwrap_or_default().split_whitespace().nth(1).unwrap_or_default()
}

/// Reads past interim `1xx` responses (e.g. `100 Continue`, `103 Early Hints`)
/// and returns the final response head. Returns `101 Switching Protocols` directly
/// when `allow_upgrade` is true.
pub(super) async fn read_final_response_head(from: &mut (impl AsyncBufRead + Unpin), timeout: Duration, allow_upgrade: bool) -> Result<Vec<u8>> {
    for _ in 0..MAX_INTERIM_RESPONSES {
        let raw = tokio::time::timeout(timeout, read_response_head(from)).await.context("the destination took too long to answer")??;
        anyhow::ensure!(!raw.is_empty(), "the destination closed without answering");
        let text = String::from_utf8_lossy(&raw);
        let code = status_code(&text);
        let is_1xx = code.len() == 3 && code.starts_with('1') && code.bytes().all(|b| b.is_ascii_digit());
        if !is_1xx || (allow_upgrade && code == "101") {
            return Ok(raw);
        }
    }
    bail!("the destination sent too many interim 1xx responses")
}

/// Case-insensitive header lookup over a raw HTTP response head.
pub(super) fn header_value(head_text: &str, name: &str) -> Option<String> {
    head_text.lines().skip(1).find_map(|l| l.split_once(':').filter(|(n, _)| n.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim().to_string()))
}

/// Validates request framing: allows `Content-Length` (single, digits-only) or
/// `Transfer-Encoding: chunked` (without `Content-Length`).
pub(super) fn validate_request_body(headers: &[(String, String)]) -> Result<RequestBody> {
    let te_values: Vec<&str> = headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case("transfer-encoding")).map(|(_, v)| v.as_str()).collect();
    let cl_values: Vec<&str> = headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case("content-length")).map(|(_, v)| v.as_str()).collect();
    if !te_values.is_empty() {
        anyhow::ensure!(cl_values.is_empty(), "both Transfer-Encoding and Content-Length present");
        anyhow::ensure!(te_values.len() == 1 && te_values[0].trim().eq_ignore_ascii_case("chunked"), "unsupported Transfer-Encoding");
        return Ok(RequestBody::Chunked);
    }
    let Some(first) = cl_values.first().copied() else { return Ok(RequestBody::Fixed(0)) };
    anyhow::ensure!(cl_values.len() == 1, "multiple Content-Length headers");
    anyhow::ensure!(!first.is_empty() && first.bytes().all(|b| b.is_ascii_digit()), "a bad Content-Length");
    let length: u64 = first.parse().context("a bad Content-Length")?;
    anyhow::ensure!(length <= MAX_BODY_BYTES, "a request body is too long");
    Ok(RequestBody::Fixed(length))
}

/// Determines how a response body terminates according to RFC 9112.
pub(super) fn response_body_mode(method: &str, code: &str, head_text: &str) -> BodyMode {
    let is_1xx = code.len() == 3 && code.starts_with('1') && code.bytes().all(|b| b.is_ascii_digit());
    if method.eq_ignore_ascii_case("HEAD") || is_1xx || matches!(code, "204" | "304") {
        return BodyMode::None;
    }
    if header_value(head_text, "transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        return BodyMode::Chunked;
    }
    if let Some(len) = header_value(head_text, "content-length") {
        if !len.is_empty() && len.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(n) = len.parse::<u64>() {
                return BodyMode::Fixed(n);
            }
        }
    }
    BodyMode::UntilEof
}

/// Whether the client explicitly asked for `Connection: close`.
pub(super) fn header_has_token(headers: &[(String, String)], name: &str, token: &str) -> bool {
    headers.iter().filter(|(n, _)| n.eq_ignore_ascii_case(name)).flat_map(|(_, v)| v.split(',')).any(|t| t.trim().eq_ignore_ascii_case(token))
}

/// Whether a request asks to upgrade the connection to WebSocket.
pub(super) fn is_websocket_upgrade(headers: &[(String, String)]) -> bool {
    header_has_token(headers, "connection", "upgrade") && header_has_token(headers, "upgrade", "websocket")
}

/// Rewrites a response head with the chosen `Connection` header value (`keep-alive` or `close`).
pub(super) fn rewrite_response_head(without_connection: &str, connection: &str) -> String {
    format!("{}\r\nConnection: {connection}\r\n\r\n", without_connection.trim_end_matches(['\r', '\n']))
}

/// Incremental reader state for an HTTP/1.1 chunked response body.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum ChunkState {
    #[default]
    SizeLine,
    Data(u64),
    DataTerm,
    Trailer,
    Done,
}

/// Reads the next wire fragment of an HTTP/1.1 chunked response into `out`
/// without imposing the request-body size limit. Returns `Ok(Some(true))` for
/// payload bytes, `Ok(Some(false))` for framing lines (size, CRLF, trailers),
/// and `Ok(None)` once the terminating blank trailer line has been consumed.
pub(super) async fn read_chunk_part<R: AsyncBufRead + Unpin>(from: &mut R, state: &mut ChunkState, timeout: Duration, out: &mut Vec<u8>) -> Result<Option<bool>> {
    out.clear();
    match *state {
        ChunkState::SizeLine => {
            let n = tokio::time::timeout(timeout, from.read_until(b'\n', out)).await.context("chunk size timed out")??;
            anyhow::ensure!(n > 0, "unexpected EOF reading chunk size");
            anyhow::ensure!(out.len() <= MAX_CHUNK_LINE_BYTES, "chunk size line too long");
            let text = std::str::from_utf8(out).context("chunk size line is not UTF-8")?;
            let size_hex = text.split(';').next().unwrap_or_default().trim();
            anyhow::ensure!(!size_hex.is_empty() && size_hex.bytes().all(|b| b.is_ascii_hexdigit()), "invalid chunk size");
            let size = u64::from_str_radix(size_hex, 16).context("invalid chunk size value")?;
            *state = if size == 0 { ChunkState::Trailer } else { ChunkState::Data(size) };
            Ok(Some(false))
        }
        ChunkState::Data(left) => {
            let want = usize::try_from(left).unwrap_or(usize::MAX).min(COPY_BUFFER_BYTES);
            out.resize(want, 0);
            let rn = tokio::time::timeout(timeout, from.read(&mut out[..want])).await.context("chunk data timed out")??;
            anyhow::ensure!(rn > 0, "unexpected EOF reading chunk data");
            out.truncate(rn);
            let rem = left - rn as u64;
            *state = if rem == 0 { ChunkState::DataTerm } else { ChunkState::Data(rem) };
            Ok(Some(true))
        }
        ChunkState::DataTerm => {
            let cn = tokio::time::timeout(timeout, from.read_until(b'\n', out)).await.context("chunk terminator timed out")??;
            anyhow::ensure!(cn > 0 && (out == b"\r\n" || out == b"\n"), "invalid chunk terminator");
            *state = ChunkState::SizeLine;
            Ok(Some(false))
        }
        ChunkState::Trailer => {
            let tn = tokio::time::timeout(timeout, from.read_until(b'\n', out)).await.context("chunk trailer timed out")??;
            anyhow::ensure!(tn > 0, "unexpected EOF reading chunk trailer");
            anyhow::ensure!(out.len() <= MAX_HEAD_BYTES, "chunk trailer too long");
            if out == b"\r\n" || out == b"\n" {
                *state = ChunkState::Done;
            }
            Ok(Some(false))
        }
        ChunkState::Done => Ok(None),
    }
}

/// Copies a chunked request body from client to upstream, validating chunk framing.
pub(super) async fn copy_chunked_request<R, W>(from: &mut R, to: &mut W, timeout: Duration) -> Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffered = Vec::new();
    let mut total: u64 = 0;
    let mut line = Vec::new();
    let mut buf = vec![0u8; COPY_BUFFER_BYTES];
    loop {
        line.clear();
        let n = tokio::time::timeout(timeout, from.read_until(b'\n', &mut line)).await.context("request chunk size timed out")??;
        anyhow::ensure!(n > 0, "unexpected EOF reading request chunk size");
        anyhow::ensure!(line.len() <= MAX_CHUNK_LINE_BYTES, "request chunk size line too long");
        let text = std::str::from_utf8(&line).context("request chunk size is not UTF-8")?;
        let size_hex = text.split(';').next().unwrap_or_default().trim();
        anyhow::ensure!(!size_hex.is_empty() && size_hex.bytes().all(|b| b.is_ascii_hexdigit()), "invalid request chunk size");
        let size = u64::from_str_radix(size_hex, 16).context("invalid request chunk size value")?;
        buffered.extend_from_slice(&line);
        if size == 0 {
            loop {
                line.clear();
                let tn = tokio::time::timeout(timeout, from.read_until(b'\n', &mut line)).await.context("request trailer timed out")??;
                anyhow::ensure!(tn > 0, "unexpected EOF reading request trailer");
                anyhow::ensure!(line.len() <= MAX_HEAD_BYTES, "request trailer too long");
                buffered.extend_from_slice(&line);
                if line == b"\r\n" || line == b"\n" {
                    to.write_all(&buffered).await?;
                    return Ok(());
                }
            }
        }
        total = total.saturating_add(size);
        anyhow::ensure!(total <= MAX_BODY_BYTES, "request body is too long");
        to.write_all(&buffered).await?;
        buffered.clear();
        let mut left = size;
        while left > 0 {
            let want = (left as usize).min(buf.len());
            let rn = tokio::time::timeout(timeout, from.read(&mut buf[..want])).await.context("request chunk data timed out")??;
            anyhow::ensure!(rn > 0, "unexpected EOF reading request chunk data");
            to.write_all(&buf[..rn]).await?;
            left -= rn as u64;
        }
        line.clear();
        let cn = tokio::time::timeout(timeout, from.read_until(b'\n', &mut line)).await.context("request chunk terminator timed out")??;
        anyhow::ensure!(cn > 0 && (line == b"\r\n" || line == b"\n"), "invalid request chunk terminator");
        to.write_all(&line).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn read_final_response_head_skips_103_early_hints() {
        let wire = b"HTTP/1.1 103 Early Hints\r\nLink: </app.js>; rel=preload\r\n\r\nHTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: 2\r\n\r\nhi";
        let mut r = BufReader::new(&wire[..]);
        let head = read_final_response_head(&mut r, Duration::from_secs(5), false).await.unwrap();
        let text = String::from_utf8(head).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK"), "{text}");
        assert_eq!(response_body_mode("GET", status_code(&text), &text), BodyMode::Fixed(2));
    }

    #[tokio::test]
    async fn read_final_response_head_returns_101_for_websocket_upgrade() {
        let wire = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n";
        let mut r = BufReader::new(&wire[..]);
        let head = read_final_response_head(&mut r, Duration::from_secs(5), true).await.unwrap();
        assert_eq!(status_code(&String::from_utf8(head).unwrap()), "101");
    }

    #[test]
    fn response_body_mode_handles_head_204_304_fixed_and_chunked() {
        assert_eq!(response_body_mode("HEAD", "200", "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n"), BodyMode::None);
        assert_eq!(response_body_mode("GET", "204", "HTTP/1.1 204 No Content\r\n\r\n"), BodyMode::None);
        assert_eq!(response_body_mode("GET", "304", "HTTP/1.1 304 Not Modified\r\n\r\n"), BodyMode::None);
        assert_eq!(response_body_mode("GET", "200", "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n"), BodyMode::Chunked);
        assert_eq!(response_body_mode("GET", "200", "HTTP/1.1 200 OK\r\nContent-Length: 42\r\n\r\n"), BodyMode::Fixed(42));
        assert_eq!(response_body_mode("GET", "200", "HTTP/1.1 200 OK\r\n\r\n"), BodyMode::UntilEof);
    }

    #[test]
    fn validate_request_body_accepts_chunked_and_rejects_ambiguous_headers() {
        assert_eq!(validate_request_body(&[("Transfer-Encoding".into(), "chunked".into())]).unwrap(), RequestBody::Chunked);
        assert_eq!(validate_request_body(&[("Content-Length".into(), "12".into())]).unwrap(), RequestBody::Fixed(12));
        assert!(validate_request_body(&[("Transfer-Encoding".into(), "chunked".into()), ("Content-Length".into(), "5".into())]).is_err());
        assert!(validate_request_body(&[("Transfer-Encoding".into(), "gzip".into())]).is_err());
        assert!(validate_request_body(&[("Content-Length".into(), "4".into()), ("content-length".into(), "8".into())]).is_err());
        for bad in ["+12", "-0", "", " 12", "1_2"] {
            assert!(validate_request_body(&[("Content-Length".into(), bad.into())]).is_err());
        }
    }

    #[tokio::test]
    async fn read_chunk_part_streams_wire_and_payload_and_stops_without_eof() {
        let raw = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\nTRAILING";
        let mut r = BufReader::new(&raw[..]);
        let mut state = ChunkState::default();
        let mut part = Vec::new();
        let mut wire = Vec::new();
        let mut payload = Vec::new();
        while let Some(is_payload) = read_chunk_part(&mut r, &mut state, Duration::from_secs(5), &mut part).await.unwrap() {
            wire.extend_from_slice(&part);
            if is_payload {
                payload.extend_from_slice(&part);
            }
        }
        assert_eq!(payload, b"hello world");
        assert_eq!(wire, b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n");
        let mut rest = String::new();
        r.read_to_string(&mut rest).await.unwrap();
        assert_eq!(rest, "TRAILING");
    }

    #[tokio::test]
    async fn copy_chunked_request_validates_and_forwards_wire_bytes() {
        let raw = b"4\r\ntest\r\n0\r\n\r\n";
        let mut r = BufReader::new(&raw[..]);
        let mut out = Vec::new();
        copy_chunked_request(&mut r, &mut out, Duration::from_secs(5)).await.unwrap();
        assert_eq!(&out, raw);
    }

    #[test]
    fn websocket_upgrade_detection_matches_standard_headers() {
        let ws = vec![("Connection".into(), "keep-alive, Upgrade".into()), ("Upgrade".into(), "websocket".into())];
        assert!(is_websocket_upgrade(&ws));
        assert!(!is_websocket_upgrade(&[("Connection".into(), "keep-alive".into())]));
    }
}
