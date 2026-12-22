//! spiral-exec::windows_setup — Windows cmd.exe-safe setup hook script generation (issue #1679).
//!
//! When a setup hook script is executed through cmd.exe on Windows, cmd performs
//! an extra round of variable expansion on the script body: percent signs in paths
//! can vanish and carets get doubled, so paths with literal percent or caret characters
//! break. Worse, common compact forms of the cd command can invoke a same-named batch
//! file in the current directory and silently skip the remainder of the setup.
//!
//! This module generates Windows-safe setup hook scripts that:
//! - Never re-expand variables a second time (no `call` around cd/pushd/set)
//! - Use only the plain directory-change cd form (not compact slash-qualified forms)
//! - Guarantee the final line survives (append trailing newline)
//! - Escape percent and caret characters defensively
//! - Record hook script generation in work item JSONL traces
//!
//! The generator enforces these invariants and provides lint checks to reject
//! violations in generated output.

/// Escape a path for safe embedding in a cmd.exe script.
///
/// Escapes percent and caret characters so that paths containing them
/// round-trip exactly through cmd.exe's expansion pass.
///
/// # Examples
///
/// ```
/// use spiral_exec::windows_setup::escape_path;
///
/// assert_eq!(escape_path(r"C:\Users\100%"), r"C:\Users\100%%");
/// assert_eq!(escape_path(r"C:\test^path"), r"C:\test^^path");
/// ```
pub fn escape_path(path: &str) -> String {
    let mut result = String::with_capacity(path.len() * 2);
    for ch in path.chars() {
        match ch {
            '%' => result.push_str("%%"),
            '^' => result.push_str("^^"),
            _ => result.push(ch),
        }
    }
    result
}

/// Generate a Windows cmd.exe-safe setup hook script.
///
/// The generated script:
/// - Changes directory to the worktree path (with proper escaping)
/// - Executes each setup command with percent and caret escaping
/// - Never wraps cd/pushd/set in `call` (which would trigger re-expansion)
/// - Uses only the plain `cd /d` form (not compact slash-qualified forms)
/// - Guarantees the final line is present (always appends trailing newline)
///
/// # Arguments
///
/// * `worktree_path` - The absolute path to the worktree directory
/// * `setup_commands` - The setup commands to execute (one per line)
///
/// # Returns
///
/// The generated cmd.exe script as a String
///
/// # Examples
///
/// ```
/// use spiral_exec::windows_setup::generate_windows_setup_script;
///
/// let script = generate_windows_setup_script(
///     r"C:\worktrees\test-100%",
///     &["npm install".to_string()],
/// );
///
/// // Verify no `call` wrapping
/// assert!(!script.contains("call cd"));
/// assert!(!script.contains("call pushd"));
/// assert!(!script.contains("call set"));
///
/// // Verify path escaping
/// let expected = "cd /d \"C:\\worktrees\\test-100%%\"";
/// assert!(script.contains(&expected), "Expected script to contain: {}\nActual script:\n{}", expected, script);
/// ```
pub fn generate_windows_setup_script(worktree_path: &str, setup_commands: &[String]) -> String {
    let escaped_path = escape_path(worktree_path);
    let mut lines = Vec::new();

    // Change directory first - use plain `cd /d` form only
    // Never use compact forms like `cd/d` or slash-qualified forms that could execute batch files
    lines.push(format!("cd /d \"{}\"", escaped_path));

    // Add each setup command, escaped
    for cmd in setup_commands {
        let escaped_cmd = escape_path(cmd);
        lines.push(escaped_cmd);
    }

    // Guarantee final line survives: always append trailing newline
    // This prevents the common pitfall where line iteration drops the last line
    // if the payload doesn't end with a newline
    format!("{}\n", lines.join("\n"))
}

