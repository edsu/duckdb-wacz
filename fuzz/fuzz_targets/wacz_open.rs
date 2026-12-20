//! Treat the input as a whole WACZ file: open it and read every table.
//!
//! Seeded from tests/data, so mutations start from valid ZIPs and reach the
//! index, page and log readers. Run with `make fuzz` (needs nightly).
#![no_main]

use std::sync::Arc;

use libfuzzer_sys::fuzz_target;
use wacz_core::warc::Options;
use wacz_core::{MemReader, Wacz};

/// Rows read per table. This bounds rows, not work: blank lines and other
/// skipped lines don't count, so an input that decompresses to millions of
/// them can still be slow. libFuzzer's `-timeout` (set in the Makefile)
/// reports those.
const CAP: usize = 100_000;

/// Records read through the index. Each one is a full parse, so fewer.
const RECORDS: usize = 100;

fuzz_target!(|data: &[u8]| {
    let Ok(w) = Wacz::open(Arc::new(MemReader(data.to_vec()))) else { return };
    let _ = w.metadata();
    let _ = w.files();
    if let Ok(caps) = w.captures() {
        caps.take(CAP).for_each(drop);
    }
    // Records as the index locates them, so mutated offsets and lengths and
    // the ZIP member lookup get exercised along with the WARC parser.
    if let Ok(caps) = w.captures() {
        let opts = Options { body: true, decode: true, max_body: 1 << 20 };
        for c in caps.take(RECORDS).flatten() {
            let (Some(f), Some(o), Some(l)) = (c.warc_file, c.offset, c.length) else { continue };
            let (Ok(o), Ok(l)) = (u64::try_from(o), u64::try_from(l)) else { continue };
            let _ = w.record(&f, o, l, &opts);
        }
    }
    w.pages().take(CAP).for_each(drop);
    w.logs().take(CAP).for_each(drop);
});
