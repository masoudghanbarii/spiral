//! Observational only. A failed shadow read cannot veto a retry.
use spiral_core::ci_excerpt::{render, Job, Limits, Scan, MAX_LINE};
use spiral_core::span::Span;
use std::io::{self, BufRead, BufReader, Read, Seek};

fn scan_reader(mut input: impl BufRead) -> io::Result<Scan> {
    let mut scan = Scan::default();
    let mut row = Vec::new();
    loop {
        row.clear();
        // Allow CRLF, draining an oversized line without allocating its tail.
        if input
            .by_ref()
            .take((MAX_LINE + 2) as u64)
            .read_until(b'\n', &mut row)?
            == 0
        {
            return Ok(scan);
        }
        let line = row.strip_suffix(b"\n").unwrap_or(&row);
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.len() > MAX_LINE {
            if !row.ends_with(b"\n") {
                input.skip_until(b'\n')?;
            }
            scan.skipped_line();
        } else {
            scan.push(&String::from_utf8_lossy(line));
        }
    }
}

fn read(mut file: std::fs::File) -> io::Result<Scan> {
    // Reuse the tail's handle and end position. Never reopen a replaced path
    // or chase new output appended after the authoritative tail was read.
    let end = file.stream_position()?;
    file.rewind()?;
    scan_reader(BufReader::new(file.take(end)))
}

pub(super) fn record(file: std::fs::File, span: &mut Span) {
    let Ok(scan) = read(file) else { return };
    let total = scan.line_count();
    let job = Job {
        id: 0,
        failed: true,
        scan,
    };
    let excerpt = render(&[job], Limits::default());
    let (bytes, selected, payload) = match excerpt {
        Some(e) => (e.bytes, e.selected_lines, e.payload),
        None => (0, 0, serde_json::Value::Null),
    };
    span.attrs.insert(
        "ci_excerpt_shadow".into(),
        serde_json::json!({
            "bytes": bytes, "selected_lines": selected, "skipped_lines": total - selected,
            "excerpt": payload,
        }),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversize_rows_and_partial_utf8_do_not_shift_the_last_failure() {
        let mut log = vec![b'x'; MAX_LINE + 1];
        log.extend_from_slice(b"\r\n\xff\nFAIL: final");
        for size in [1, 17, MAX_LINE, MAX_LINE + 2] {
            let scan = scan_reader(BufReader::with_capacity(size, &log[..])).unwrap();
            assert_eq!(scan.line_count(), 3);
            let excerpt = render(
                &[Job {
                    id: 0,
                    failed: true,
                    scan,
                }],
                Limits::default(),
            )
            .unwrap();
            assert_eq!(excerpt.payload["evidence"][0]["line"], 3);
            assert_eq!(excerpt.selected_lines, 2);
        }
    }

    #[test]
    fn stops_at_the_same_end_as_the_tail() {
        use std::io::Write;
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"cleanup\nFAIL: next run").unwrap();
        file.seek(io::SeekFrom::Start(8)).unwrap();
        let scan = read(file).unwrap();
        assert_eq!(scan.line_count(), 1);
        assert!(render(
            &[Job {
                id: 0,
                failed: true,
                scan
            }],
            Limits::default()
        )
        .is_none());
    }
}
