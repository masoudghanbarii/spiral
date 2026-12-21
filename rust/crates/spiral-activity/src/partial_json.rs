//! Tolerant partial-JSON parser with bounded input size (issue #1857).
//!
//! Renders a prefix of incomplete JSON without crashing on:
//! - Unterminated strings
//! - Bad escape sequences
//! - Deep nesting
//! - Oversized input (>1MB)

const MAX_INPUT_SIZE: usize = 1024 * 1024; // 1 MB
const MAX_DEPTH: usize = 32;

/// Attempts to render a prefix of partial JSON.
/// Returns a displayable string, never panics.
pub fn render_partial_json(input: &str) -> String {
    if input.len() > MAX_INPUT_SIZE {
        return format!("{}… [truncated]", &input[..MAX_INPUT_SIZE.min(input.len())]);
    }

    let trimmed = input.trim();
    if trimmed.is_empty() {
        return String::new();
    }

    // Attempt to parse with depth tracking and tolerant failure
    let mut depth = 0;
    let mut chars = trimmed.chars().peekable();
    let mut in_string = false;
    let mut escape_next = false;
    let mut result = String::new();

    while let Some(ch) = chars.next() {
        // Depth guard
        if depth > MAX_DEPTH {
            result.push_str("… [max depth]");
            break;
        }

        if escape_next {
            // Tolerate bad escape: show as-is
            result.push('\\');
            result.push(ch);
            escape_next = false;
            continue;
        }

        match ch {
            '\\' if in_string => {
                escape_next = true;
                result.push(ch);
            }
            '"' => {
                in_string = !in_string;
                result.push(ch);
            }
            '{' | '[' if !in_string => {
                depth += 1;
                result.push(ch);
            }
            '}' | ']' if !in_string => {
                depth = depth.saturating_sub(1);
                result.push(ch);
            }
            _ => result.push(ch),
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input() {
        assert_eq!(render_partial_json(""), "");
        assert_eq!(render_partial_json("   "), "");
    }

    #[test]
    fn complete_json() {
        assert_eq!(render_partial_json(r#"{"a":1}"#), r#"{"a":1}"#);
        assert_eq!(render_partial_json("[1,2,3]"), "[1,2,3]");
    }

    #[test]
    fn unterminated_string() {
        let partial = r#"{"key": "value"#;
        let result = render_partial_json(partial);
        assert!(result.contains("key"));
        assert!(result.contains("value"));
    }

    #[test]
    fn bad_escape_sequence() {
        let partial = r#"{"key": "val\q"#;
        let result = render_partial_json(partial);
        assert!(result.contains(r"\q"));
    }

    #[test]
    fn deep_nesting_guard() {
        let deep = "[".repeat(100);
        let result = render_partial_json(&deep);
        assert!(result.contains("max depth") || result.len() < 100);
    }

    #[test]
    fn oversized_input() {
        let huge = "a".repeat(MAX_INPUT_SIZE + 100);
        let result = render_partial_json(&huge);
        assert!(result.contains("truncated"));
        assert!(result.len() < huge.len());
    }
}