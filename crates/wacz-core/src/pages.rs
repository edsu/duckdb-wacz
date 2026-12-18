//! Page lists (`pages/*.jsonl`, format `json-pages-1.0`).

use serde_json::{Map, Value};

use crate::time::parse_iso_ts;
use crate::{Error, Result};

/// One entry from a page list.
#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub id: Option<String>,
    pub url: Option<String>,
    pub ts: Option<i64>,
    pub title: Option<String>,
    pub status: Option<i32>,
    pub mime: Option<String>,
    pub seed: Option<bool>,
    pub depth: Option<i32>,
    pub load_state: Option<i32>,
}

fn s(obj: &Map<String, Value>, k: &str) -> Option<String> {
    match obj.get(k)? {
        Value::String(v) => Some(v.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn i(obj: &Map<String, Value>, k: &str) -> Option<i32> {
    match obj.get(k)? {
        Value::Number(n) => n.as_i64().and_then(|v| i32::try_from(v).ok()),
        Value::String(v) => v.trim().parse().ok(),
        _ => None,
    }
}

/// What a page-list line turned out to be.
#[derive(Debug, PartialEq)]
pub enum Line {
    /// The `{"format": ...}` header line.
    Header,
    Page(Page),
    Blank,
}

pub fn parse_line(line: &str) -> Result<Line> {
    let line = line.trim();
    if line.is_empty() {
        return Ok(Line::Blank);
    }
    let obj: Map<String, Value> = serde_json::from_str(line)
        .map_err(|e| Error::Format(format!("malformed page-list line: {e}")))?;
    if obj.contains_key("format") && !obj.contains_key("url") {
        return Ok(Line::Header);
    }
    Ok(Line::Page(Page {
        id: s(&obj, "id"),
        url: s(&obj, "url"),
        ts: s(&obj, "ts").as_deref().and_then(parse_iso_ts),
        title: s(&obj, "title"),
        status: i(&obj, "status"),
        mime: s(&obj, "mime"),
        seed: obj.get("seed").and_then(Value::as_bool),
        depth: i(&obj, "depth"),
        load_state: i(&obj, "loadState"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_and_page() {
        assert_eq!(parse_line(r#"{"format": "json-pages-1.0", "id": "pages"}"#).unwrap(), Line::Header);
        let Line::Page(p) = parse_line(
            r#"{"id": "p1", "url": "https://e.com/", "ts": "2024-01-01T12:00:00Z", "seed": true, "depth": 0, "status": 200, "loadState": 4}"#,
        )
        .unwrap() else {
            panic!()
        };
        assert_eq!(p.url.as_deref(), Some("https://e.com/"));
        assert_eq!(p.seed, Some(true));
        assert_eq!(p.status, Some(200));
        assert_eq!(p.load_state, Some(4));
        assert_eq!(p.ts, Some(1_704_110_400_000_000));
    }
}
