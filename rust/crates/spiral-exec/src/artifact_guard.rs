//! spiral_exec::artifact_guard — streaming decompression guard (issue #348).
//!
//! Enforces a size budget when decompressing artifacts. A gzip-compressed
//! stream is decompressed in chunks, accumulating the total output size.
//! The moment the cumulative size exceeds the budget, the decompression
//! is aborted and an error is returned, without allocating further output.
//!
//! This protects against a small compressed payload inflating to an
//! arbitrarily large size, exhausting memory or causing hangs. The guard
//! streams decompression chunk-by-chunk (64 KiB chunks) and cancels the
//! reader as soon as the budget is exceeded.
//!
//! # Example
//!
//! ```no_run
//! use std::fs::File;
//! use spiral_exec::artifact_guard::decompress_with_budget;
//!
//! let file = File::open("artifact.gz")?;
//! let mut output = Vec::new();
//! decompress_with_budget(file, 1_048_576, &mut output)?; // 1 MiB budget
//! # Ok::<(), spiral_exec::artifact_guard::GuardError>(())
//! ```

use std::io::{self, Read, Write};
use std::process::{Command, Stdio};

/// The chunk size for streaming decompression: 64 KiB.
const CHUNK_SIZE: usize = 64 * 1024;

/// Error returned when decompression is rejected or fails.
#[derive(Debug)]
pub enum GuardError {
    /// The decompressed output exceeded the budget.
    BudgetExceeded {
        /// The configured maximum decompressed size in bytes.
        budget: u64,
        /// The decompressed size at the moment of rejection.
        inflated: u64,
        /// The compressed size (if known).
        compressed: Option<u64>,
    },
    /// The gzip decompression process failed.
    DecompressionFailed(String),
    /// I/O error during decompression.
    Io(io::Error),
}

impl std::fmt::Display for GuardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GuardError::BudgetExceeded {
                budget, inflated, ..
            } => {
                write!(
                    f,
                    "artifact decompression rejected: inflated size {inflated} exceeds budget {budget}"
                )
            }
            GuardError::DecompressionFailed(msg) => {
                write!(f, "gzip decompression failed: {msg}")
            }
            GuardError::Io(e) => write!(f, "I/O error during decompression: {e}"),
        }
    }
}

impl std::error::Error for GuardError {}

impl From<io::Error> for GuardError {
    fn from(e: io::Error) -> Self {
        GuardError::Io(e)
    }
}

/// Decompress a gzip stream with a maximum decompressed size budget.
///
/// Streams decompression in fixed-size chunks, accumulating the total
/// output size. Returns an error immediately if the cumulative size
/// exceeds the budget, without allocating further output.
///
/// # Arguments
///
/// * `reader` - The source of the gzip-compressed data.
/// * `budget` - The maximum decompressed size in bytes.
/// * `output` - The writer to receive the decompressed data.
///
/// # Returns
///
/// * `Ok(())` if decompression completed within the budget.
/// * `Err(GuardError::BudgetExceeded)` if the budget was exceeded.
/// * `Err(GuardError::DecompressionFailed)` if the gzip process failed.
/// * `Err(GuardError::Io)` on I/O errors.
pub fn decompress_with_budget<R: Read + Send + 'static, W: Write>(
    mut reader: R,
    budget: u64,
    output: &mut W,
) -> Result<(), GuardError> {
    // Spawn gzip -d -c to decompress stdin to stdout.
    let mut child = Command::new("gzip")
        .arg("-d")
        .arg("-c")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| GuardError::DecompressionFailed(format!("failed to spawn gzip: {e}")))?;

    // Feed the compressed data to gzip's stdin.
    let mut gzip_stdin = child
        .stdin
        .take()
        .ok_or_else(|| GuardError::DecompressionFailed("stdin not available".to_string()))?;

    let mut input_buf = vec![0u8; CHUNK_SIZE];

    // Spawn a thread to feed data to gzip while we read from stdout.
    let feed_handle = std::thread::spawn(move || -> Result<u64, io::Error> {
        let mut total = 0u64;
        loop {
            match reader.read(&mut input_buf)? {
                0 => break,
                n => {
                    gzip_stdin.write_all(&input_buf[..n])?;
                    total += n as u64;
                }
            }
        }
        drop(gzip_stdin); // Close stdin to signal EOF.
        Ok(total)
    });

    // Read from gzip's stdout in chunks, checking the budget.
    let gzip_stdout = child
        .stdout
        .take()
        .ok_or_else(|| GuardError::DecompressionFailed("stdout not available".to_string()))?;

    let mut reader = io::BufReader::new(gzip_stdout);
    let mut total_inflated = 0u64;
    let mut chunk = vec![0u8; CHUNK_SIZE];

    loop {
        match reader.read(&mut chunk)? {
            0 => break, // EOF reached, decompression complete.
            n => {
                total_inflated += n as u64;
                if total_inflated > budget {
                    // Budget exceeded: kill the process and return error.
                    let _ = child.kill();
                    let _ = child.wait();

                    // Try to get the compressed size from the feed thread.
                    let compressed = feed_handle.join().ok().and_then(|r| r.ok());

                    return Err(GuardError::BudgetExceeded {
                        budget,
                        inflated: total_inflated,
                        compressed,
                    });
                }
                output.write_all(&chunk[..n])?;
            }
        }
    }

    // Wait for gzip to finish and check for errors.
    let status = child
        .wait()
        .map_err(|e| GuardError::DecompressionFailed(format!("gzip wait failed: {e}")))?;

    if !status.success() {
        return Err(GuardError::DecompressionFailed(format!(
            "gzip exited with status: {status}"
        )));
    }

    // Check if the feed thread encountered an error.
    match feed_handle.join() {
        Ok(Ok(total)) => {
            // Success: we could return total_compressed if needed.
            let _ = total;
        }
        Ok(Err(e)) => return Err(GuardError::Io(e)),
        Err(_) => {
            return Err(GuardError::DecompressionFailed(
                "feed thread panicked".to_string(),
            ))
        }
    }

    Ok(())
}

