//! Expand `src` arguments: local glob patterns become sorted file lists.
//!
//! DuckDB's own globbing isn't reachable from here: table-function arguments
//! can't contain subqueries (so `glob()` can't feed a list), and the C API's
//! glob function is in the unstable v2 API. So local patterns are expanded
//! with the `glob` crate, and remote patterns are refused with a pointer to
//! lists. Remote globs (S3) come with the v2 adapter in Phase 3.

fn is_remote(src: &str) -> bool {
    src.contains("://")
}

fn has_glob(src: &str) -> bool {
    if is_remote(src) {
        // '?' starts a query string and '[' can appear in URLs; only '*' is
        // unambiguous.
        src.contains('*')
    } else {
        src.contains(['*', '?', '['])
    }
}

fn expand_home(src: &str) -> String {
    match (src.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(home)) => format!("{home}/{rest}"),
        _ => src.to_string(),
    }
}

/// Expand each source. Plain paths and URLs pass through unchanged.
pub fn expand(sources: Vec<String>) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for src in sources {
        if !has_glob(&src) {
            out.push(src);
            continue;
        }
        if is_remote(&src) {
            return Err(format!(
                "{src}: globs work only for local paths for now; pass a list of URLs instead"
            ));
        }
        let pattern = expand_home(&src);
        let paths = glob::glob(&pattern).map_err(|e| format!("{src}: bad glob pattern: {e}"))?;
        let mut matched: Vec<String> = paths
            .filter_map(Result::ok)
            .filter(|p| p.is_file())
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        if matched.is_empty() {
            return Err(format!("{src}: no files match"));
        }
        matched.sort();
        out.extend(matched);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_globs() {
        assert!(has_glob("crawls/*.wacz"));
        assert!(has_glob("crawl-?.wacz"));
        assert!(!has_glob("crawl.wacz"));
        assert!(!has_glob("https://e.com/c.wacz?sig=abc"));
        assert!(has_glob("s3://bucket/*.wacz"));
    }

    #[test]
    fn passes_through_and_refuses_remote_globs() {
        assert_eq!(expand(vec!["a.wacz".into()]).unwrap(), ["a.wacz"]);
        assert!(expand(vec!["s3://b/*.wacz".into()]).unwrap_err().contains("pass a list"));
    }

    #[test]
    fn expands_local() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../tests/data");
        let got = expand(vec![format!("{dir}/*.wacz")]).unwrap();
        let names: Vec<_> = got.iter().map(|p| p.rsplit('/').next().unwrap()).collect();
        assert_eq!(names, ["example.wacz", "handmade.wacz", "noindex.wacz"]);
        assert!(expand(vec![format!("{dir}/*.nope")]).unwrap_err().contains("no files match"));
    }
}
