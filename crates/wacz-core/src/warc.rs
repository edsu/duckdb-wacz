//! WARC records: the WARC header block, the HTTP message inside response,
//! request and revisit records, and the payload.
//!
//! Everything here reads from a stream, and every size that comes from the
//! record is bounded before it is used: header blocks by [`MAX_HEADER_BLOCK`],
//! the body by the caller's `max_body`. A gzip bomb or a huge
//! `Content-Length` costs at most those limits.

use std::io::{self, BufRead, BufReader, Read};

use flate2::read::{DeflateDecoder, MultiGzDecoder, ZlibDecoder};

use crate::{Error, Result};

/// Upper bound on a WARC or HTTP header block, in bytes.
pub const MAX_HEADER_BLOCK: u64 = 1 << 20;

/// Upper bound on one line of HTTP chunked encoding (size plus extensions).
const MAX_CHUNK_LINE: u64 = 4096;

pub type Headers = Vec<(String, String)>;

/// What to read from a record.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    /// Read the payload. Without it, reading stops after the headers.
    pub body: bool,
    /// Undo HTTP chunked transfer encoding and gzip or deflate content
    /// encoding. Other content encodings are left as they are.
    pub decode: bool,
    /// Largest payload to return, after decoding. A larger one is an error,
    /// not a silent truncation.
    pub max_body: u64,
}

/// A parsed WARC record.
#[derive(Debug, Default)]
pub struct Record {
    pub warc_headers: Headers,
    /// The HTTP status or request line, for records that hold an HTTP message.
    pub http_line: Option<String>,
    /// HTTP headers, for records that hold an HTTP message.
    pub http_headers: Option<Headers>,
    /// The payload: the HTTP body, or the whole block for other records.
    /// `None` unless [`Options::body`] was set.
    pub body: Option<Vec<u8>>,
}

/// The first value of header `name`, compared case-insensitively.
pub fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

/// Read one record from `r`, which starts at the record's first byte. A
/// record compressed as its own gzip member (the usual `.warc.gz` layout) is
/// detected and decompressed.
pub fn read_record(r: impl Read, opts: &Options) -> Result<Record> {
    let mut r = BufReader::new(r);
    let gzipped = r.fill_buf()?.starts_with(&[0x1f, 0x8b]);
    if gzipped {
        parse(BufReader::new(MultiGzDecoder::new(r)), opts)
    } else {
        parse(r, opts)
    }
}

fn parse(mut r: impl BufRead, opts: &Options) -> Result<Record> {
    let (version, warc_headers) = header_block(&mut r, "WARC header")?;
    if !version.starts_with("WARC/") {
        return Err(Error::Format(format!("not a WARC record (starts with {:?})", truncate(&version))));
    }
    let len = match header(&warc_headers, "Content-Length") {
        Some(v) => v
            .trim()
            .parse::<u64>()
            .map_err(|_| Error::Format(format!("bad WARC Content-Length {:?}", truncate(v))))?,
        None => return Err(Error::Format("WARC record has no Content-Length".into())),
    };
    let mut block = r.take(len);

    let kind = header(&warc_headers, "WARC-Type").unwrap_or("");
    let http = matches!(kind, "response" | "request" | "revisit")
        && header(&warc_headers, "Content-Type")
            .is_some_and(|t| t.trim_start().to_ascii_lowercase().starts_with("application/http"));

    let mut rec = Record { warc_headers, ..Record::default() };
    // A revisit may carry only the WARC headers.
    if http && !block.fill_buf()?.is_empty() {
        let (line, headers) = header_block(&mut block, "HTTP header")?;
        rec.http_line = Some(line);
        rec.http_headers = Some(headers);
    }
    if opts.body {
        rec.body = Some(body(block, rec.http_headers.as_deref(), opts)?);
    }
    Ok(rec)
}

/// Read a start line and `Name: value` lines up to a blank line. Folded
/// continuation lines are joined to the header before them.
fn header_block(r: &mut impl BufRead, what: &str) -> Result<(String, Headers)> {
    let mut limited = r.take(MAX_HEADER_BLOCK);
    let mut lines = Vec::new();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let n = limited.read_until(b'\n', &mut buf)?;
        if n == 0 {
            if limited.limit() == 0 {
                return Err(Error::Format(format!("{what} block over {MAX_HEADER_BLOCK} bytes")));
            }
            if lines.is_empty() {
                return Err(Error::Format(format!("{what} block is empty")));
            }
            // End of input without a blank line: take what's there.
            break;
        }
        if !buf.ends_with(b"\n") && limited.limit() == 0 {
            return Err(Error::Format(format!("{what} block over {MAX_HEADER_BLOCK} bytes")));
        }
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if lines.is_empty() {
                // Tolerate blank lines before the start line.
                continue;
            }
            break;
        }
        lines.push(line.to_string());
    }
    let mut it = lines.into_iter();
    let start = it.next().unwrap_or_default();
    let mut headers: Headers = Vec::new();
    for line in it {
        if line.starts_with([' ', '\t']) {
            if let Some((_, v)) = headers.last_mut() {
                v.push(' ');
                v.push_str(line.trim());
            }
            continue;
        }
        match line.split_once(':') {
            Some((n, v)) => headers.push((n.trim().to_string(), v.trim().to_string())),
            None => headers.push((line.trim().to_string(), String::new())),
        }
    }
    Ok((start, headers))
}

