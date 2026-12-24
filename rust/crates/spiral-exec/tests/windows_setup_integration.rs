//! Integration tests for Windows setup hook script generation (issue #1679).
//!
//! These tests verify that generated scripts survive cmd.exe expansion pitfalls:
//! 1. Paths with carets and percent signs round-trip exactly
//! 2. No compact cd forms that could execute batch files
//! 3. Final script line is always present

use spiral_exec::windows_setup::{escape_path, generate_windows_setup_script, lint_windows_script};

#[test]
fn test_pitfall_1_percent_caret_roundtrip() {
    // Simulate a worktree path containing both percent and caret
    let sensitive_path = r"C:\worktrees\issue-1679\100%^build^dir";
    let script = generate_windows_setup_script(sensitive_path, &["npm install".to_string()]);

    // Verify the path was escaped properly
    assert!(script.contains(r"100%%^^build^^dir"));

    // Simulate cmd.exe double-expansion: %% -> %, ^^ -> ^
    let simulated_expansion = script.replace("%%", "%").replace("^^", "^");

    // Verify the original path bytes round-trip exactly
    assert!(simulated_expansion.contains(sensitive_path));

    // Lint should pass
    assert!(lint_windows_script(&script).is_ok());
}

#[test]
fn test_pitfall_2_no_batch_file_execution() {
    // Create a scenario where a batch file with the same name as the directory exists
    let worktree_path = r"C:\worktrees\setup";
    let script = generate_windows_setup_script(worktree_path, &["echo test".to_string()]);

    // Verify only the plain cd /d form is used (which cannot execute files)
    assert!(script.contains(r#"cd /d "C:\worktrees\setup""#));

    // Verify no compact slash-qualified forms exist
    assert!(!script.contains("cd/d"));
    assert!(!script.contains("cd \"C:"));
    assert!(!script.contains("cd /d C:")); // Unquoted form could be ambiguous

    // Lint should pass
    assert!(lint_windows_script(&script).is_ok());
}

#[test]
fn test_pitfall_3_final_line_survives() {
    // Create a script where the final line is critical
    let setup_commands = vec![
        "cd /d \"C:\\worktrees\"".to_string(),
        "npm install".to_string(),
        "npm run build".to_string(),
    ];

    let script = generate_windows_setup_script(r"C:\worktrees\final-test", &setup_commands);

    // Verify script ends with newline (guarantees final line survives)
    assert!(script.ends_with('\n'));

    // Parse the script and verify final line is present
    let lines: Vec<&str> = script.lines().collect();
    assert!(!lines.is_empty());

    let last_line = lines.last().unwrap();
    assert!(
        last_line.contains("npm run build"),
        "Final command missing: {}",
        last_line
    );

    // Lint should pass
    assert!(lint_windows_script(&script).is_ok());
}

#[test]
fn test_no_call_wrapping_in_generated_script() {
    // Generate a script with multiple commands
    let script = generate_windows_setup_script(
        r"C:\test",
        &[
            "cd /d \"C:\\another\"".to_string(),
            "set PATH=%PATH%;C:\\tools".to_string(),
            "pushd C:\\build".to_string(),
        ],
    );

    // Verify no cd/pushd/set is wrapped in call
    for line in script.lines() {
        let trimmed = line.trim();
        assert!(
            !trimmed.contains("call cd"),
            "Found call-wrapped cd: {}",
            trimmed
        );
        assert!(
            !trimmed.contains("call pushd"),
            "Found call-wrapped pushd: {}",
            trimmed
        );
        assert!(
            !trimmed.contains("call set"),
            "Found call-wrapped set: {}",
            trimmed
        );
    }

    // Lint should pass
    assert!(lint_windows_script(&script).is_ok());
}

#[test]
fn test_frozen_path_with_special_chars() {
    // Test with a path that contains both special characters and matches factory frozen path patterns
    let frozen_path = r"C:\repo\.github\workflows\100%^ci.yml";
    let script = generate_windows_setup_script(frozen_path, &["git status".to_string()]);

    // Verify escaping
    assert!(script.contains(r"100%%^^ci.yml"));

    // Verify no call wrapping
    assert!(!script.contains("call cd"));

    // Verify final line present
    assert!(script.ends_with('\n'));

    // Lint should pass
    assert!(lint_windows_script(&script).is_ok());
}

#[test]
fn test_escape_path_idempotent() {
    // Escaping should be idempotent on paths without special chars
    let simple_path = r"C:\Users\test\repo";
    let escaped = escape_path(simple_path);
    assert_eq!(escaped, simple_path);

    // Double-escaping should double the special chars
    let special_path = "100%";
    let once = escape_path(special_path);
    let twice = escape_path(&once);
    assert_eq!(once, "100%%");
    assert_eq!(twice, "100%%%%");
}

#[test]
fn test_generate_script_multiple_commands() {
    let commands = vec![
        "echo step 1".to_string(),
        "echo step 2".to_string(),
        "echo final step".to_string(),
    ];

    let script = generate_windows_setup_script(r"C:\test", &commands);
    let lines: Vec<&str> = script.lines().collect();

    // Should have cd line + 3 commands = 4 lines
    assert_eq!(lines.len(), 4);
    assert!(lines[0].contains("cd /d"));
    assert!(lines[1].contains("echo step 1"));
    assert!(lines[2].contains("echo step 2"));
    assert!(lines[3].contains("echo final step"));

    // Verify trailing newline
    assert!(script.ends_with('\n'));
}

#[test]
fn test_lint_catches_all_violations() {
    // Test various violations

    // Violation: call-wrapped cd
    let bad1 = "call cd /d \"C:\\test\"\necho test\n";
    assert!(lint_windows_script(bad1).is_err());

    // Violation: call-wrapped pushd
    let bad2 = "cd /d \"C:\\test\"\ncall pushd C:\\build\necho test\n";
    assert!(lint_windows_script(bad2).is_err());

    // Violation: call-wrapped set
    let bad3 = "cd /d \"C:\\test\"\ncall set PATH=%PATH%\necho test\n";
    assert!(lint_windows_script(bad3).is_err());

    // Violation: compact cd form
    let bad4 = "cd/d \"C:\\test\"\necho test\n";
    assert!(lint_windows_script(bad4).is_err());

    // Violation: missing trailing newline
    let bad5 = "cd /d \"C:\\test\"\necho test";
    assert!(lint_windows_script(bad5).is_err());

    // Valid script should pass
    let good = "cd /d \"C:\\test\"\necho test\n";
    assert!(lint_windows_script(good).is_ok());
}
