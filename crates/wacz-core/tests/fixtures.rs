use std::path::PathBuf;
use std::sync::Arc;

use wacz_core::{MemReader, RangeReader, Wacz};

fn open(name: &str) -> Wacz {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/data").join(name);
    let r: Arc<dyn RangeReader> = Arc::new(MemReader(std::fs::read(&p).unwrap()));
    Wacz::open(r).unwrap()
}

#[test]
fn py_wacz_files_join_manifest() {
    let w = open("example.wacz");
    let files = w.files();
    assert_eq!(files.len(), 6);
    let warc = files.iter().find(|f| f.path == "archive/example.warc.gz").unwrap();
    assert_eq!(warc.method, "stored");
    assert!(warc.hash.as_deref().unwrap().starts_with("sha256:"));
    assert_eq!(warc.manifest_bytes, Some(warc.size));
    // py-wacz deflates small members; we must read them anyway.
    let pages = files.iter().find(|f| f.path == "pages/pages.jsonl").unwrap();
    assert_eq!(pages.method, "deflate");
}

#[test]
fn py_wacz_captures_from_zipnum_gz() {
    let w = open("example.wacz");
    let caps: Vec<_> = w.captures().unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(caps.len(), 8);
    assert_eq!(caps.iter().filter(|c| c.record_type.as_deref() == Some("revisit")).count(), 1);
    let statuses: Vec<_> = caps.iter().map(|c| c.status.unwrap()).collect();
    assert!(statuses.contains(&404) && statuses.contains(&301));
    assert!(caps.iter().all(|c| c.ts.is_some() && c.offset.is_some()));
}

#[test]
fn handmade_matches_py_wacz_captures() {
    let a: Vec<_> = open("example.wacz").captures().unwrap().collect::<Result<_, _>>().unwrap();
    let b: Vec<_> = open("handmade.wacz").captures().unwrap().collect::<Result<_, _>>().unwrap();
    assert_eq!(a, b);
}

#[test]
fn handmade_pages_with_lists() {
    let w = open("handmade.wacz");
    let pages: Vec<_> = w.pages().collect::<Result<_, _>>().unwrap();
    assert_eq!(pages.len(), 4);
    let lists: Vec<_> = pages.iter().map(|(l, _)| l.as_ref()).collect();
    assert_eq!(lists, ["extraPages", "pages", "pages", "pages"]);
    assert!(pages.iter().any(|(_, p)| p.url.as_deref() == Some("https://example.com/never-captured")));
}

/// Local headers carry ZIP64 extras the central directory doesn't, so data
/// offsets must come from the local header. Check the WARC's first bytes are
/// a gzip member.
#[test]
fn data_offset_uses_local_header() {
    let w = open("handmade.wacz");
    let a = w.archive();
    let e = a.find("archive/example.warc.gz").unwrap();
    let off = a.data_offset(e).unwrap();
    assert_eq!(off, e.local_header_offset + 30 + e.name.len() as u64 + 20);
    let mut magic = [0u8; 2];
    a.reader().read_at(off, &mut magic).unwrap();
    assert_eq!(magic, [0x1f, 0x8b]);
}

#[test]
fn truncated_file_fails_cleanly() {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/data/example.wacz");
    let mut bytes = std::fs::read(p).unwrap();
    bytes.truncate(bytes.len() - 10);
    let r: Arc<dyn RangeReader> = Arc::new(MemReader(bytes));
    let err = Wacz::open(r).err().unwrap().to_string();
    assert!(err.contains("end of central directory"), "{err}");
}

#[test]
fn not_a_zip() {
    let r: Arc<dyn RangeReader> = Arc::new(MemReader(b"hello world, definitely not a zip file".to_vec()));
    assert!(Wacz::open(r).is_err());
}