fn body(block: impl BufRead, http: Option<&[(String, String)]>, opts: &Options) -> Result<Vec<u8>> {
    let has = |name: &str, token: &str| {
        http.and_then(|h| header(h, name))
            .is_some_and(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case(token)))
    };
    let mut r: Box<dyn BufRead + '_> = Box::new(block);
    if opts.decode && has("Transfer-Encoding", "chunked") && looks_chunked(&mut r)? {
        r = Box::new(BufReader::new(Chunked { inner: r, left: 0, done: false }));
    }
    if opts.decode {
        let enc = http.and_then(|h| header(h, "Content-Encoding")).map(|v| v.trim().to_ascii_lowercase());
        let empty = r.fill_buf()?.is_empty();
        match enc.as_deref() {
            _ if empty => {}
            Some("gzip" | "x-gzip") => r = Box::new(BufReader::new(MultiGzDecoder::new(r))),
            Some("deflate") => {
                // Servers send both zlib-wrapped and raw deflate as "deflate".
                let b = r.fill_buf()?;
                let zlib = b.len() >= 2 && b[0] & 0x0f == 8 && u16::from_be_bytes([b[0], b[1]]) % 31 == 0;
                r = if zlib {
                    Box::new(BufReader::new(ZlibDecoder::new(r)))
                } else {
                    Box::new(BufReader::new(DeflateDecoder::new(r)))
                };
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    r.take(opts.max_body.saturating_add(1))
        .read_to_end(&mut out)
        .map_err(|e| Error::Format(format!("body: {e}")))?;
    if out.len() as u64 > opts.max_body {
        return Err(Error::Format(format!("body is over the {}-byte limit", opts.max_body)));
    }
    Ok(out)
}

/// Whether the block starts with a chunk-size line. Some crawlers remove the
/// chunking but keep the `Transfer-Encoding` header; their bodies are left as
/// they are.
fn looks_chunked(r: &mut impl BufRead) -> Result<bool> {
    let b = r.fill_buf()?;
    let n = b.iter().take_while(|c| c.is_ascii_hexdigit()).count();
    Ok(n > 0 && n < b.len() && matches!(b[n], b'\r' | b'\n' | b';' | b' ' | b'\t'))
}

/// A reader that undoes HTTP/1.1 chunked transfer encoding.
struct Chunked<R> {
    inner: R,
    /// Bytes left in the current chunk.
    left: u64,
    done: bool,
}

impl<R: BufRead> Chunked<R> {
    fn line(&mut self) -> io::Result<Vec<u8>> {
        let mut line = Vec::new();
        (&mut self.inner).take(MAX_CHUNK_LINE).read_until(b'\n', &mut line)?;
        if !line.ends_with(b"\n") && line.len() as u64 == MAX_CHUNK_LINE {
            return Err(io::Error::other("chunk size line too long"));
        }
        Ok(line)
    }
}

impl<R: BufRead> Read for Chunked<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.done || out.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            let mut line = self.line()?;
            // The CRLF that ends the previous chunk.
            if line == b"\r\n" || line == b"\n" {
                line = self.line()?;
            }
            if line.is_empty() {
                // Truncated: return what there was.
                self.done = true;
                return Ok(0);
            }
            let s = String::from_utf8_lossy(&line);
            let size = s.split(';').next().unwrap_or("").trim();
            let size = u64::from_str_radix(size, 16)
                .map_err(|_| io::Error::other(format!("bad chunk size {:?}", truncate(size))))?;
            if size == 0 {
                self.done = true;
                return Ok(0);
            }
            self.left = size;
        }
        let want = out.len().min(usize::try_from(self.left).unwrap_or(usize::MAX));
        let n = self.inner.read(&mut out[..want])?;
        if n == 0 {
            self.done = true;
        }
        self.left -= n as u64;
        Ok(n)
    }
}

