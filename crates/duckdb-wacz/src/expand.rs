//! Expand `src` arguments: local glob patterns become sorted file lists.
//!
//! DuckDB's own globbing isn't reachable from here: table-function arguments
//! can't contain subqueries (so `glob()` can't feed a list), and the C API's
//! glob function is in the unstable v2 API. So local patterns are expanded
//! with the `glob` crate, and remote patterns are refused with a pointer to
//! lists. Remote globs (S3) come with the v2 adapter in Phase 3.

use std::path::Path;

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

/// Replace a leading `~/` (or `~\\` on Windows) with the home directory.
/// `home_dir` reads `HOME`, falling back to the user profile on Windows,
/// where `HOME` is usually unset.
pub fn expand_home(src: &str) -> String {
    let rest = src.strip_prefix("~/").or_else(|| if cfg!(windows) { src.strip_prefix("~\\") } else { None });
    match (rest, std::env::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest).to_string_lossy().into_owned(),
        _ => src.to_string(),
    }
}

/// Expand each source. Plain paths and URLs pass through unchanged, and so
/// does a local path with glob characters in it that names an existing file
/// (`crawl [1].wacz`), since as a pattern it would match other files.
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
        if Path::new(&pattern).is_file() {
            out.push(src);
            continue;
        }
        let paths = glob::glob(&pattern).map_err(|e| format!("{src}: bad glob pattern: {e}"))?;
        let mut matched = Vec::new();
        for p in paths {
            // An unreadable directory would silently drop its files.
            let p = p.map_err(|e| format!("{src}: {}: {}", e.path().display(), e.error()))?;
            if p.is_file() {
                matched.push(p.to_string_lossy().into_owned());
            }
        }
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
    fn expands_home() {
        let home = std::env::home_dir().unwrap();
        assert_eq!(expand_home("~/c/*.wacz"), home.join("c/*.wacz").to_string_lossy());
        assert_eq!(expand_home("a/~/b"), "a/~/b");
        assert_eq!(expand_home("~user/x"), "~user/x");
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

    /// A fresh empty directory under the system temp dir.
    fn scratch(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("wacz-expand-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn literal_path_with_glob_chars() {
        let d = scratch("literal");
        std::fs::write(d.join("crawl [1].wacz"), b"").unwrap();
        std::fs::write(d.join("crawl 1.wacz"), b"").unwrap();
        let lit = format!("{}/crawl [1].wacz", d.display());
        assert_eq!(expand(vec![lit.clone()]).unwrap(), [lit]);
        let pat = format!("{}/crawl ?.wacz", d.display());
        assert_eq!(expand(vec![pat]).unwrap(), [format!("{}/crawl 1.wacz", d.display())]);
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn unreadable_directory_is_an_error() {
        use std::os::unix::fs::PermissionsExt;
        let d = scratch("unreadable");
        let locked = d.join("locked");
        std::fs::create_dir(&locked).unwrap();
        std::fs::write(locked.join("a.wacz"), b"").unwrap();
        std::fs::write(d.join("b.wacz"), b"").unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root can read anything, so there is nothing to test.
        let readable = std::fs::read_dir(&locked).is_ok();
        let got = expand(vec![format!("{}/**/*.wacz", d.display())]);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::remove_dir_all(&d).unwrap();
        if !readable {
            let err = got.unwrap_err();
            assert!(err.contains("locked"), "{err}");
        }
    }
}
