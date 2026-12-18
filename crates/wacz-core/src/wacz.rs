//! A WACZ: the ZIP plus its manifest, with streaming access to indexes and
//! page lists.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader};
use std::sync::Arc;

use flate2::read::MultiGzDecoder;
use serde_json::Value;

use crate::cdxj::{self, Capture};
use crate::logs::{self, LogEntry};
use crate::pages::{self, Page};
use crate::read::RangeReader;
use crate::zip::{Archive, Entry};
use crate::{Error, Result};

/// Manifests bigger than this are refused rather than loaded.
const MAX_DATAPACKAGE: u64 = 64 << 20;

/// One member of the WACZ, joined to its manifest entry if it has one.
#[derive(Debug, Clone)]
pub struct FileInfo {
    pub path: String,
    pub method: String,
    pub compressed_size: u64,
    pub size: u64,
    pub crc32: u32,
    pub local_header_offset: u64,
    /// `hash` from `datapackage.json`, e.g. `sha256:...`.
    pub hash: Option<String>,
    /// `bytes` from `datapackage.json`.
    pub manifest_bytes: Option<u64>,
}

#[derive(Debug, Clone)]
struct Resource {
    hash: Option<String>,
    bytes: Option<u64>,
}

pub struct Wacz {
    archive: Arc<Archive>,
    resources: HashMap<String, Resource>,
}

impl Wacz {
    /// Read the central directory and `datapackage.json`.
    pub fn open(reader: Arc<dyn RangeReader>) -> Result<Self> {
        let archive = Arc::new(Archive::open(reader)?);
        let mut resources = HashMap::new();
        if let Some(e) = archive.find("datapackage.json") {
            let bytes = archive.read_member(e, MAX_DATAPACKAGE)?;
            let dp: Value = serde_json::from_slice(&bytes)
                .map_err(|e| Error::Format(format!("datapackage.json: {e}")))?;
            for r in dp.get("resources").and_then(Value::as_array).into_iter().flatten() {
                if let Some(path) = r.get("path").and_then(Value::as_str) {
                    resources.insert(
                        path.to_string(),
                        Resource {
                            hash: r.get("hash").and_then(Value::as_str).map(str::to_string),
                            bytes: r.get("bytes").and_then(Value::as_u64),
                        },
                    );
                }
            }
        }
        Ok(Wacz { archive, resources })
    }

    pub fn archive(&self) -> &Archive {
        &self.archive
    }

    pub fn files(&self) -> Vec<FileInfo> {
        self.archive
            .entries
            .iter()
            .filter(|e| !e.is_dir())
            .map(|e| {
                let r = self.resources.get(&e.name);
                FileInfo {
                    path: e.name.clone(),
                    method: e.method.name(),
                    compressed_size: e.compressed_size,
                    size: e.size,
                    crc32: e.crc32,
                    local_header_offset: e.local_header_offset,
                    hash: r.and_then(|r| r.hash.clone()),
                    manifest_bytes: r.and_then(|r| r.bytes),
                }
            })
            .collect()
    }

