// Copyright (c) 2026 Jan Holthuis <jan.holthuis@rub.de>
//
// This program is free software: you can redistribute it and/or modify it under the terms of the
// GNU General Public License as published by the Free Software Foundation, version 3.
//
// This program is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY;
// without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See
// the GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License along with this program. If
// not, see <https://www.gnu.org/licenses/>.
//
// SPDX-License-Identifier: GPL-3.0

//! Album art from a stream's `artUrl` (R-22).
//!
//! Snapserver serves the art a stream provides over its own HTTP server, so a minimal HTTP/1.1
//! client is enough. HTTPS is not supported: it would need a TLS library in the static binary.

use std::time::Duration;

use anyhow::{Context, bail};
use cidermill_airplay::dmap::ArtworkFormat;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Time limit for fetching an image.
const TIMEOUT: Duration = Duration::from_secs(5);

/// Largest image fetched.
const MAX_BYTES: usize = 1024 * 1024;

/// An image for the receiver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artwork {
    /// Its format.
    pub format: ArtworkFormat,
    /// The image bytes.
    pub data: Vec<u8>,
}

/// Fetches the image at `url`.
///
/// # Errors
///
/// The URL is not `http`, the server could not be reached in time or did not answer with an
/// image of at most 1 MiB.
pub async fn fetch(url: &str) -> anyhow::Result<Artwork> {
    let (host, port, path) = parse_url(url)?;
    let body = tokio::time::timeout(TIMEOUT, get(&host, port, &path))
        .await
        .map_err(|_| anyhow::anyhow!("no answer within {TIMEOUT:?}"))??;
    let format = detect(&body).context("not a JPEG or PNG image")?;
    Ok(Artwork { format, data: body })
}

/// Host, port and path of an `http` URL.
fn parse_url(url: &str) -> anyhow::Result<(String, u16, String)> {
    let Some(rest) = url.strip_prefix("http://") else {
        bail!("only http URLs are supported");
    };
    let (authority, path) = rest.find('/').map_or((rest, "/"), |at| rest.split_at(at));
    let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
        let (host, rest) = v6.split_once(']').context("invalid IPv6 address")?;
        (host, rest.strip_prefix(':'))
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let port = port.map_or(Ok(80), str::parse).context("invalid port")?;
    if host.is_empty() {
        bail!("no host");
    }
    Ok((host.to_owned(), port, path.to_owned()))
}

/// The body of a `GET` request.
async fn get(host: &str, port: u16, path: &str) -> anyhow::Result<Vec<u8>> {
    let mut stream = TcpStream::connect((host, port))
        .await
        .with_context(|| format!("Failed to connect to {host}:{port}"))?;
    let host_header = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nAccept: image/jpeg, image/png\r\n\
         Connection: close\r\nUser-Agent: snapclient-raop\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut response = Vec::new();
    // The headers, the body and one byte more, to tell a body that is too large.
    let limit = u64::try_from(MAX_BYTES + 64 * 1024 + 1).unwrap_or(u64::MAX);
    stream.take(limit).read_to_end(&mut response).await?;
    parse_response(&response)
}

/// The body of an HTTP response that answers 200.
fn parse_response(response: &[u8]) -> anyhow::Result<Vec<u8>> {
    let end = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .context("incomplete response")?;
    let head = std::str::from_utf8(&response[..end]).context("invalid response headers")?;
    let body = &response[end + 4..];
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap_or_default();
    if status.split(' ').nth(1) != Some("200") {
        bail!("the server answered {status}");
    }
    let header = |name: &str| {
        head.split("\r\n").skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim()
                .eq_ignore_ascii_case(name)
                .then(|| value.trim().to_owned())
        })
    };
    let body = if header("Transfer-Encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
        dechunk(body)?
    } else if let Some(length) = header("Content-Length") {
        let length: usize = length.parse().context("invalid Content-Length")?;
        if length > MAX_BYTES {
            bail!("the image is larger than {MAX_BYTES} bytes");
        }
        body.get(..length).context("incomplete body")?.to_vec()
    } else {
        body.to_vec()
    };
    if body.len() > MAX_BYTES {
        bail!("the image is larger than {MAX_BYTES} bytes");
    }
    Ok(body)
}

/// The body of a chunked transfer.
fn dechunk(mut body: &[u8]) -> anyhow::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let line_end = body
            .windows(2)
            .position(|w| w == b"\r\n")
            .context("incomplete chunk")?;
        let size = std::str::from_utf8(&body[..line_end])?;
        let size = size.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size, 16).context("invalid chunk size")?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        out.extend_from_slice(body.get(..size).context("incomplete chunk")?);
        if out.len() > MAX_BYTES {
            bail!("the image is larger than {MAX_BYTES} bytes");
        }
        body = body.get(size + 2..).context("incomplete chunk")?;
    }
}

/// The format of an image, by its first bytes.
fn detect(data: &[u8]) -> Option<ArtworkFormat> {
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ArtworkFormat::Jpeg)
    } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some(ArtworkFormat::Png)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nrest of the image";

    #[test]
    fn urls_are_parsed() {
        assert_eq!(
            parse_url("http://192.0.2.1:1780/__image_cache?name=a.png").unwrap(),
            (
                "192.0.2.1".to_owned(),
                1780,
                "/__image_cache?name=a.png".to_owned()
            )
        );
        assert_eq!(
            parse_url("http://example.org").unwrap(),
            ("example.org".to_owned(), 80, "/".to_owned())
        );
        assert_eq!(
            parse_url("http://[2001:db8::1]:8080/a").unwrap(),
            ("2001:db8::1".to_owned(), 8080, "/a".to_owned())
        );
        assert!(parse_url("https://example.org/a.png").is_err());
        assert!(parse_url("http://:80/").is_err());
        assert!(parse_url("http://host:port/").is_err());
    }

    #[test]
    fn responses_are_parsed() {
        let plain = b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\nabcdef";
        assert_eq!(parse_response(plain).unwrap(), b"abc");
        let chunked = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n3\r\nabc\r\n2;x=y\r\nde\r\n0\r\n\r\n";
        assert_eq!(parse_response(chunked).unwrap(), b"abcde");
        let missing = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
        assert!(parse_response(missing).is_err());
        let large = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_BYTES + 1
        );
        assert!(parse_response(large.as_bytes()).is_err());
    }

    #[test]
    fn formats_are_detected() {
        assert_eq!(detect(PNG), Some(ArtworkFormat::Png));
        assert_eq!(detect(&[0xFF, 0xD8, 0xFF, 0xE0]), Some(ArtworkFormat::Jpeg));
        assert_eq!(detect(b"GIF89a"), None);
    }

    #[tokio::test]
    async fn images_are_fetched() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = vec![0u8; 1024];
            let read = stream.read(&mut request).await.unwrap();
            let request = String::from_utf8_lossy(&request[..read]).into_owned();
            assert!(
                request.starts_with("GET /art.png HTTP/1.1\r\n"),
                "{request}"
            );
            let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", PNG.len());
            stream.write_all(head.as_bytes()).await.unwrap();
            stream.write_all(PNG).await.unwrap();
        });
        let artwork = fetch(&format!("http://127.0.0.1:{port}/art.png"))
            .await
            .unwrap();
        assert_eq!(artwork.format, ArtworkFormat::Png);
        assert_eq!(artwork.data, PNG);
    }
}