fn truncate(s: &str) -> String {
    s.chars().take(40).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const ALL: Options = Options { body: true, decode: true, max_body: 1 << 20 };

    fn warc(kind: &str, ctype: &str, block: &[u8]) -> Vec<u8> {
        let mut v = format!(
            "WARC/1.0\r\nWARC-Type: {kind}\r\nWARC-Target-URI: https://example.com/\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n",
            block.len()
        )
        .into_bytes();
        v.extend_from_slice(block);
        v.extend_from_slice(b"\r\n\r\n");
        v
    }

    fn gz(b: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(b).unwrap();
        e.finish().unwrap()
    }

    #[test]
    fn response_record() {
        let http = b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nSet-Cookie: a=1\r\nSet-Cookie: b=2\r\n\r\n<p>hi</p>";
        let rec = read_record(&gz(&warc("response", "application/http; msgtype=response", http))[..], &ALL).unwrap();
        assert_eq!(header(&rec.warc_headers, "warc-type"), Some("response"));
        assert_eq!(rec.http_line.as_deref(), Some("HTTP/1.1 200 OK"));
        let h = rec.http_headers.unwrap();
        assert_eq!(h.iter().filter(|(n, _)| n == "Set-Cookie").count(), 2);
        assert_eq!(rec.body.unwrap(), b"<p>hi</p>");
    }

    #[test]
    fn resource_record_has_no_http() {
        let rec = read_record(&warc("resource", "text/plain", b"hello")[..], &ALL).unwrap();
        assert!(rec.http_headers.is_none());
        assert_eq!(rec.body.unwrap(), b"hello");
    }

    #[test]
    fn revisit_without_http() {
        let rec = read_record(&warc("revisit", "application/http; msgtype=response", b"")[..], &ALL).unwrap();
        assert!(rec.http_headers.is_none());
        assert_eq!(rec.body.unwrap(), b"");
    }

    #[test]
    fn chunked_and_gzip() {
        let payload = gz(b"hello world");
        let mut chunked = format!("{:x}\r\n", 5).into_bytes();
        chunked.extend_from_slice(&payload[..5]);
        chunked.extend_from_slice(format!("\r\n{:x};ext=1\r\n", payload.len() - 5).as_bytes());
        chunked.extend_from_slice(&payload[5..]);
        chunked.extend_from_slice(b"\r\n0\r\n\r\n");
        let mut http = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Encoding: gzip\r\n\r\n".to_vec();
        http.extend_from_slice(&chunked);
        let rec = warc("response", "application/http", &http);
        assert_eq!(read_record(&rec[..], &ALL).unwrap().body.unwrap(), b"hello world");
        let raw = read_record(&rec[..], &Options { decode: false, ..ALL }).unwrap();
        assert_eq!(raw.body.unwrap(), chunked);
    }

    #[test]
    fn already_dechunked_body_is_kept() {
        let http = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n<html>";
        let rec = read_record(&warc("response", "application/http", http)[..], &ALL).unwrap();
        assert_eq!(rec.body.unwrap(), b"<html>");
    }

    #[test]
    fn body_limit_is_an_error() {
        let rec = warc("resource", "text/plain", b"0123456789");
        assert!(read_record(&rec[..], &Options { max_body: 10, ..ALL }).is_ok());
        let e = read_record(&rec[..], &Options { max_body: 9, ..ALL }).unwrap_err();
        assert!(e.to_string().contains("9-byte limit"), "{e}");
    }

    #[test]
    fn gzip_bomb_is_bounded() {
        let mut http = b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\n\r\n".to_vec();
        http.extend_from_slice(&gz(&vec![0u8; 50 << 20]));
        let rec = warc("response", "application/http", &http);
        let e = read_record(&rec[..], &Options { max_body: 1 << 20, ..ALL }).unwrap_err();
        assert!(e.to_string().contains("limit"), "{e}");
    }

    #[test]
    fn header_block_is_bounded() {
        let mut rec = b"WARC/1.0\r\nX: ".to_vec();
        rec.extend(std::iter::repeat_n(b'a', (MAX_HEADER_BLOCK + 10) as usize));
        let e = read_record(&rec[..], &ALL).unwrap_err();
        assert!(e.to_string().contains("over"), "{e}");
    }

    #[test]
    fn not_a_warc() {
        assert!(read_record(&b"HTTP/1.1 200 OK\r\n\r\n"[..], &ALL).is_err());
        assert!(read_record(&b""[..], &ALL).is_err());
        assert!(read_record(&b"WARC/1.0\r\nContent-Length: x\r\n\r\n"[..], &ALL).is_err());
        assert!(read_record(&b"WARC/1.0\r\n\r\n"[..], &ALL).is_err());
    }

    #[test]
    fn folded_headers() {
        let rec = b"WARC/1.0\r\nX-A: one\r\n  two\r\nContent-Length: 0\r\n\r\n";
        let r = read_record(&rec[..], &ALL).unwrap();
        assert_eq!(header(&r.warc_headers, "x-a"), Some("one two"));
    }

    #[test]
    fn huge_chunk_size_is_bounded() {
        let http = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nffffffffffffffff\r\nabc";
        let rec = read_record(&warc("response", "application/http", http)[..], &ALL).unwrap();
        assert_eq!(rec.body.unwrap(), b"abc");
    }
}
