//! A WACZ: the ZIP plus its manifest, with streaming access to indexes and
//! page lists.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read};
use std::sync::{Arc, Mutex};

use flate2::read::MultiGzDecoder;
use serde_json::Value;

use crate::cdxj::{self, Capture};
use crate::logs::{self, LogEntry};
use crate::pages::{self, Page};
use crate::read::{RangeRead, RangeReader};
use crate::warc;
use crate::zip::{Archive, Entry, Method};
use crate::{Error, Result};

/// Manifests bigger than this are refused rather than loaded.
const MAX_DATAPACKAGE: u64 = 64 << 20;

/// Longest line read from an index, page list or log. Real lines are well
/// under a megabyte; the limit stops a small, highly compressed member with
/// no newlines from being read into memory whole.
const MAX_LINE: u64 = 64 << 20;

/// Read size for records. The CDXJ gives each record's length, so most are
/// one request; a large one is read in pieces as the body is consumed.
const RECORD_CHUNK: usize = 1 << 20;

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

/// The WACZ's own description, from `datapackage.json`.
#[derive(Debug, Clone, Default)]
pub struct Metadata {
    pub title: Option<String>,
    pub description: Option<String>,
    /// Microseconds since the epoch; `None` if missing or unparsable (the raw
    /// value is still in `datapackage`).
    pub created: Option<i64>,
    pub modified: Option<i64>,
    pub software: Option<String>,
    pub wacz_version: Option<String>,
    pub main_page_url: Option<String>,
    pub main_page_date: Option<i64>,
    pub profile: Option<String>,
    /// Number of entries in `resources`; `None` without a manifest.
    pub resources: Option<usize>,
    /// Whether `datapackage-digest.json` (hash and optional signature of the
    /// manifest) is present. Its contents aren't checked.
    pub has_datapackage_digest: bool,
    /// The whole manifest, re-serialized; `None` without one.
    pub datapackage: Option<String>,
}

pub struct Wacz {
    archive: Arc<Archive>,
    resources: HashMap<String, Resource>,
    /// Data offsets of WARC members, found on first use.
    warc_offsets: Mutex<HashMap<String, (u64, u64)>>,
}

/// Parse `datapackage.json`, if the archive has one.
fn read_manifest(archive: &Archive) -> Result<Option<Value>> {
    let Some(e) = archive.find("datapackage.json") else {
        return Ok(None);
    };
    let bytes = archive.read_member(e, MAX_DATAPACKAGE)?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| Error::Format(format!("datapackage.json: {e}")))
}

