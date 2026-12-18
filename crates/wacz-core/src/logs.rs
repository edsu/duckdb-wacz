//! Crawl logs under `logs/`.
//!
//! Browsertrix writes JSON lines: `timestamp`, `logLevel`, `context`,
//! `message`, and a free-form `details` value. Other tools may write plain
//! text, so a line that isn't a JSON object becomes an entry whose `message`
//! is the whole line.

use serde_json::{Map, Value};

use crate::time::parse_iso_ts;

#[derive(Debug, Clone, PartialEq)]
pub struct LogEntry {
    pub ts: Option<i64>,
    pub level: Option<String>,
    pub context: Option<String>,
    pub message: Option<String>,
    /// The page this entry is about: `details.page`, else `details.url`.
    pub page: Option<String>,
    /// `details` re-serialized as JSON text.
    pub details: Option<String>,
}

fn s(obj: &Map<String, Value>, k: &str) -> Option<String> {
    match obj.get(k)? {
        Value::String(v) => Some(v.clone()),
        Value::Null => None,
        other => Some(other.to_string()),
    }
}

/// Parse one log line. Returns `None` for blank lines.
pub fn parse_line(line: &str) -> Option<LogEntry> {
    let line = line.trim_end_matches(['\r', '\n']);
    if line.trim().is_empty() {
        return None;
    }
    let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(line) else {
        return Some(LogEntry {
            ts: None,
            level: None,
            context: None,
            message: Some(line.to_string()),
            page: None,
            details: None,
        });
    };
    let details = obj.get("details").filter(|d| !d.is_null());
    let page = details.and_then(Value::as_object).and_then(|d| {
        ["page", "url"].iter().find_map(|k| d.get(*k).and_then(Value::as_str)).map(str::to_string)
    });
    Some(LogEntry {
        ts: s(&obj, "timestamp").as_deref().and_then(parse_iso_ts),
        level: s(&obj, "logLevel"),
        context: s(&obj, "context"),
        message: s(&obj, "message"),
        page,
        details: details.map(Value::to_string),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browsertrix_line() {
        let e = parse_line(
            r#"{"timestamp":"2026-08-28T21:12:30.100Z","logLevel":"warn","context":"pageStatus","message":"Page Load Timeout","details":{"page":"https://e.com/","workerid":0}}"#,
        )
        .unwrap();
        assert_eq!(e.level.as_deref(), Some("warn"));
        assert_eq!(e.context.as_deref(), Some("pageStatus"));
        assert_eq!(e.page.as_deref(), Some("https://e.com/"));
        assert_eq!(e.details.as_deref(), Some(r#"{"page":"https://e.com/","workerid":0}"#));
        assert!(e.ts.is_some());
    }

    #[test]
    fn details_may_be_a_list_or_missing() {
        let e = parse_line(r#"{"logLevel":"info","message":"m","details":[1,2]}"#).unwrap();
        assert_eq!(e.details.as_deref(), Some("[1,2]"));
        assert_eq!(e.page, None);
        let e = parse_line(r#"{"logLevel":"info","message":"m"}"#).unwrap();
        assert_eq!(e.details, None);
    }

    #[test]
    fn plain_text_line() {
        let e = parse_line("something went wrong\n").unwrap();
        assert_eq!(e.message.as_deref(), Some("something went wrong"));
        assert_eq!(e.level, None);
        assert_eq!(parse_line("   \n"), None);
    }
}
