//! The table functions: `wacz_metadata`, `wacz_files`, `wacz_captures`,
//! `wacz_pages`, `wacz_logs`, `wacz_errors`.

use std::sync::Arc;

use wacz_core::cdxj::Capture;
use wacz_core::logs::LogEntry;
use wacz_core::pages::Page;
use wacz_core::wacz::{FileInfo, Metadata};

use crate::table::{BoxError, ColType::*, ColType, Rows, Source, Table, Val};

/// One row per WACZ that can't be used: it fails to open, or has no index.
/// These are what `ignore_errors := true` skips.
pub struct Errors;

impl Table for Errors {
    type Row = String;
    const NAME: &'static str = "wacz_errors";
    const KEEPS_FAILED: bool = true;

    fn columns() -> &'static [(&'static str, ColType)] {
        &[("wacz", Varchar), ("error", Varchar)]
    }

    fn rows(source: &Source) -> Result<Rows<String>, BoxError> {
        let err = match &source.opened {
            Err(e) => Some(e.clone()),
            // Starting the index scan reads nothing; it fails only when
            // there's no index.
            Ok(w) => w.captures().err().map(|e| e.to_string()),
        };
        Ok(Box::new(err.into_iter().map(Ok)))
    }

    fn value<'a>(s: &'a Source, r: &'a String, col: usize) -> Val<'a> {
        match col {
            0 => Val::Str(&s.src),
            1 => Val::Str(r),
            _ => Val::Null,
        }
    }
}

/// One row per WACZ, from its `datapackage.json`.
pub struct Meta;

impl Table for Meta {
    type Row = Metadata;
    const NAME: &'static str = "wacz_metadata";

    fn columns() -> &'static [(&'static str, ColType)] {
        &[
            ("wacz", Varchar),
            ("title", Varchar),
            ("description", Varchar),
            ("created", Timestamp),
            ("modified", Timestamp),
            ("software", Varchar),
            ("wacz_version", Varchar),
            ("main_page_url", Varchar),
            ("main_page_date", Timestamp),
            ("profile", Varchar),
            ("resources", Integer),
            ("has_datapackage_digest", Boolean),
            ("datapackage", Json),
        ]
    }

    fn rows(source: &Source) -> Result<Rows<Metadata>, BoxError> {
        Ok(Box::new(std::iter::once(source.wacz()?.metadata())))
    }

    fn value<'a>(s: &'a Source, r: &'a Metadata, col: usize) -> Val<'a> {
        let ts = |t: Option<i64>| t.map_or(Val::Null, Val::Ts);
        match col {
            0 => Val::Str(&s.src),
            1 => r.title.as_deref().into(),
            2 => r.description.as_deref().into(),
            3 => ts(r.created),
            4 => ts(r.modified),
            5 => r.software.as_deref().into(),
            6 => r.wacz_version.as_deref().into(),
            7 => r.main_page_url.as_deref().into(),
            8 => ts(r.main_page_date),
            9 => r.profile.as_deref().into(),
            10 => r.resources.map(|n| n.min(i32::MAX as usize) as i32).into(),
            11 => Val::Bool(r.has_datapackage_digest),
            12 => r.datapackage.as_deref().into(),
            _ => Val::Null,
        }
    }
}

/// One row per ZIP member, joined to `datapackage.json`.
pub struct Files;

impl Table for Files {
    type Row = FileInfo;
    const NAME: &'static str = "wacz_files";

    fn columns() -> &'static [(&'static str, ColType)] {
        &[
            ("wacz", Varchar),
            ("path", Varchar),
            ("method", Varchar),
            ("compressed_size", BigInt),
            ("size", BigInt),
            ("crc32", BigInt),
            ("local_header_offset", BigInt),
            ("hash", Varchar),
            ("manifest_bytes", BigInt),
        ]
    }

    fn rows(source: &Source) -> Result<Rows<FileInfo>, BoxError> {
        Ok(Box::new(source.wacz()?.files().into_iter().map(Ok)))
    }

    fn value<'a>(s: &'a Source, r: &'a FileInfo, col: usize) -> Val<'a> {
        match col {
            0 => Val::Str(&s.src),
            1 => Val::Str(&r.path),
            2 => Val::Str(&r.method),
            3 => Val::I64(r.compressed_size as i64),
            4 => Val::I64(r.size as i64),
            5 => Val::I64(r.crc32 as i64),
            6 => Val::I64(r.local_header_offset as i64),
            7 => r.hash.as_deref().into(),
            8 => r.manifest_bytes.map(|b| b as i64).into(),
            _ => Val::Null,
        }
    }
}

