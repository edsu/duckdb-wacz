//! The I/O abstraction and a buffered sequential reader over a byte range.

use std::io::{self, Read};
use std::sync::Arc;

use crate::Result;

/// Positional reads from a file-like source.
///
/// Implementations must be safe to call from several threads.
pub trait RangeReader: Send + Sync {
    /// Total size in bytes.
    fn size(&self) -> Result<u64>;

    /// Fill `buf` with the bytes starting at `offset`. Reading past the end is
    /// an error.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()>;
}

/// An in-memory [`RangeReader`], used in tests.
pub struct MemReader(pub Vec<u8>);

impl RangeReader for MemReader {
    fn size(&self) -> Result<u64> {
        Ok(self.0.len() as u64)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let start = usize::try_from(offset).map_err(|_| crate::Error::Io("offset overflow".into()))?;
        let end = start
            .checked_add(buf.len())
            .filter(|&e| e <= self.0.len())
            .ok_or_else(|| crate::Error::Io(format!("read past end at {offset}+{}", buf.len())))?;
        buf.copy_from_slice(&self.0[start..end]);
        Ok(())
    }
}

/// Default chunk size for sequential reads. Each chunk is one range request on
/// a remote source, so this trades memory for request count.
pub const DEFAULT_CHUNK: usize = 4 << 20;

/// Reads `[start, start + len)` from a [`RangeReader`] sequentially, in chunks.
pub struct RangeRead {
    reader: Arc<dyn RangeReader>,
    pos: u64,
    end: u64,
    buf: Vec<u8>,
    buf_pos: usize,
    chunk: usize,
}

impl RangeRead {
    pub fn new(reader: Arc<dyn RangeReader>, start: u64, len: u64) -> Self {
        Self::with_chunk(reader, start, len, DEFAULT_CHUNK)
    }

    pub fn with_chunk(reader: Arc<dyn RangeReader>, start: u64, len: u64, chunk: usize) -> Self {
        RangeRead {
            reader,
            pos: start,
            end: start + len,
            buf: Vec::new(),
            buf_pos: 0,
            chunk: chunk.max(1),
        }
    }
}

impl Read for RangeRead {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.buf_pos == self.buf.len() {
            let remaining = self.end - self.pos;
            if remaining == 0 {
                return Ok(0);
            }
            let n = remaining.min(self.chunk as u64) as usize;
            self.buf.resize(n, 0);
            self.reader
                .read_at(self.pos, &mut self.buf)
                .map_err(|e| io::Error::other(e.to_string()))?;
            self.pos += n as u64;
            self.buf_pos = 0;
        }
        let n = out.len().min(self.buf.len() - self.buf_pos);
        out[..n].copy_from_slice(&self.buf[self.buf_pos..self.buf_pos + n]);
        self.buf_pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_read_crosses_chunks() {
        let data: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
        let r: Arc<dyn RangeReader> = Arc::new(MemReader(data.clone()));
        let mut rr = RangeRead::with_chunk(r, 10, 500, 7);
        let mut out = Vec::new();
        rr.read_to_end(&mut out).unwrap();
        assert_eq!(out, &data[10..510]);
    }
}