    /// CDXJ index members, in name order.
    pub fn index_entries(&self) -> Vec<Entry> {
        let mut v: Vec<Entry> = self
            .archive
            .entries
            .iter()
            .filter(|e| {
                let n = e.name.as_str();
                n.starts_with("indexes/")
                    && [".cdx", ".cdxj", ".cdx.gz", ".cdxj.gz"].iter().any(|s| n.ends_with(s))
            })
            .cloned()
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// Page-list members (`pages/*.jsonl`), in name order.
    pub fn page_entries(&self) -> Vec<Entry> {
        let mut v: Vec<Entry> = self
            .archive
            .entries
            .iter()
            .filter(|e| e.name.starts_with("pages/") && e.name.ends_with(".jsonl"))
            .cloned()
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// Log members (`logs/*`), in name order.
    pub fn log_entries(&self) -> Vec<Entry> {
        let mut v: Vec<Entry> = self
            .archive
            .entries
            .iter()
            .filter(|e| e.name.starts_with("logs/") && !e.is_dir())
            .cloned()
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    /// Stream every log line, tagged with the log's path in the WACZ.
    pub fn logs(&self) -> impl Iterator<Item = Result<(Arc<str>, LogEntry)>> + Send + 'static {
        let lines = Lines::new(self.archive.clone(), self.log_entries());
        lines.filter_map(|r| match r {
            Ok((path, line)) => logs::parse_line(&line).map(|e| Ok((path, e))),
            Err(e) => Some(Err(e)),
        })
    }

    /// Stream every capture in every CDXJ index. Never touches a WARC.
    pub fn captures(&self) -> Result<impl Iterator<Item = Result<Capture>> + Send + 'static> {
        let entries = self.index_entries();
        if entries.is_empty() {
            return Err(Error::Format(
                "no CDXJ index under indexes/ (WACZs without an index aren't supported yet)".into(),
            ));
        }
        let lines = Lines::new(self.archive.clone(), entries);
        Ok(lines.filter_map(|r| match r {
            Ok((_, line)) => cdxj::parse_line(&line).transpose(),
            Err(e) => Some(Err(e)),
        }))
    }

    /// Stream every page from every page list, tagged with the list name
    /// (the file stem, e.g. `pages` or `extraPages`).
    pub fn pages(&self) -> impl Iterator<Item = Result<(Arc<str>, Page)>> + Send + 'static {
        let lines = Lines::new(self.archive.clone(), self.page_entries());
        let mut last: Option<(Arc<str>, Arc<str>)> = None;
        lines.filter_map(move |r| match r {
            Ok((path, line)) => match pages::parse_line(&line) {
                Ok(pages::Line::Page(p)) => {
                    // Map each member path to its list name once, not per line.
                    let list = match &last {
                        Some((lp, l)) if Arc::ptr_eq(lp, &path) => l.clone(),
                        _ => {
                            let l: Arc<str> = Arc::from(stem(&path));
                            last = Some((path, l.clone()));
                            l
                        }
                    };
                    Some(Ok((list, p)))
                }
                Ok(_) => None,
                Err(e) => Some(Err(e)),
            },
            Err(e) => Some(Err(e)),
        })
    }
}

/// Name of a page list or index: the file name without directory or
/// extensions.
fn stem(path: &str) -> &str {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.split('.').next().unwrap_or(file)
}

/// Lines from a sequence of members, decompressing `.gz` members. Each line is
/// tagged with its member's path.
struct Lines {
    archive: Arc<Archive>,
    pending: VecDeque<Entry>,
    current: Option<(Arc<str>, Box<dyn BufRead + Send>)>,
    buf: Vec<u8>,
}

impl Lines {
    fn new(archive: Arc<Archive>, entries: Vec<Entry>) -> Self {
        Lines { archive, pending: entries.into(), current: None, buf: Vec::new() }
    }

    fn open_next(&mut self) -> Result<bool> {
        let Some(e) = self.pending.pop_front() else { return Ok(false) };
        let raw = self.archive.open_member(&e)?;
        let reader: Box<dyn BufRead + Send> = if e.name.ends_with(".gz") {
            Box::new(BufReader::new(MultiGzDecoder::new(raw)))
        } else {
            Box::new(BufReader::new(raw))
        };
        self.current = Some((Arc::from(e.name.as_str()), reader));
        Ok(true)
    }
}

impl Iterator for Lines {
    type Item = Result<(Arc<str>, String)>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if self.current.is_none() {
                match self.open_next() {
                    Ok(true) => {}
                    Ok(false) => return None,
                    Err(e) => return Some(Err(e)),
                }
            }
            let (tag, reader) = self.current.as_mut().unwrap();
            self.buf.clear();
            match reader.read_until(b'\n', &mut self.buf) {
                Ok(0) => self.current = None,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&self.buf).into_owned();
                    return Some(Ok((tag.clone(), line)));
                }
                Err(e) => {
                    self.current = None;
                    self.pending.clear();
                    return Some(Err(e.into()));
                }
            }
        }
    }
}