/// One row per CDXJ line. Reads indexes only, never WARC data.
pub struct Captures;

impl Table for Captures {
    type Row = Capture;
    const NAME: &'static str = "wacz_captures";

    fn columns() -> &'static [(&'static str, ColType)] {
        &[
            ("wacz", Varchar),
            ("surt", Varchar),
            ("host", Varchar),
            ("ts", Timestamp),
            ("url", Varchar),
            ("status", Integer),
            ("mime", Varchar),
            ("digest", Varchar),
            ("warc_length", BigInt),
            ("warc_offset", BigInt),
            ("warc_file", Varchar),
            ("record_type", Varchar),
            ("timestamp", Varchar),
        ]
    }

    fn rows(source: &Source) -> Result<Rows<Capture>, BoxError> {
        Ok(Box::new(source.wacz()?.captures()?))
    }

    fn value<'a>(s: &'a Source, r: &'a Capture, col: usize) -> Val<'a> {
        match col {
            0 => Val::Str(&s.src),
            1 => Val::Str(&r.surt),
            2 => r.host.as_deref().into(),
            3 => r.ts.map_or(Val::Null, Val::Ts),
            4 => r.url.as_deref().into(),
            5 => r.status.into(),
            6 => r.mime.as_deref().into(),
            7 => r.digest.as_deref().into(),
            8 => r.length.into(),
            9 => r.offset.into(),
            10 => r.warc_file.as_deref().into(),
            11 => r.record_type.as_deref().into(),
            12 => Val::Str(&r.timestamp),
            _ => Val::Null,
        }
    }
}

/// One row per page-list entry, across `pages/*.jsonl`.
pub struct Pages;

impl Table for Pages {
    type Row = (Arc<str>, Page);
    const NAME: &'static str = "wacz_pages";

    fn columns() -> &'static [(&'static str, ColType)] {
        &[
            ("wacz", Varchar),
            ("list", Varchar),
            ("id", Varchar),
            ("url", Varchar),
            ("ts", Timestamp),
            ("title", Varchar),
            ("status", Integer),
            ("mime", Varchar),
            ("seed", Boolean),
            ("depth", Integer),
            ("load_state", Integer),
        ]
    }

    fn rows(source: &Source) -> Result<Rows<(Arc<str>, Page)>, BoxError> {
        Ok(Box::new(source.wacz()?.pages()))
    }

    fn value<'a>(s: &'a Source, (list, p): &'a (Arc<str>, Page), col: usize) -> Val<'a> {
        match col {
            0 => Val::Str(&s.src),
            1 => Val::Str(list),
            2 => p.id.as_deref().into(),
            3 => p.url.as_deref().into(),
            4 => p.ts.map_or(Val::Null, Val::Ts),
            5 => p.title.as_deref().into(),
            6 => p.status.into(),
            7 => p.mime.as_deref().into(),
            8 => p.seed.into(),
            9 => p.depth.into(),
            10 => p.load_state.into(),
            _ => Val::Null,
        }
    }
}

/// One row per crawl-log line, across `logs/*`.
pub struct Logs;

impl Table for Logs {
    type Row = (Arc<str>, LogEntry);
    const NAME: &'static str = "wacz_logs";

    fn columns() -> &'static [(&'static str, ColType)] {
        &[
            ("wacz", Varchar),
            ("file", Varchar),
            ("ts", Timestamp),
            ("level", Varchar),
            ("context", Varchar),
            ("message", Varchar),
            ("page", Varchar),
            ("details", Json),
        ]
    }

    fn rows(source: &Source) -> Result<Rows<(Arc<str>, LogEntry)>, BoxError> {
        Ok(Box::new(source.wacz()?.logs()))
    }

    fn value<'a>(s: &'a Source, (file, e): &'a (Arc<str>, LogEntry), col: usize) -> Val<'a> {
        match col {
            0 => Val::Str(&s.src),
            1 => Val::Str(file),
            2 => e.ts.map_or(Val::Null, Val::Ts),
            3 => e.level.as_deref().into(),
            4 => e.context.as_deref().into(),
            5 => e.message.as_deref().into(),
            6 => e.page.as_deref().into(),
            7 => e.details.as_deref().into(),
            _ => Val::Null,
        }
    }
}
