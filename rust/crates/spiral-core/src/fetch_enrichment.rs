//! spiral_core::fetch_enrichment — extract requested URLs from fetch tool calls.
//!
//! This module implements the enrichment pass that extracts URLs from
//! tool call arguments (specifically fetch-like operations), preserving
//! multi-URL arguments and filtering to HTTP/HTTPS schemes with redaction.

use serde_json::Value;

/// Extract requested URLs from a tool call's arguments.
///
/// Handles multi-value arguments (arrays of URLs) by preserving every
/// element. Filters to HTTP/HTTPS schemes and redacts credentials.
pub fn extract_requested_urls(args: &Value) -> Vec<String> {
    let mut urls = Vec::new();

    // Look for common URL fields in tool arguments
    for key in &["url", "urls", "url_list", "targets", "endpoint"] {
        if let Some(value) = args.get(key) {
            match value {
                Value::String(s) => {
                    if let Some(url) = sanitize_url(s) {
                        urls.push(url);
                    }
                }
                Value::Array(arr) => {
                    // Preserve every element in multi-value arrays
                    for item in arr {
                        if let Some(s) = item.as_str() {
                            if let Some(url) = sanitize_url(s) {
                                urls.push(url);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    urls
}

/// Sanitize a URL by filtering schemes and redacting sensitive information.
///
/// - Keeps only HTTP and HTTPS schemes (returns None for others)
/// - Removes credentials (userinfo)
/// - Drops query strings and fragments
pub fn sanitize_url(raw: &str) -> Option<String> {
    // Parse scheme
    let pos = raw.find("://")?;
    let (scheme, rest) = (&raw[..pos], &raw[pos + 3..]);

    // Filter to HTTP/HTTPS only
    if scheme != "http" && scheme != "https" {
        return None;
    }

    // Remove credentials (userinfo)
    let without_creds = if let Some(at_pos) = rest.find('@') {
        &rest[at_pos + 1..]
    } else {
        rest
    };

    // Remove query string and fragment
    let clean_path = without_creds
        .split('?')
        .next()
        .unwrap_or("")
        .split('#')
        .next()
        .unwrap_or("");

    // Build sanitized URL
    let sanitized = format!("{}://{}", scheme, clean_path);

    Some(sanitized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_extract_single_url() {
        let args = json!({"url": "https://example.com/path"});
        let urls = extract_requested_urls(&args);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "https://example.com/path");
    }

    #[test]
    fn test_extract_multiple_urls_regression() {
        // Regression test for multi-value pitfall: every URL must survive
        let args = json!({
            "urls": [
                "https://example.com/one",
                "https://example.com/two",
                "https://example.com/three"
            ]
        });
        let urls = extract_requested_urls(&args);
        assert_eq!(urls.len(), 3);
        assert!(urls.contains(&"https://example.com/one".to_string()));
        assert!(urls.contains(&"https://example.com/two".to_string()));
        assert!(urls.contains(&"https://example.com/three".to_string()));
    }

    #[test]
    fn test_filter_non_http_schemes() {
        // Regression test for scheme pitfall
        let args = json!({
            "url": "file:///etc/passwd",
            "secondary": "ftp://example.com/file.txt"
        });
        let urls = extract_requested_urls(&args);
        assert_eq!(urls.len(), 0);
    }

    #[test]
    fn test_redact_credentials() {
        // Regression test for secrets pitfall
        let args = json!({
            "url": "https://user:password@example.com/path"
        });
        let urls = extract_requested_urls(&args);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "https://example.com/path");
    }

    #[test]
    fn test_drop_query_and_fragment() {
        let args = json!({
            "url": "https://example.com/path?token=secret#section"
        });
        let urls = extract_requested_urls(&args);
        assert_eq!(urls.len(), 1);
        assert_eq!(urls[0], "https://example.com/path");
    }
}
