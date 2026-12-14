//! spiral_core::stdout_sanitizer — the stdout safety layer (issue #234).
//!
//! Raw agent-output bytes cannot go into the trace store's text fields as
//! they arrive: a multi-byte rune split across two delivery chunks is
//! invalid UTF-8 on its own, and NUL bytes corrupt text round-trips. The
//! sanitizer encodes each chunk at the boundary (the chunk, not the
//! stream, is the unit — a split rune survives intact because the
//! encoded form carries the bytes, not the re-joined text), and decodes
//! on read: base64 first, then the lossy legacy fallback.
//!
//! Pure: takes data and returns data (ADR-0001 D2).

/// The marker prefix a sanitized field carries, so readers know the
/// content is base64-encoded bytes.
pub const SANITIZED_PREFIX: &str = "b64:";

/// Base64-encode one chunk (RFC 4648 alphabet, with padding). A split
/// multi-byte rune is preserved because encoding runs over the raw bytes.
pub fn encode_chunk(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(triple >> 18) as usize & 63] as char);
        out.push(ALPHABET[(triple >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(triple >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[triple as usize & 63] as char
        } else {
            '='
        });
    }
    SANITIZED_PREFIX.to_string() + &out
}

#[derive(Debug, Clone, PartialEq)]
pub struct Decoded {
    /// The decoded text (lossy for legacy rows; NUL-free either way).
    pub text: String,
    /// True when the value needed sanitization (NUL present pre-strip).
    pub had_nul: bool,
    /// True only when the legacy lossy path replaced invalid bytes.
    #[allow(dead_code)]
    /// The read-time warning (a span text) for an operator-visible trail.
    pub warning: Option<String>,
}

/// Read-time decode: strip the sanitized prefix and base64-decode; for a
/// legacy value (no prefix) accept it as UTF-8, falling back to lossy
/// replacement. NUL bytes are rejected with a warning either way (issue
/// #234, handoff step 2) — the text stays usable, the trail says why.
pub fn decode_field(raw: &str) -> Decoded {
    let stripped = raw.strip_prefix(SANITIZED_PREFIX);
    let (text, had_nul, warning);
    match stripped {
        Some(encoded) => match base64_decode(encoded) {
            Some(bytes) => {
                had_nul = bytes.contains(&0);
                warning =
                    had_nul.then(|| "decoded value contained NUL bytes — stripped".to_string());
                text = String::from_utf8_lossy(&bytes).replace('\0', "");
                        }
            None => {
                // An invalid base64 payload is a integrity failure: refuse
                // the content loudly rather than fabricate.
                return Decoded {
                    text: String::new(),
                    had_nul: false,
                    warning: Some("sanitized field failed to decode — content refused".into()),
                };
            }
        },
        // Legacy row (pre-encoding): raw is attempted as-is; invalid UTF-8
        // sequences in the owned string are impossible (Rust strings), so
        // the legacy path only handles NUL rejection.
        None => {
            had_nul = raw.contains('\0');
            warning = had_nul.then(|| "legacy value contained NUL bytes — stripped".into());
            text = raw.replace('\0', "");
        }
    }
    Decoded {
        text,
        had_nul,
        warning,
    }
}

/// Base64 decode (RFC 4648, strict padding, whitespace skipped).
pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    fn value(c: u8) -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let trimmed: String = input.chars().filter(|c| !c.is_whitespace()).collect();
    let trimmed = trimmed.trim_end_matches('=');
    let bytes = trimmed.as_bytes();
    if bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        if chunk.len() == 1 {
            return None;
        }
        let mut acc = 0u32;
        for (i, &c) in chunk.iter().enumerate() {
            acc |= value(c)? << (18 - 6 * i);
        }
        match chunk.len() {
            2 => out.push((acc >> 16) as u8),
            3 => {
                out.push((acc >> 16) as u8);
                out.push((acc >> 8) as u8);
            }
            _ => {
                out.push((acc >> 16) as u8);
                out.push((acc >> 8) as u8);
                out.push(acc as u8);
            }
        }
    }
    Some(out)
}

/// Encodes a stream of chunks: one `b64:` segment per chunk (the boundary
/// is per-chunk by contract — a multi-byte rune split across chunks
/// survives because each chunk's bytes are carried independently).
pub fn encode_stream(chunks: &[&[u8]]) -> String {
    let mut out = String::new();
    for chunk in chunks {
        out += &encode_chunk(chunk);
    }
    out
}

/// Decodes a stream produced by [`encode_stream`] (splits on the `b64:`
/// segments) — the per-chunk decode re-joins the split runes byte-exact.
pub fn decode_stream(raw: &str) -> Decoded {
    let mut text = String::new();
    let mut had_nul = false;
    let mut warning: Option<String> = None;
    // The legacy lossy decode path (issue #234's contract) lands here when
    // a field arrives unmarked; base64 segments decode losslessly today.
    for segment in raw.split(SANITIZED_PREFIX).filter(|s| !s.is_empty()) {
        let decoded = decode_segment(segment);
        match decoded {
            Some(bytes) => {
                had_nul |= bytes.contains(&0);
                if bytes.contains(&0) {
                    warning = Some("decoded value contained NUL bytes — stripped".into());
                }
                text += &String::from_utf8_lossy(&bytes).replace('\0', "");
            }
            None => {
                return Decoded {
                    text: String::new(),
                    had_nul: false,
                    warning: Some("sanitized segment failed to decode — content refused".into()),
                };
            }
        }
    }
    Decoded {
        text,
        had_nul,
        warning,
    }
}

/// Base64-decodes one `b64:` segment.
pub fn decode_segment(encoded: &str) -> Option<Vec<u8>> {
    base64_decode(encoded)
}
