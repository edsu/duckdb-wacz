//! A WACZ: the ZIP plus its manifest, with streaming access to indexes and
//! page lists.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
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

/// Longest line read from an index, page list or log. Real lines are well
/// under a megabyte; the limit stops a small, highly compressed member with
/// no newlines from being read into memory whole.
const MAX_LINE: u64 = 64 << 20;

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
    max_line: u64,
}

impl Lines {
    fn new(archive: Arc<Archive>, entries: Vec<Entry>) -> Self {
        Lines { archive, pending: entries.into(), current: None, buf: Vec::new(), max_line: MAX_LINE }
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
            // Read at most one byte past the limit, to tell a line that is
            // exactly max_line long from one that is longer.
            match (&mut **reader).take(self.max_line + 1).read_until(b'\n', &mut self.buf) {
                Ok(0) => self.current = None,
                Ok(n) if n as u64 > self.max_line => {
                    let msg = format!("{tag}: line longer than {} MiB", self.max_line >> 20);
                    self.current = None;
                    self.pending.clear();
                    return Some(Err(Error::Format(msg)));
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::read::MemReader;

    /// A ZIP of stored members, enough for `Archive::open`.
    fn stored_zip(members: &[(&str, &[u8])]) -> Vec<u8> {
        let (mut out, mut central) = (Vec::new(), Vec::new());
        for (name, data) in members {
            let offset = out.len() as u32;
            let crc = {
                let mut c = flate2::Crc::new();
                c.update(data);
                c.sum()
            };
            let fixed = |v: &mut Vec<u8>| {
                v.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]); // version, flags, method, time, date
                v.extend_from_slice(&crc.to_le_bytes());
                v.extend_from_slice(&(data.len() as u32).to_le_bytes());
                v.extend_from_slice(&(data.len() as u32).to_le_bytes());
                v.extend_from_slice(&(name.len() as u16).to_le_bytes());
                v.extend_from_slice(&[0, 0]); // extra length
            };
            out.extend_from_slice(b"PK\x03\x04");
            fixed(&mut out);
            out.extend_from_slice(name.as_bytes());
            out.extend_from_slice(data);
            central.extend_from_slice(b"PK\x01\x02\x14\x00");
            fixed(&mut central);
            central.extend_from_slice(&[0; 8]); // comment length, disk, attributes
            central.extend_from_slice(&[0; 2]);
            central.extend_from_slice(&offset.to_le_bytes());
            central.extend_from_slice(name.as_bytes());
        }
        let (cd_off, cd_len, n) = (out.len() as u32, central.len() as u32, members.len() as u16);
        out.extend_from_slice(&central);
        out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&n.to_le_bytes());
        out.extend_from_slice(&cd_len.to_le_bytes());
        out.extend_from_slice(&cd_off.to_le_bytes());
        out.extend_from_slice(&[0, 0]);
        out
    }

    fn lines(data: &[u8], max_line: u64) -> Vec<Result<String>> {
        let zip = stored_zip(&[("logs/a.log", data)]);
        let archive = Arc::new(Archive::open(Arc::new(MemReader(zip))).unwrap());
        let entries = archive.entries.clone();
        let mut l = Lines::new(archive, entries);
        l.max_line = max_line;
        l.map(|r| r.map(|(_, line)| line)).collect()
    }

    #[test]
    fn line_length_is_capped() {
        // Lines up to the limit (newline included) are fine.
        let got = lines(b"abcd\nefg\n", 5);
        assert_eq!(got.iter().map(|r| r.as_ref().unwrap().as_str()).collect::<Vec<_>>(), ["abcd\n", "efg\n"]);
        // A longer one is an error naming the member, and reading stops.
        let got = lines(b"ab\nabcdefgh\nxy\n", 5);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].as_ref().unwrap(), "ab\n");
        let err = got[1].as_ref().unwrap_err().to_string();
        assert!(err.contains("logs/a.log: line longer than"), "{err}");
        // So is a final line with no newline.
        assert!(lines(b"abcdefgh", 5)[0].is_err());
    }
}