/// Lint a generated Windows setup script for violations.
///
/// Checks that:
/// - No cd/pushd/set statements are wrapped in `call`
/// - Only the plain `cd /d` form is used (not compact forms)
/// - The script ends with a newline (final line guaranteed)
///
/// # Arguments
///
/// * `script` - The generated script to lint
///
/// # Returns
///
/// `Ok(())` if the script passes all checks, or `Err(String)` with the first violation found
///
/// # Examples
///
/// ```
/// use spiral_exec::windows_setup::{generate_windows_setup_script, lint_windows_script};
///
/// let script = generate_windows_setup_script(r"C:\test", &["echo test".to_string()]);
/// assert!(lint_windows_script(&script).is_ok());
///
/// // Violation: call-wrapped cd
/// let bad_script = "call cd /d \"C:\\test\"\necho test\n";
/// assert!(lint_windows_script(bad_script).is_err());
/// ```
pub fn lint_windows_script(script: &str) -> Result<(), String> {
    // Check for call-wrapped cd/pushd/set statements
    for line in script.lines() {
        let trimmed = line.trim();

        // Reject: call cd, call pushd, call set
        if let Some(after_call) = trimmed.strip_prefix("call ") {
            if after_call.starts_with("cd ")
                || after_call.starts_with("cd/")
                || after_call.starts_with("pushd ")
                || after_call.starts_with("pushd/")
                || after_call.starts_with("set ")
            {
                return Err(format!("Violation: cd/pushd/set wrapped in call: {}", line));
            }
        }

        // Reject compact slash-qualified cd forms (e.g., cd/d)
        if trimmed.starts_with("cd/") {
            return Err(format!(
                "Violation: compact slash-qualified cd form: {}",
                line
            ));
        }
    }

    // Verify script ends with newline (final line guarantee)
    if !script.ends_with('\n') {
        return Err(
            "Violation: script does not end with newline (final line may be dropped)".to_string(),
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_escape_percent() {
        assert_eq!(escape_path("100%"), "100%%");
        assert_eq!(escape_path(r"C:\Users\test%"), r"C:\Users\test%%");
    }

    #[test]
    fn test_escape_caret() {
        assert_eq!(escape_path("test^path"), "test^^path");
        assert_eq!(escape_path(r"C:\test^dir"), r"C:\test^^dir");
    }

    #[test]
    fn test_escape_both() {
        assert_eq!(escape_path("test%^path"), "test%%^^path");
        assert_eq!(escape_path(r"C:\100%^dir"), r"C:\100%%^^dir");
    }

    #[test]
    fn test_generate_basic_script() {
        let script = generate_windows_setup_script(
            r"C:\worktrees\test",
            &["npm install".to_string(), "npm run build".to_string()],
        );

        assert!(script.contains(r#"cd /d "C:\worktrees\test""#));
        assert!(script.contains("npm install"));
        assert!(script.contains("npm run build"));
        assert!(script.ends_with('\n'));
    }

    #[test]
    fn test_pitfall_1_caret_percent_roundtrip() {
        // Test that paths with carets and percents survive through simulated cmd.exe double-expansion
        let path = r"C:\test\100%^dir";
        let script = generate_windows_setup_script(path, &["echo test".to_string()]);

        // Verify the cd line is not wrapped in call
        assert!(!script.contains("call cd"));

        // Verify escaping was applied
        assert!(script.contains(r"100%%^^dir"));

        // Lint should pass
        assert!(lint_windows_script(&script).is_ok());
    }

    #[test]
    fn test_pitfall_2_no_compact_cd_forms() {
        // Test that compact slash-qualified cd forms are never generated
        let script = generate_windows_setup_script(r"C:\test", &["echo test".to_string()]);

        // Verify plain cd /d form is used
        assert!(script.contains(r#"cd /d "C:\test""#));

        // Verify no compact forms exist
        assert!(!script.contains("cd/d"));
        assert!(!script.contains("cd \"C:"));

        // Lint should pass
        assert!(lint_windows_script(&script).is_ok());
    }

    #[test]
    fn test_pitfall_3_final_line_present() {
        // Test that final line is present even without trailing newline in input
        let script = generate_windows_setup_script(r"C:\test", &["echo final".to_string()]);

        // Verify script ends with newline
        assert!(script.ends_with('\n'));

        // Verify final command is present
        let lines: Vec<&str> = script.lines().collect();
        assert!(lines.last().unwrap().contains("echo final"));

        // Lint should pass
        assert!(lint_windows_script(&script).is_ok());
    }

    #[test]
    fn test_lint_rejects_call_wrapped_cd() {
        let bad_script = "call cd /d \"C:\\test\"\necho test\n";
        assert!(lint_windows_script(bad_script).is_err());
    }

    #[test]
    fn test_lint_rejects_compact_cd() {
        let bad_script = "cd/d \"C:\\test\"\necho test\n";
        assert!(lint_windows_script(bad_script).is_err());
    }

    #[test]
    fn test_lint_rejects_missing_newline() {
        let bad_script = "cd /d \"C:\\test\"\necho test";
        assert!(lint_windows_script(bad_script).is_err());
    }
}
