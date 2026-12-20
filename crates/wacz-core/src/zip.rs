//! Just enough ZIP to read a WACZ with range requests: the central directory
//! (including ZIP64), local headers, and member streams.

use std::io::Read;
use std::sync::Arc;

use flate2::read::DeflateDecoder;

use crate::read::{RangeRead, RangeReader};
use crate::{Error, Result};

const EOCD_SIG: u32 = 0x0605_4b50;
const ZIP64_LOCATOR_SIG: u32 = 0x0706_4b50;
const ZIP64_EOCD_SIG: u32 = 0x0606_4b50;
const CDH_SIG: u32 = 0x0201_4b50;
const LFH_SIG: u32 = 0x0403_4b50;

const EOCD_LEN: usize = 22;
const ZIP64_LOCATOR_LEN: usize = 20;
const LFH_LEN: usize = 30;
const MAX_COMMENT: usize = 0xFFFF;

/// Upper bound on a central directory we're willing to load into memory.
const MAX_CENTRAL_DIR: u64 = 512 << 20;

/// Compression method of a member.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Stored,
    Deflate,
    Other(u16),
}

impl Method {
    fn from_u16(m: u16) -> Self {
        match m {
            0 => Method::Stored,
            8 => Method::Deflate,
            n => Method::Other(n),
        }
    }

    pub fn name(&self) -> String {
        match self {
            Method::Stored => "stored".into(),
            Method::Deflate => "deflate".into(),
            Method::Other(n) => format!("method-{n}"),
        }
    }
}

/// One central-directory entry.
#[derive(Debug, Clone)]
pub struct Entry {
    pub name: String,
    pub method: Method,
    pub crc32: u32,
    pub compressed_size: u64,
    pub size: u64,
    pub local_header_offset: u64,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.name.ends_with('/')
    }
}

struct Cursor<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Cursor<'a> {
    fn new(b: &'a [u8]) -> Self {
        Cursor { b, p: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let s = self
            .b
            .get(self.p..self.p + n)
            .ok_or_else(|| Error::Zip("truncated structure".into()))?;
        self.p += n;
        Ok(s)
    }
    fn u16(&mut self) -> Result<u16> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
}

fn read_vec(r: &dyn RangeReader, offset: u64, len: u64) -> Result<Vec<u8>> {
    let len = usize::try_from(len).map_err(|_| Error::Zip("length overflow".into()))?;
    let mut v = vec![0; len];
    r.read_at(offset, &mut v)?;
    Ok(v)
}

/// A parsed ZIP archive. Holds the central directory; member data is read on
/// demand.
pub struct Archive {
    reader: Arc<dyn RangeReader>,
    pub entries: Vec<Entry>,
}

struct Directory {
    offset: u64,
    size: u64,
    count: u64,
}

impl Archive {
    /// Read the end of the file and the central directory. Costs two reads
    /// (three for ZIP64) regardless of archive size.
    pub fn open(reader: Arc<dyn RangeReader>) -> Result<Self> {
        let size = reader.size()?;
        let dir = find_directory(reader.as_ref(), size)?;
        if dir.size > MAX_CENTRAL_DIR {
            return Err(Error::Zip(format!("central directory too large ({} bytes)", dir.size)));
        }
        if dir.offset.checked_add(dir.size).is_none_or(|e| e > size) {
            return Err(Error::Zip("central directory lies outside the file".into()));
        }
        let buf = read_vec(reader.as_ref(), dir.offset, dir.size)?;
        let entries = parse_directory(&buf, dir.count)?;
        Ok(Archive { reader, entries })
    }

    pub fn reader(&self) -> &Arc<dyn RangeReader> {
        &self.reader
    }

    pub fn find(&self, name: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| e.name == name)
    }

    /// Offset of the member's data. The local header's name and extra-field
    /// lengths can differ from the central directory's, so this reads it.
    pub fn data_offset(&self, e: &Entry) -> Result<u64> {
        let h = read_vec(self.reader.as_ref(), e.local_header_offset, LFH_LEN as u64)?;
        let mut c = Cursor::new(&h);
        if c.u32()? != LFH_SIG {
            return Err(Error::Zip(format!("bad local header for {}", e.name)));
        }
        c.take(22)?;
        let name_len = c.u16()? as u64;
        let extra_len = c.u16()? as u64;
        Ok(e.local_header_offset + LFH_LEN as u64 + name_len + extra_len)
    }

    /// A sequential stream of the member's uncompressed bytes.
    pub fn open_member(&self, e: &Entry) -> Result<Box<dyn Read + Send>> {
        let start = self.data_offset(e)?;
        let raw = RangeRead::new(self.reader.clone(), start, e.compressed_size);
        match e.method {
            Method::Stored => Ok(Box::new(raw)),
            Method::Deflate => Ok(Box::new(DeflateDecoder::new(raw))),
            Method::Other(n) => Err(Error::Zip(format!(
                "{} uses unsupported compression method {n}",
                e.name
            ))),
        }
    }

    /// Read a whole member into memory, refusing anything larger than `limit`.
    pub fn read_member(&self, e: &Entry, limit: u64) -> Result<Vec<u8>> {
        if e.size > limit {
            return Err(Error::Format(format!(
                "{} is {} bytes, over the {limit}-byte limit",
                e.name, e.size
            )));
        }
        let mut out = Vec::with_capacity(e.size as usize);
        self.open_member(e)?.take(limit + 1).read_to_end(&mut out)?;
        if out.len() as u64 > limit {
            return Err(Error::Format(format!("{} exceeds its declared size", e.name)));
        }
        Ok(out)
    }
}

