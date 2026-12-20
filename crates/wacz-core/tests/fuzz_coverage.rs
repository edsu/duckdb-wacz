//! Every public function in wacz-core must be fuzzed, or be listed in
//! `NOT_FUZZED_DIRECTLY` with the reason it doesn't need its own call.
//!
//! wacz-core parses untrusted input (WACZs from anywhere on the web), and
//! each public function is a way in. Without this check, a new parser or
//! table could ship without ever being fuzzed. When this test fails:
//!
//! - for a new parser or reader, call it from a target in `fuzz/fuzz_targets/`
//!   (`lines.rs` for line parsers, `wacz_open.rs` for whole-archive readers);
//! - for an accessor or helper that only runs on already-parsed data, or that
//!   a fuzzed function already calls, add it to the list with that reason.
//!
//! The check is textual: a function counts as fuzzed when a fuzz target
//! contains `module::name(` (free functions) or `.name(` / `Type::name(`
//! (methods). See AGENTS.md.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

/// `module::[Type::]name` and why it needs no direct fuzz call.
const NOT_FUZZED_DIRECTLY: &[(&str, &str)] = &[
    ("read::RangeRead::new", "member reader; every fuzzed read of a member goes through it"),
    ("read::RangeRead::with_chunk", "RangeRead::new with a chunk size; same code"),
    ("zip::Method::name", "formats an already-parsed method; called by Wacz::files"),
    ("zip::Entry::is_dir", "inspects an already-parsed entry; called by Wacz::files and logs"),
    ("zip::Archive::open", "called by Wacz::open"),
    ("zip::Archive::reader", "accessor; parses nothing"),
    ("zip::Archive::find", "lookup in the parsed directory; called by Wacz::open"),
    ("zip::Archive::data_offset", "called by open_member"),
    ("zip::Archive::open_member", "called by Wacz::captures, pages and logs"),
    ("zip::Archive::read_member", "called by Wacz::open for datapackage.json"),
    ("wacz::Wacz::archive", "accessor; parses nothing"),
    ("wacz::Wacz::index_entries", "filters the parsed directory; called by Wacz::captures"),
    ("wacz::Wacz::page_entries", "filters the parsed directory; called by Wacz::pages"),
    ("wacz::Wacz::log_entries", "filters the parsed directory; called by Wacz::logs"),
];

/// Public functions in `src/`, as `module::name` or `module::Type::name`.
fn public_functions(src: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for entry in fs::read_dir(src).unwrap() {
        let path = entry.unwrap().path();
        let module = path.file_stem().unwrap().to_str().unwrap().to_string();
        if module == "lib" {
            continue;
        }
        let text = fs::read_to_string(&path).unwrap();
        let mut ty: Option<String> = None;
        for line in text.lines() {
            if line.starts_with("#[cfg(test)]") {
                break;
            }
            // `impl Type {` opens a block of inherent methods; trait impls
            // (`impl Trait for Type`) have no `pub fn`s, so ignoring them is
            // safe.
            if let Some(rest) = line.strip_prefix("impl") {
                let rest = rest.trim_start_matches(|c: char| c != ' ').trim();
                ty = Some(rest.split([' ', '<', '{']).next().unwrap().to_string());
                continue;
            }
            if line.starts_with('}') {
                ty = None;
            }
            let trimmed = line.trim_start();
            let Some(rest) = trimmed.strip_prefix("pub fn ") else { continue };
            let name: String = rest.chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            match (&ty, line.len() != trimmed.len()) {
                (Some(t), true) => out.insert(format!("{module}::{t}::{name}")),
                _ => out.insert(format!("{module}::{name}")),
            };
        }
    }
    out
}

fn is_fuzzed(key: &str, targets: &str) -> bool {
    let parts: Vec<&str> = key.split("::").collect();
    match parts[..] {
        [module, name] => targets.contains(&format!("{module}::{name}(")),
        [_, ty, name] => targets.contains(&format!(".{name}(")) || targets.contains(&format!("{ty}::{name}(")),
        _ => false,
    }
}

#[test]
fn every_public_function_is_fuzzed_or_explained() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let functions = public_functions(&root.join("src"));
    assert!(functions.len() > 10, "parsed too few functions: {functions:?}");

    let targets_dir = root.join("../../fuzz/fuzz_targets");
    let targets: String = fs::read_dir(&targets_dir)
        .unwrap()
        .map(|e| fs::read_to_string(e.unwrap().path()).unwrap())
        .collect();

    let allowed: BTreeSet<&str> = NOT_FUZZED_DIRECTLY.iter().map(|(k, _)| *k).collect();
    let missing: Vec<&String> =
        functions.iter().filter(|f| !allowed.contains(f.as_str()) && !is_fuzzed(f, &targets)).collect();
    assert!(
        missing.is_empty(),
        "public functions not reached by any fuzz target: {missing:?}\n\
         Call them from fuzz/fuzz_targets/, or add them to NOT_FUZZED_DIRECTLY with a reason."
    );

    // Entries for functions that were renamed or removed would hide new gaps.
    let stale: Vec<&&str> = allowed.iter().filter(|k| !functions.contains(**k)).collect();
    assert!(stale.is_empty(), "NOT_FUZZED_DIRECTLY lists functions that no longer exist: {stale:?}");
}
