//! An error that wraps another must say its cause once (#2577).
//!
//! thiserror's `#[error("{0}")]` on a `#[from]` or `#[source]` field prints
//! the inner error *and* returns it from `source()`. Anything that walks the
//! chain (anyhow's `{:#}`, its `Caused by:` list) then prints the same text
//! twice, as `relish local status` did: "No such file or directory (os error
//! 2): No such file or directory (os error 2)". `#[error(transparent)]`
//! forwards both the message and the source, so the cause appears once.

use std::path::{Path, PathBuf};

fn rust_sources(directory: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_sources(&path, found);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn no_error_variant_prints_its_source_as_its_whole_message() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sources = Vec::new();
    rust_sources(&root.join("src"), &mut sources);
    let mut offenders = Vec::new();
    for path in sources {
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        for (index, line) in lines.iter().enumerate() {
            if line.trim() != "#[error(\"{0}\")]" {
                continue;
            }
            let variant = lines.get(index + 1).copied().unwrap_or_default();
            if variant.contains("#[from]") || variant.contains("#[source]") {
                offenders.push(format!(
                    "{}:{}: {}",
                    path.strip_prefix(root).unwrap().display(),
                    index + 2,
                    variant.trim()
                ));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "use #[error(transparent)] for these, so the cause isn't printed twice:\n{}",
        offenders.join("\n")
    );
}