/// First read at the end of the file. Enough for the end records unless the
/// archive has a long comment; then the whole possible range is read.
const SMALL_TAIL: u64 = 4096;

/// Position of an end-of-central-directory record in `tail` whose comment
/// length reaches exactly to the end of the file.
fn find_eocd(tail: &[u8]) -> Option<usize> {
    if tail.len() < EOCD_LEN {
        return None;
    }
    (0..=tail.len() - EOCD_LEN).rev().find(|&i| {
        tail[i..i + 4] == EOCD_SIG.to_le_bytes() && {
            let clen = u16::from_le_bytes([tail[i + 20], tail[i + 21]]) as usize;
            i + EOCD_LEN + clen == tail.len()
        }
    })
}

fn find_directory(r: &dyn RangeReader, size: u64) -> Result<Directory> {
    let max_tail = size.min((EOCD_LEN + MAX_COMMENT + ZIP64_LOCATOR_LEN) as u64);
    if (max_tail as usize) < EOCD_LEN {
        return Err(Error::Zip("file too small to be a ZIP".into()));
    }
    let small = max_tail.min(SMALL_TAIL);
    let mut tail = read_vec(r, size - small, small)?;
    let mut found = find_eocd(&tail);
    // Read the rest if the record wasn't found, or a ZIP64 locator before it
    // may have been cut off.
    if small < max_tail && found.is_none_or(|p| p < ZIP64_LOCATOR_LEN) {
        tail = read_vec(r, size - max_tail, max_tail)?;
        found = find_eocd(&tail);
    }
    let pos =
        found.ok_or_else(|| Error::Zip("end of central directory not found (not a ZIP, or truncated)".into()))?;

    let mut c = Cursor::new(&tail[pos..]);
    c.take(4)?;
    let _disk = c.u16()?;
    let _cd_disk = c.u16()?;
    let _count_disk = c.u16()?;
    let count = c.u16()? as u64;
    let cd_size = c.u32()? as u64;
    let cd_offset = c.u32()? as u64;

    let needs_zip64 = count == 0xFFFF || cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF;
    let has_locator =
        pos >= ZIP64_LOCATOR_LEN && tail[pos - ZIP64_LOCATOR_LEN..][..4] == ZIP64_LOCATOR_SIG.to_le_bytes();

    if !has_locator {
        if needs_zip64 {
            return Err(Error::Zip("ZIP64 values present but no ZIP64 locator".into()));
        }
        return Ok(Directory { offset: cd_offset, size: cd_size, count });
    }

    let mut l = Cursor::new(&tail[pos - ZIP64_LOCATOR_LEN..pos]);
    l.take(4)?;
    let _disk = l.u32()?;
    let eocd64_offset = l.u64()?;
    let rec = read_vec(r, eocd64_offset, 56)?;
    let mut z = Cursor::new(&rec);
    if z.u32()? != ZIP64_EOCD_SIG {
        return Err(Error::Zip("bad ZIP64 end of central directory".into()));
    }
    z.take(8 + 2 + 2 + 4 + 4 + 8)?;
    let count = z.u64()?;
    let size = z.u64()?;
    let offset = z.u64()?;
    Ok(Directory { offset, size, count })
}

fn parse_directory(buf: &[u8], count: u64) -> Result<Vec<Entry>> {
    let mut c = Cursor::new(buf);
    let mut out = Vec::with_capacity(count.min(1 << 20) as usize);
    for _ in 0..count {
        if c.u32()? != CDH_SIG {
            return Err(Error::Zip("bad central directory entry".into()));
        }
        c.take(2 + 2 + 2)?; // made by, needed, flags
        let method = Method::from_u16(c.u16()?);
        c.take(4)?; // time, date
        let crc32 = c.u32()?;
        let mut compressed_size = c.u32()? as u64;
        let mut size = c.u32()? as u64;
        let name_len = c.u16()? as usize;
        let extra_len = c.u16()? as usize;
        let comment_len = c.u16()? as usize;
        c.take(2 + 2 + 4)?; // disk start, internal attrs, external attrs
        let mut local_header_offset = c.u32()? as u64;
        let name = String::from_utf8_lossy(c.take(name_len)?).into_owned();
        let extra = c.take(extra_len)?;
        c.take(comment_len)?;

        // ZIP64 extended information: only the fields whose 32-bit value is
        // saturated are present, in this order.
        let mut x = Cursor::new(extra);
        while x.p + 4 <= extra.len() {
            let id = x.u16()?;
            let len = x.u16()? as usize;
            let body = x.take(len)?;
            if id == 0x0001 {
                let mut f = Cursor::new(body);
                if size == 0xFFFF_FFFF {
                    size = f.u64()?;
                }
                if compressed_size == 0xFFFF_FFFF {
                    compressed_size = f.u64()?;
                }
                if local_header_offset == 0xFFFF_FFFF {
                    local_header_offset = f.u64()?;
                }
            }
        }

        out.push(Entry { name, method, crc32, compressed_size, size, local_header_offset });
    }
    Ok(out)
}
