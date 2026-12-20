//! Feed one line to each line-level parser: CDXJ, page lists, crawl logs,
//! timestamps, and host extraction.
#![no_main]

use libfuzzer_sys::fuzz_target;
use wacz_core::{cdxj, logs, pages, time};

fuzz_target!(|line: &str| {
    let _ = cdxj::parse_line(line);
    let _ = pages::parse_line(line);
    let _ = logs::parse_line(line);
    let _ = time::parse_cdx_ts(line);
    let _ = time::parse_iso_ts(line);
    let _ = cdxj::host_of(line);
});