impl Wacz {
    /// Read the central directory and `datapackage.json`.
    pub fn open(reader: Arc<dyn RangeReader>) -> Result<Self> {
        let archive = Arc::new(Archive::open(reader)?);
        let mut resources = HashMap::new();
        // The parsed manifest can be large, and a query keeps every `Wacz`
        // open until it ends, so only the small resource map is kept.
        if let Some(dp) = read_manifest(&archive)? {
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
        Ok(Wacz { archive, resources, warc_offsets: Mutex::default() })
    }

    /// The WACZ's description from `datapackage.json`, read again from the
    /// archive. Fields that are missing or of the wrong type are `None`.
    pub fn metadata(&self) -> Result<Metadata> {
        let has_datapackage_digest = self.archive.find("datapackage-digest.json").is_some();
        let Some(dp) = read_manifest(&self.archive)? else {
            return Ok(Metadata { has_datapackage_digest, ..Metadata::default() });
        };
        let text = |k: &str| dp.get(k).and_then(Value::as_str).map(str::to_string);
        let time = |k: &str| dp.get(k).and_then(Value::as_str).and_then(crate::time::parse_iso_ts);
        Ok(Metadata {
            title: text("title"),
            description: text("description"),
            created: time("created"),
            modified: time("modified"),
            software: text("software"),
            wacz_version: text("wacz_version"),
            // The spec and py-wacz spell it mainPageURL.
            main_page_url: text("mainPageURL").or_else(|| text("mainPageUrl")),
            main_page_date: time("mainPageDate"),
            profile: text("profile"),
            resources: Some(dp.get("resources").and_then(Value::as_array).map_or(0, Vec::len)),
            has_datapackage_digest,
            datapackage: Some(dp.to_string()),
        })
    }

    /// Read the record at `offset` and `length` (from the CDXJ) in
    /// `archive/<warc_file>`. The WARC must be stored, not compressed, in the
    /// ZIP, as the WACZ spec requires, so the record can be read directly.
    pub fn record(&self, warc_file: &str, offset: u64, length: u64, opts: &warc::Options) -> Result<warc::Record> {
        let (start, size) = self.warc_member(warc_file)?;
        if offset.checked_add(length).is_none_or(|end| end > size) {
            return Err(Error::Format(format!(
                "record at {offset}+{length} lies outside {warc_file} ({size} bytes)"
            )));
        }
        let r = RangeRead::with_chunk(self.archive.reader().clone(), start + offset, length, RECORD_CHUNK);
        warc::read_record(r, opts)
    }

    /// Data offset and size of `archive/<warc_file>`.
    fn warc_member(&self, warc_file: &str) -> Result<(u64, u64)> {
        let mut cache = self.warc_offsets.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(&v) = cache.get(warc_file) {
            return Ok(v);
        }
        let name = format!("archive/{warc_file}");
        let e = self
            .archive
            .find(&name)
            .ok_or_else(|| Error::Format(format!("no {name} in the WACZ")))?;
        if e.method != Method::Stored {
            return Err(Error::Format(format!("{name} is compressed in the ZIP, so its records can't be read")));
        }
        let start = self.archive.data_offset(e)?;
        if start.checked_add(e.size).is_none_or(|end| end > self.archive.reader().size().unwrap_or(0)) {
            return Err(Error::Zip(format!("{name} lies outside the file")));
        }
        cache.insert(warc_file.to_string(), (start, e.size));
        Ok((start, e.size))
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

    fn wacz(members: &[(&str, &[u8])]) -> Wacz {
        Wacz::open(Arc::new(MemReader(stored_zip(members)))).unwrap()
    }

    #[test]
    fn long_zip_comment() {
        // The end record is past the first 4 KiB read, so the full tail is read.
        for n in [0usize, 4000, 5000, 0xFFFF] {
            let mut z = stored_zip(&[("datapackage.json", br#"{"title": "T"}"#)]);
            let len = z.len();
            z[len - 2..].copy_from_slice(&(n as u16).to_le_bytes());
            z.extend(std::iter::repeat_n(b'c', n));
            let w = Wacz::open(Arc::new(MemReader(z))).unwrap();
            assert_eq!(w.metadata().unwrap().title.as_deref(), Some("T"), "comment of {n}");
        }
    }

    #[test]
    fn records_by_offset() {
        let a = b"WARC/1.0\r\nWARC-Type: resource\r\nContent-Length: 3\r\n\r\nabc\r\n\r\n";
        let b = b"WARC/1.0\r\nWARC-Type: resource\r\nContent-Length: 2\r\n\r\nxy\r\n\r\n";
        let warc = [&a[..], &b[..]].concat();
        let w = wacz(&[("datapackage.json", b"{}"), ("archive/x.warc", &warc)]);
        let opts = warc::Options { body: true, decode: true, max_body: 100 };
        let (al, bl) = (a.len() as u64, b.len() as u64);
        assert_eq!(w.record("x.warc", 0, al, &opts).unwrap().body.unwrap(), b"abc");
        assert_eq!(w.record("x.warc", al, bl, &opts).unwrap().body.unwrap(), b"xy");
        // Cached member offset, same answer.
        assert_eq!(w.record("x.warc", al, bl, &opts).unwrap().body.unwrap(), b"xy");
        let err = |f, o, l| w.record(f, o, l, &opts).unwrap_err().to_string();
        assert!(err("x.warc", al, bl + 1).contains("lies outside"));
        assert!(err("x.warc", u64::MAX, 2).contains("lies outside"));
        assert!(err("y.warc", 0, 1).contains("no archive/y.warc"));
        assert!(err("x.warc", 1, al).contains("not a WARC"));
    }

    #[test]
    fn metadata_without_manifest() {
        let m = wacz(&[("datapackage-digest.json", b"{}")]).metadata().unwrap();
        assert!(m.has_datapackage_digest);
        assert!(m.datapackage.is_none() && m.resources.is_none() && m.title.is_none());
    }

    #[test]
    fn metadata_fields() {
        let dp = br#"{"title": "T", "created": "2024-01-01T12:00:00Z", "modified": "yesterday",
            "mainPageURL": "https://example.com/", "mainPageDate": "2024-01-01T12:00:00Z",
            "software": 5, "resources": [{"path": "a"}, {"path": "b"}]}"#;
        let m = wacz(&[("datapackage.json", dp)]).metadata().unwrap();
        assert_eq!(m.title.as_deref(), Some("T"));
        assert_eq!(m.created, Some(1_704_110_400_000_000));
        assert_eq!(m.main_page_date, m.created);
        assert_eq!(m.main_page_url.as_deref(), Some("https://example.com/"));
        // Unparsable dates and wrongly typed fields are None, not errors.
        assert_eq!(m.modified, None);
        assert_eq!(m.software, None);
        assert_eq!(m.resources, Some(2));
        assert!(!m.has_datapackage_digest);
        assert!(m.datapackage.unwrap().contains("\"yesterday\""));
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
