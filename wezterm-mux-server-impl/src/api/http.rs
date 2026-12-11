use super::ErrorBody;
use futures::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use serde::Serialize;
use std::collections::HashMap;

const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 1024 * 1024;

pub(super) struct ParsedHttpRequest {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) query: HashMap<String, String>,
    pub(super) headers: HashMap<String, String>,
    pub(super) body: Vec<u8>,
    pub(super) leftover: Vec<u8>,
}

#[derive(Debug)]
pub(super) struct RequestError {
    pub(super) status: u16,
    pub(super) message: String,
}

fn bad_request(error: impl std::fmt::Display) -> RequestError {
    RequestError {
        status: 400,
        message: format!("invalid HTTP request: {error}"),
    }
}

pub(super) fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

pub(super) async fn read_http_request<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<ParsedHttpRequest>, RequestError> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];

    let header_end = loop {
        if let Some(end) = find_header_end(&buf) {
            break end;
        }
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            return Err(bad_request("HTTP headers exceed limit"));
        }
        let n = reader.read(&mut chunk).await.map_err(bad_request)?;
        if n == 0 {
            if buf.is_empty() {
                return Ok(None);
            }
            return Err(bad_request("unexpected EOF while reading HTTP headers"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    let (method, raw_path, headers) = {
        let mut header_storage = [httparse::EMPTY_HEADER; 64];
        let mut req = httparse::Request::new(&mut header_storage);
        match req.parse(&buf[..header_end]).map_err(bad_request)? {
            httparse::Status::Complete(_) => {}
            httparse::Status::Partial => {
                return Err(bad_request("incomplete HTTP request headers"))
            }
        }
        let method = req
            .method
            .ok_or_else(|| bad_request("missing HTTP method"))?
            .to_string();
        let raw_path = req
            .path
            .ok_or_else(|| bad_request("missing HTTP path"))?
            .to_string();
        let mut headers = HashMap::new();
        for h in req.headers.iter() {
            let name = h.name.to_ascii_lowercase();
            let value = String::from_utf8_lossy(h.value).trim().to_string();
            headers
                .entry(name)
                .and_modify(|existing: &mut String| {
                    existing.push_str(", ");
                    existing.push_str(&value);
                })
                .or_insert(value);
        }
        (method, raw_path, headers)
    };

    if headers.contains_key("transfer-encoding") {
        if headers.contains_key("content-length") {
            return Err(bad_request(
                "Transfer-Encoding conflicts with Content-Length",
            ));
        }
        return Err(RequestError {
            status: 501,
            message: "Transfer-Encoding is not supported".into(),
        });
    }

    let (path, query) = match raw_path.split_once('?') {
        Some((p, q)) => (
            p.to_string(),
            url::form_urlencoded::parse(q.as_bytes())
                .into_owned()
                .collect(),
        ),
        None => (raw_path, HashMap::new()),
    };

    let content_length: usize = match headers.get("content-length") {
        Some(v) => v
            .parse::<usize>()
            .map_err(|_| bad_request("invalid Content-Length header"))?,
        None => 0,
    };
    if content_length > MAX_HTTP_BODY_BYTES {
        return Err(bad_request("HTTP body exceeds limit"));
    }

    let mut body = buf.split_off(header_end);
    let leftover = if body.len() >= content_length {
        body.split_off(content_length)
    } else {
        let received = body.len();
        body.resize(content_length, 0);
        reader
            .read_exact(&mut body[received..])
            .await
            .map_err(bad_request)?;
        Vec::new()
    };

    Ok(Some(ParsedHttpRequest {
        method,
        path,
        query,
        headers,
        body,
        leftover,
    }))
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        _ => "Error",
    }
}

pub(super) async fn write_json_response<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    status: u16,
    payload: &T,
) -> anyhow::Result<()> {
    let body = serde_json::to_vec(payload)?;
    write_binary_response(writer, status, "application/json", "", &body).await
}

pub(super) async fn write_empty_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    status: u16,
) -> anyhow::Result<()> {
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        status,
        reason_phrase(status),
    );
    writer.write_all(header.as_bytes()).await?;
    writer.flush().await?;
    Ok(())
}

pub(super) async fn write_binary_response<W: AsyncWrite + Unpin>(
    writer: &mut W,
    status: u16,
    content_type: &str,
    extra_headers: &str,
    body: &[u8],
) -> anyhow::Result<()> {
    let header = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n",
        status,
        reason_phrase(status),
        content_type,
        extra_headers,
        body.len()
    );
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(body).await?;
    writer.flush().await?;
    Ok(())
}

pub(super) async fn write_error<W: AsyncWrite + Unpin>(
    writer: &mut W,
    status: u16,
    error: impl Into<String>,
) -> anyhow::Result<()> {
    write_json_response(
        writer,
        status,
        &ErrorBody {
            error: error.into(),
        },
    )
    .await
}