/// Result of a guarded decompression operation.
#[derive(Debug)]
pub struct GuardResult {
    /// The compressed size in bytes (if known).
    pub compressed_size: Option<u64>,
    /// The decompressed size in bytes.
    pub inflated_size: u64,
    /// Whether the decompression was rejected due to budget exceeded.
    pub rejected: bool,
}

/// Attempt decompression and return metadata about the operation.
///
/// Similar to [`decompress_with_budget`] but returns [`GuardResult`]
/// with metadata about sizes and whether the operation was rejected.
pub fn decompress_with_budget_and_stats<R: Read + Send + 'static, W: Write>(
    mut reader: R,
    budget: u64,
    output: &mut W,
) -> Result<GuardResult, GuardError> {
    // Spawn gzip -d -c.
    let mut child = Command::new("gzip")
        .arg("-d")
        .arg("-c")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| GuardError::DecompressionFailed(format!("failed to spawn gzip: {e}")))?;

    let mut gzip_stdin = child
        .stdin
        .take()
        .ok_or_else(|| GuardError::DecompressionFailed("stdin not available".to_string()))?;

    let mut input_buf = vec![0u8; CHUNK_SIZE];

    let feed_handle = std::thread::spawn(move || -> Result<u64, io::Error> {
        let mut total = 0u64;
        loop {
            match reader.read(&mut input_buf)? {
                0 => break,
                n => {
                    gzip_stdin.write_all(&input_buf[..n])?;
                    total += n as u64;
                }
            }
        }
        drop(gzip_stdin);
        Ok(total)
    });

    let gzip_stdout = child
        .stdout
        .take()
        .ok_or_else(|| GuardError::DecompressionFailed("stdout not available".to_string()))?;

    let mut reader = io::BufReader::new(gzip_stdout);
    let mut total_inflated = 0u64;
    let mut chunk = vec![0u8; CHUNK_SIZE];

    loop {
        match reader.read(&mut chunk)? {
            0 => break,
            n => {
                total_inflated += n as u64;
                if total_inflated > budget {
                    let _ = child.kill();
                    let _ = child.wait();

                    let compressed = feed_handle.join().ok().and_then(|r| r.ok());

                    return Ok(GuardResult {
                        compressed_size: compressed,
                        inflated_size: total_inflated,
                        rejected: true,
                    });
                }
                output.write_all(&chunk[..n])?;
            }
        }
    }

    let status = child
        .wait()
        .map_err(|e| GuardError::DecompressionFailed(format!("gzip wait failed: {e}")))?;

    if !status.success() {
        return Err(GuardError::DecompressionFailed(format!(
            "gzip exited with status: {status}"
        )));
    }

    let compressed = match feed_handle.join() {
        Ok(Ok(total)) => Some(total),
        _ => None,
    };

    Ok(GuardResult {
        compressed_size: compressed,
        inflated_size: total_inflated,
        rejected: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// Helper to create a gzip-compressed stream from data.
    fn gzip_compress(data: &[u8]) -> Vec<u8> {
        let mut child = Command::new("gzip")
            .arg("-c")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("failed to spawn gzip");

        {
            let mut stdin = child.stdin.take().unwrap();
            stdin
                .write_all(data)
                .expect("failed to write to gzip stdin");
        }

        let output = child.wait_with_output().expect("failed to wait for gzip");
        assert!(output.status.success(), "gzip compression failed");
        output.stdout
    }

    #[test]
    fn test_valid_artifact_within_budget() {
        let data = b"Hello, world! This is a test artifact.".repeat(100);
        let compressed = gzip_compress(&data);
        let budget = 1_000_000; // 1 MB

        let mut output = Vec::new();
        let result = decompress_with_budget(Cursor::new(compressed), budget, &mut output);

        assert!(result.is_ok(), "decompression should succeed: {:?}", result);
        assert_eq!(output, data, "output should match original data");
    }

    #[test]
    fn test_budget_exceeded() {
        // Create data that will compress well (repetitive) but inflate large.
        let data = vec![0u8; 10_000_000]; // 10 MB of zeros
        let compressed = gzip_compress(&data);
        let budget = 1_000_000; // 1 MB budget, should be exceeded

        let mut output = Vec::new();
        let result = decompress_with_budget(Cursor::new(compressed), budget, &mut output);

        match result {
            Err(GuardError::BudgetExceeded {
                budget: b,
                inflated,
                ..
            }) => {
                assert_eq!(b, budget);
                assert!(inflated > budget, "inflated should exceed budget");
                assert!(
                    inflated <= budget + 65536,
                    "should not inflate far beyond budget"
                );
            }
            other => panic!("expected BudgetExceeded, got {:?}", other),
        }

        // Output should not contain the full data (early rejection).
        assert!(output.len() < data.len(), "output should be truncated");
    }

    #[test]
    fn test_zero_budget_rejects_non_empty() {
        let data = b"Any data at all".to_vec();
        let compressed = gzip_compress(&data);
        let budget = 0; // Zero budget should reject any non-empty artifact.

        let mut output = Vec::new();
        let result = decompress_with_budget(Cursor::new(compressed), budget, &mut output);

        match result {
            Err(GuardError::BudgetExceeded {
                budget: b,
                inflated,
                ..
            }) => {
                assert_eq!(b, 0);
                assert!(inflated > 0, "even a small artifact should be rejected");
            }
            other => panic!("expected BudgetExceeded, got {:?}", other),
        }
    }

    #[test]
    fn test_stats_within_budget() {
        let data = b"Test data for stats".repeat(50);
        let compressed = gzip_compress(&data);
        let budget = 10_000;

        let mut output = Vec::new();
        let result = decompress_with_budget_and_stats(Cursor::new(compressed), budget, &mut output)
            .expect("decompression should succeed");

        assert!(!result.rejected, "should not be rejected");
        assert_eq!(result.inflated_size, data.len() as u64);
        assert!(result.compressed_size.is_some());
        assert!(result.compressed_size.unwrap() < result.inflated_size);
        assert_eq!(output, data);
    }

    #[test]
    fn test_stats_budget_exceeded() {
        let data = vec![0u8; 5_000_000]; // 5 MB
        let compressed = gzip_compress(&data);
        let budget = 100_000; // 100 KB

        let mut output = Vec::new();
        let result = decompress_with_budget_and_stats(Cursor::new(compressed), budget, &mut output)
            .expect("should return stats, not error");

        assert!(result.rejected, "should be marked as rejected");
        assert!(result.inflated_size > budget);
        assert!(result.compressed_size.is_some());
    }

    #[test]
    fn test_empty_input() {
        // Empty input should succeed with zero output.
        let compressed = gzip_compress(b"");
        let budget = 1_000_000;

        let mut output = Vec::new();
        let result = decompress_with_budget(Cursor::new(compressed), budget, &mut output);

        assert!(result.is_ok());
        assert!(output.is_empty());
    }

    #[test]
    fn test_large_artifact_early_rejection() {
        // Create a 40 MB artifact from repetitive content (compresses well).
        // The compressed size should be small (~40 KB), but inflating it
        // should be rejected early when the budget is 1 MB.
        let data = vec![0x42u8; 40 * 1024 * 1024]; // 40 MB
        let compressed = gzip_compress(&data);

        // The compressed size should be much smaller than 40 MB.
        assert!(
            compressed.len() < 100_000,
            "compressed should be small, got {} bytes",
            compressed.len()
        );

        let budget = 1_048_576; // 1 MiB budget

        let mut output = Vec::new();
        let result = decompress_with_budget(Cursor::new(compressed), budget, &mut output);

        match result {
            Err(GuardError::BudgetExceeded { inflated, .. }) => {
                assert!(inflated > budget);
                // The inflated size should not be 40 MB — we rejected early.
                assert!(
                    inflated < 10_000_000,
                    "should reject well before full inflation"
                );
            }
            other => panic!("expected BudgetExceeded, got {:?}", other),
        }
    }
}
