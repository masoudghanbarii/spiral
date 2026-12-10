//! ADR-0001 D2 purity gate for `spiral-core`: the crate must stay free of
//! I/O, clocks and process spawning. Scans every `.rs` file under `src/`
//! for the offending std surface and fails when one appears. (This file
//! itself lives under `tests/`, which the scan does not cover.)

use std::fs;
use std::path::{Path, PathBuf};

/// Strings whose presence means the pure core stopped being pure.
const FORBIDDEN: [&str; 5] = [
    "std::fs",
    "std::net",
    "std::process",
    "SystemTime::now",
    "Instant::now",
];

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

#[test]
fn spiral_core_src_is_free_of_io_clocks_and_processes() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = Vec::new();
    collect_rust_files(&src, &mut files);
    assert!(
        !files.is_empty(),
        "no .rs files found under {} — did the scan look in the right place?",
        src.display()
    );

    let mut offenders: Vec<String> = Vec::new();
    for file in &files {
        let text = fs::read_to_string(file)
            .unwrap_or_else(|e| panic!("could not read {}: {e}", file.display()));
        for needle in FORBIDDEN {
            if text.contains(needle) {
                offenders.push(format!("{} contains {}", file.display(), needle));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "spiral-core must stay pure (ADR-0001 D2): I/O, clocks and process \
         spawning live in spiral-cli. Offenders:\n{}",
        offenders.join("\n")
    );
}
