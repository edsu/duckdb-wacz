//! Treat the input as one WARC record (gzipped or not) and parse it with and
//! without decoding. The first byte picks the options.
//!
//! Seeded from records in tests/data/example.warc.gz (`fuzz/seeds/record`).
#![no_main]

use libfuzzer_sys::fuzz_target;
use wacz_core::warc::{self, Options};

fuzz_target!(|data: &[u8]| {
    let Some((&flags, rec)) = data.split_first() else { return };
    let opts = Options { body: flags & 1 != 0, decode: flags & 2 != 0, max_body: 1 << 20 };
    if let Ok(r) = warc::read_record(rec, &opts) {
        let _ = warc::header(&r.warc_headers, "WARC-Type");
    }
});
