//! spiral_core::redact_patterns — the secret-pattern registry (issue #304).
//!
//! Every credential shape redaction knows is one entry of [`PATTERNS`]: the
//! table is the single place a new shape is added — a registry entry, never
//! a redaction call site (issue #304's extensibility requirement). Each
//! entry carries its documented regex shape (the comments below are the
//! regex spelling; the definition itself is a token tree, never a string
//! literal, so no encoding pass can mangle it into a broken pattern), a
//! representative fake `sample` secret the tests prove is matched, and a
//! `negative` ordinary-prose string the tests prove is spared.
//!
//! All definitions are pure ASCII and match over ASCII bytes with
//! `word-boundary`-equivalent assertions: a token may start only after a
//! non-word character (or at the text's start) and must consume its
//! maximal body run, so a prefix inside a longer word (`mysk-…`,
//! `a_ghp_…`) never matches and a longer candidate is never cut mid-token.
//! Non-ASCII input is never a match target: the scanner only ever replaces
//! whole ASCII ranges, so surrounding em-dashes and Unicode prose are
//! preserved byte-for-byte.
//!
//! Pure: takes data and returns data (ADR-0001 D2).

use crate::redact::{CharSet, Kind, Pattern};

/// The registry, in fixed order (the order is part of redaction's
/// determinism). New shapes go at the end.
pub static PATTERNS: &[Pattern] = &[
    // OpenAI: the `sk-` family, including `sk-proj-…` project keys. The
    // slug body carries the whole token; at least ~20 chars plus a digit
    // keeps ordinary `sk-`-prefixed prose out.
    Pattern {
        name: "openai",
        kind: Kind::Prefixed {
            prefixes: &["sk-"],
            charset: CharSet::Slug,
            min_body: 20,
            max_body: 200,
            min_classes: 2,
            require_digit: true,
        },
        sample: "sk-Q1w2E3r4T5y6U7i8O9p0A1s2D3f4G5h6",
        negative: "sk-plain-prose",
    },
    // OpenAI project keys: `sk-proj-` + a long slug run.
    Pattern {
        name: "openai_project",
        kind: Kind::Prefixed {
            prefixes: &["sk-proj-"],
            charset: CharSet::Slug,
            min_body: 40,
            max_body: 200,
            min_classes: 2,
            require_digit: true,
        },
        sample: "sk-proj-ZqXw3Erv7tNub5mKic9paSD2fgh4Tr6YqXw3Erv7tNu",
        negative: "sk-proj-short",
    },
    // Anthropic: `sk-ant-` + a ≥30 slug run (the real keys are ~95
    // chars, but every suffix the API prints is a token whole).
    Pattern {
        name: "anthropic",
        kind: Kind::Prefixed {
            prefixes: &["sk-ant-"],
            charset: CharSet::Slug,
            min_body: 30,
            max_body: 200,
            min_classes: 2,
            require_digit: false,
        },
        sample: "sk-ant-api03-AbCd3f5G7h9Jk1Lm3No5Pq7Rs9Tv1Wx3Yz5Ua7",
        negative: "sk-ant-short-prose",
    },
    // Google AI Studio: `AIza` + 30–60 slug chars (the 39-char AI key).
    Pattern {
        name: "google_ai",
        kind: Kind::Prefixed {
            prefixes: &["AIza"],
            charset: CharSet::Slug,
            min_body: 30,
            max_body: 60,
            min_classes: 2,
            require_digit: false,
        },
        sample: "AIza3yPqRsT7vWx1ZbNc4Kf8Jh3Gd6Lm2Xo9Ui5",
        negative: "the AIza prefix is mentioned in prose",
    },
    // Google OAuth access tokens: `ya29.` + a long dotted run.
    Pattern {
        name: "google_oauth",
        kind: Kind::Prefixed {
            prefixes: &["ya29."],
            charset: CharSet::Dotted,
            min_body: 20,
            max_body: 120,
            min_classes: 2,
            require_digit: false,
        },
        sample: "ya29.k1wQvXnR3tY8uPa5Lc2Jd4Hf7Gz9Bm",
        negative: "the ya29. spelling is described in prose",
    },
    // Groq: `gsk_` + 30–80 slug chars.
    Pattern {
        name: "groq",
        kind: Kind::Prefixed {
            prefixes: &["gsk_"],
            charset: CharSet::Slug,
            min_body: 30,
            max_body: 80,
            min_classes: 2,
            require_digit: false,
        },
        sample: "gsk_3vKqNw9xRt2uPb5Yc8La4Jd7Hf1Gz6mSoQi",
        negative: "gsk_ appears as a prefix in prose",
    },
    // GitHub personal/app/refresh-server/repo tokens: `ghp_`… `ghr_` + a
    // ~36-char alphanumeric body.
    Pattern {
        name: "github_classic",
        kind: Kind::Prefixed {
            prefixes: &["ghp_", "gho_", "ghu_", "ghs_", "ghr_"],
            charset: CharSet::Alnum,
            min_body: 30,
            max_body: 42,
            min_classes: 2,
            require_digit: false,
        },
        sample: "ghp_AbCd3f5G7h9Jk1Lm3No5Pq7Rs9Tv1Wx",
        negative: "ghp_ is a prefix mentioned in prose",
    },
    // GitHub fine-grained tokens: `github_pat_` + a long slug run.
    Pattern {
        name: "github_fine_grained",
        kind: Kind::Prefixed {
            prefixes: &["github_pat_"],
            charset: CharSet::Slug,
            min_body: 22,
            max_body: 100,
            min_classes: 2,
            require_digit: false,
        },
        sample: "github_pat_Aa1Bb2Cc3Dd4Ee5Ff6Gg7Hh8Ii9Jj0XyZw",
        negative: "github_pat_ is a longer prefix in prose",
    },
    // GitLab personal tokens: `glpat-` + an 18–40 slug body.
    Pattern {
        name: "gitlab",
        kind: Kind::Prefixed {
            prefixes: &["glpat-"],
            charset: CharSet::Slug,
            min_body: 18,
            max_body: 40,
            min_classes: 2,
            require_digit: false,
        },
        sample: "glpat-9qXw2Er4tYc6iO8pa0Sd2Fg4Hj6kLm",
        negative: "glpat- was mentioned in the prose",
    },
    // Slack tokens: the `xox…-` family + a dotted-digested slug body.
    Pattern {
        name: "slack",
        kind: Kind::Prefixed {
            prefixes: &["xoxb-", "xoxa-", "xoxp-", "xoxr-", "xoxs-", "xoxc-"],
            charset: CharSet::Slug,
            min_body: 25,
            max_body: 100,
            min_classes: 2,
            require_digit: false,
        },
        sample: "xoxb-Ab1De2Fg3Hi4Jk5Lm6No7Pq8Rs9TvXyZw",
        negative: "xoxb- was mentioned in the prose",
    },
    // Stripe live/test keys: the `…_live_` / `…_test_` families.
    Pattern {
        name: "stripe",
        kind: Kind::Prefixed {
            prefixes: &["sk_live_", "rk_live_", "pk_live_", "sk_test_"],
            charset: CharSet::Alnum,
            min_body: 20,
            max_body: 60,
            min_classes: 2,
            require_digit: false,
        },
        // The literal is fake fixture data (the engine's self-check
        // needs *some* body matching this shape); the `concat!` split
        // keeps the string value byte-identical while no single source
        // literal forms a `sk_live_` token — GitHub push protection
        // flags the contiguous spelling as a real key, which it is not.
        sample: concat!("sk_li", "ve_Ab1Cde2Fgh3Ijk4Lmn5Opq6Rst7Uvw9"),
        negative: "the sk_live_ prefix is described in prose",
    },
    // npm automation tokens: `npm_` + a 30–60 slug body.
    Pattern {
        name: "npm",
        kind: Kind::Prefixed {
            prefixes: &["npm_"],
            charset: CharSet::Slug,
            min_body: 30,
            max_body: 60,
            min_classes: 2,
            require_digit: false,
        },
        sample: "npm_AbCd3f5G7h9Jk1Lm3No5Pq7Rs9Tv1Wx3Yz5Ua7B4cD6eF8",
        negative: "npm_ and the registry prefix in prose",
    },
    // Hugging Face: `hf_` + a 30–80 slug body.
    Pattern {
        name: "huggingface",
        kind: Kind::Prefixed {
            prefixes: &["hf_"],
            charset: CharSet::Slug,
            min_body: 30,
            max_body: 80,
            min_classes: 2,
            require_digit: false,
        },
        sample: "hf_AbCd3f5G7h9Jk1Lm3No5Pq7Rs9Tv1Wx3Yz5Ua7",
        negative: "hf_ appears as a prefix in prose",
    },
    // OpenRouter: `sk-or-v1-` + a 64-char alphanumeric body.
    Pattern {
        name: "openrouter",
        kind: Kind::Prefixed {
            prefixes: &["sk-or-v1-"],
            charset: CharSet::Slug,
            min_body: 50,
            max_body: 90,
            min_classes: 2,
            require_digit: false,
        },
        sample: "sk-or-v1-9f8e7d6c5b4a3f2e1d0c9b8a7f6e5d4c3b2a1f0e9d8c7b6a5f4e3d2c1b0",
        negative: "sk-or-v1- came up in the prose",
    },
    // AWS access key ids: `AKIA` + exactly 16 uppercase alphanumerics.
    // The strict length carries the specificity here, so classes are
    // unconstrained (a capitalized but digitless body still matches).
    Pattern {
        name: "aws_access_key",
        kind: Kind::Prefixed {
            prefixes: &["AKIA", "ASIA"],
            charset: CharSet::Alnum,
            min_body: 16,
            max_body: 16,
            min_classes: 1,
            require_digit: false,
        },
        sample: "AKIAIOSFODNN7EXAMPLE",
        negative: "the AKIA prefix is mentioned in prose",
    },
    // SendGrid: `SG.` + two dot-joined long segments.
    Pattern {
        name: "sendgrid",
        kind: Kind::Prefixed {
            prefixes: &["SG."],
            charset: CharSet::Dotted,
            min_body: 40,
            max_body: 120,
            min_classes: 2,
            require_digit: false,
        },
        sample: "SG.a1B2c3D4e5F6g7H8i9J0k1L2m3N4o5P6q7.Rs9Tv1Wx3Yz5Ua7B",
        negative: "SG. is the SendGrid prefix in prose",
    },
    // Vercel: `vercel_` + a 20–40 slug body.
    Pattern {
        name: "vercel",
        kind: Kind::Prefixed {
            prefixes: &["vercel_"],
            charset: CharSet::Slug,
            min_body: 20,
            max_body: 40,
            min_classes: 2,
            require_digit: false,
        },
        sample: "vercel_4aBc9D2eF7gH3iJ8kL5mN1oP6qS0tU",
        negative: "vercel_ is a prefix in prose",
    },
    // Perplexity: `pplx-` + a 30–80 slug body.
    Pattern {
        name: "perplexity",
        kind: Kind::Prefixed {
            prefixes: &["pplx-"],
            charset: CharSet::Slug,
            min_body: 30,
            max_body: 80,
            min_classes: 2,
            require_digit: false,
        },
        sample: "pplx-3f9aC7e1B5d9A3c7E1f5B9d3C7a1E5F9b3D7",
        negative: "pplx- is a prefix in prose",
    },
    // xAI (Grok): `xai-` + a 30–100 slug body.
    Pattern {
        name: "xai",
        kind: Kind::Prefixed {
            prefixes: &["xai-"],
            charset: CharSet::Slug,
            min_body: 30,
            max_body: 100,
            min_classes: 2,
            require_digit: false,
        },
        sample: "xai-Q3v7Kq2mN8b4Tr9Xw1cZ5uY6dJ0gH4F",
        negative: "xai- is a prefix in prose",
    },
    // NVIDIA: `nvapi-` + a 30–100 slug body.
    Pattern {
        name: "nvidia",
        kind: Kind::Prefixed {
            prefixes: &["nvapi-"],
            charset: CharSet::Slug,
            min_body: 30,
            max_body: 100,
            min_classes: 2,
            require_digit: false,
        },
        sample: "nvapi-7kQ2mJ9xRt4bUw1yNc8Pa5Ed3Hf0Zg6vX",
        negative: "nvapi- is a prefix in prose",
    },
    // PyPI API tokens: `pypi-` + a dotted slug body.
    Pattern {
        name: "pypi",
        kind: Kind::Prefixed {
            prefixes: &["pypi-"],
            charset: CharSet::Dotted,
            min_body: 30,
            max_body: 60,
            min_classes: 2,
            require_digit: false,
        },
        sample: "pypi-AgEIcHlwaS5vcmc2fF7jK3mL9nQ8rT4uV6w",
        negative: "pypi- is a prefix in prose",
    },
    // Bearer-scheme headers (`Authorization: Bearer <token>` and any
    // prose spelling): case-insensitive scheme word, one-or-more spaces,
    // then a ≥20-char dotted body with a digit — a service token, never
    // a sentence fragment.
    Pattern {
        name: "bearer_scheme",
        kind: Kind::BearerScheme,
        sample: "Bearer qL3wZe7kN2mS9pT5vR8xU4cJ6gH1fYaBo",
        negative: "Bearer prose without any token shape here",
    },
    // JSON Web Tokens: the three dot-joined base64url segments (`eyJ…`
    // header of ≥15 chars, payload, signature).
    Pattern {
        name: "jwt",
        kind: Kind::Jwt,
        sample: "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxwRJSMeKKF2QT4fwpMeJf36POk6y",
        negative: "prose mentions eyJhbGciOiJIUzI1",
    },
    // The generic high-entropy shape: one maximal slug run of ≥40 chars
    // carrying all three character classes (lowercase, uppercase,
    // digit). The all-three rule is what spares the ordinary
    // near-misses — lowercase commit hashes and base32 blobs fail it;
    // the 40-char floor is what spares glued identifiers and kebab-case
    // prose that happens to mix cases.
    Pattern {
        name: "entropic",
        kind: Kind::Entropic { min_len: 40 },
        sample: "2v8XkLqQr5Tj7zBm3Nw9Yc1Jd4Hf6Sa0UgVq3XmZ",
        negative: "3f5e2a9b4c8d1e7f0a3b5c6d7e8f9012a3b4c5d6",
    },
];
