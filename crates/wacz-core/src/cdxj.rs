//! CDXJ lines: `<surt> <timestamp> <json>`.

use serde_json::{Map, Value};

use crate::time::parse_cdx_ts;
use crate::{Error, Result};

/// One capture from a CDXJ index.
#[derive(Debug, Clone, PartialEq)]
pub struct Capture {
    pub surt: String,
    /// The raw 14-digit (or so) timestamp.
    pub timestamp: String,
    /// Microseconds since the epoch, if the timestamp parsed.
    pub ts: Option<i64>,
    pub url: Option<String>,
    pub host: Option<String>,
    pub status: Option<i32>,
    pub mime: Option<String>,
    pub digest: Option<String>,
    pub length: Option<i64>,
    pub offset: Option<i64>,
    pub warc_file: Option<String>,
    /// Inferred unless the index states it: `revisit` for `warc/revisit`,
    /// `response` when there's an HTTP status, otherwise `resource`.
    pub record_type: Option<String>,
}

fn as_string(v: Option<&Value>) -> Option<String> {
    match v? {
        Value::String(s) if !s.is_empty() && s != "-" => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

/// CDXJ writers disagree on whether numbers are strings. Accept both.
fn as_i64(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

/// Host portion of a hierarchical URL (`scheme://...`), lowercased, without
/// userinfo or port. `None` for non-hierarchical URIs such as Browsertrix's
/// `urn:pageinfo:https://...` entries, which aren't fetches from that host.
pub fn host_of(url: &str) -> Option<String> {
    let (scheme, rest) = url.split_once("://")?;
    let scheme_ok = scheme.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c));
    if !scheme_ok {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next()?;
    let hostport = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    let host = if let Some(stripped) = hostport.strip_prefix('[') {
        // IPv6 literal
        stripped.split(']').next()?
    } else {
        hostport.split(':').next()?
    };
    if host.is_empty() { None } else { Some(host.to_ascii_lowercase()) }
}

/// Parse one CDXJ line. Returns `Ok(None)` for blank and `!meta` lines.
pub fn parse_line(line: &str) -> Result<Option<Capture>> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.is_empty() || line.starts_with('!') {
        return Ok(None);
    }
    let bad = || Error::Format(format!("malformed CDXJ line: {}", truncate(line)));
    let (surt, rest) = line.split_once(' ').ok_or_else(bad)?;
    let (timestamp, json) = rest.split_once(' ').ok_or_else(bad)?;
    let obj: Map<String, Value> = serde_json::from_str(json).map_err(|_| bad())?;

    let url = as_string(obj.get("url"));
    let mime = as_string(obj.get("mime"));
    let status = as_i64(obj.get("status")).and_then(|s| i32::try_from(s).ok());
    // CDXJ rarely states the record type, so infer it. Entries without an HTTP
    // status are WARC resource records, e.g. Browsertrix's urn:pageinfo:,
    // urn:text:, and urn:view: (screenshot) entries.
    let record_type = as_string(obj.get("recordType")).or_else(|| {
        Some(
            if mime.as_deref() == Some("warc/revisit") {
                "revisit"
            } else if status.is_some() {
                "response"
            } else {
                "resource"
            }
            .to_string(),
        )
    });
    Ok(Some(Capture {
        surt: surt.to_string(),
        timestamp: timestamp.to_string(),
        ts: parse_cdx_ts(timestamp),
        host: url.as_deref().and_then(host_of),
        url,
        status,
        mime,
        digest: as_string(obj.get("digest")),
        length: as_i64(obj.get("length")),
        offset: as_i64(obj.get("offset")),
        warc_file: as_string(obj.get("filename")),
        record_type,
    }))
}

fn truncate(s: &str) -> &str {
    match s.char_indices().nth(120) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_py_wacz_line() {
        let l = r#"com,example)/a 20240101120005 {"url": "https://example.com/a", "mime": "text/html", "status": "200", "digest": "sha1:6B", "length": "336", "offset": "346", "filename": "example.warc.gz"}"#;
        let c = parse_line(l).unwrap().unwrap();
        assert_eq!(c.surt, "com,example)/a");
        assert_eq!(c.status, Some(200));
        assert_eq!(c.length, Some(336));
        assert_eq!(c.offset, Some(346));
        assert_eq!(c.host.as_deref(), Some("example.com"));
        assert_eq!(c.warc_file.as_deref(), Some("example.warc.gz"));
        assert_eq!(c.record_type.as_deref(), Some("response"));
        assert_eq!(c.ts, Some(1_704_110_405_000_000));
    }

    #[test]
    fn numeric_fields_and_revisit() {
        let l = r#"com,example)/ 20240102120000 {"url": "https://example.com/", "mime": "warc/revisit", "status": 200, "length": 10, "offset": 0}"#;
        let c = parse_line(l).unwrap().unwrap();
        assert_eq!(c.status, Some(200));
        assert_eq!(c.record_type.as_deref(), Some("revisit"));
    }

    #[test]
    fn browsertrix_urn_entries_are_resources() {
        let l = r#"urn:pageinfo:https://e.com/ 20260828211232 {"url":"urn:pageinfo:https://e.com/","mime":"application/json","digest":"ba5f","length":"9259","offset":"5612762","filename":"rec.warc.gz"}"#;
        let c = parse_line(l).unwrap().unwrap();
        assert_eq!(c.record_type.as_deref(), Some("resource"));
        assert_eq!(c.status, None);
        assert_eq!(c.host, None);
    }

    #[test]
    fn skips_meta_and_blank() {
        assert_eq!(parse_line("!meta 0 {}").unwrap(), None);
        assert_eq!(parse_line("").unwrap(), None);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_line("no-json-here").is_err());
        assert!(parse_line("a b {not json").is_err());
    }

    #[test]
    fn hosts() {
        assert_eq!(host_of("https://User@Example.COM:8080/x?y").as_deref(), Some("example.com"));
        assert_eq!(host_of("http://[::1]:80/").as_deref(), Some("::1"));
        assert_eq!(host_of("urn:pageinfo:https://example.com/"), None);
        assert_eq!(host_of("example.com/no-scheme"), None);
    }
}
