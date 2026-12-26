//! Conservative secret redaction applied to handoff documents before they are
//! written. Patterns use the `regex` crate, whose matching is linear in the
//! input, so hostile transcripts cannot trigger catastrophic backtracking.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

pub const REDACTED: &str = "[REDACTED]";
/// Token rules capture the character before the token (start of text or any
/// non-alphanumeric, `_` included, so `FOO_ghp_…` matches) and keep it.
const TOKEN_REDACTED: &str = "${1}[REDACTED]";

static SECRET_PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (
            r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----.*?-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----",
            REDACTED,
        ),
        (
            r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----.*",
            REDACTED,
        ),
        (r"(^|[^A-Za-z0-9])sk-ant-[A-Za-z0-9_-]{10,}", TOKEN_REDACTED),
        (r"(^|[^A-Za-z0-9])sk-[A-Za-z0-9_-]{20,}", TOKEN_REDACTED),
        (
            r"(^|[^A-Za-z0-9])gh[pousr]_[A-Za-z0-9]{36,}",
            TOKEN_REDACTED,
        ),
        (
            r"(^|[^A-Za-z0-9])github_pat_[A-Za-z0-9_]{22,}",
            TOKEN_REDACTED,
        ),
        (r"(^|[^A-Za-z0-9])AIza[0-9A-Za-z_-]{35}", TOKEN_REDACTED),
        (
            r"(^|[^A-Za-z0-9])xox[baprs]-[A-Za-z0-9-]{10,}",
            TOKEN_REDACTED,
        ),
        (
            r"(\b(?i:bearer)\s+)[A-Za-z0-9._~+/-]{16,}=*",
            TOKEN_REDACTED,
        ),
    ]
    .into_iter()
    .map(|(pattern, replacement)| {
        (
            Regex::new(pattern).expect("valid secret pattern"),
            replacement,
        )
    })
    .collect()
});

/// Replaces API keys, tokens, bearer credentials and PEM private keys with
/// [`REDACTED`], leaving every other byte untouched.
pub fn redact_secrets(text: &str) -> Cow<'_, str> {
    let mut redacted = Cow::Borrowed(text);
    for (pattern, replacement) in SECRET_PATTERNS.iter() {
        if let Cow::Owned(replaced) = pattern.replace_all(&redacted, *replacement) {
            redacted = Cow::Owned(replaced);
        }
    }
    redacted
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_every_supported_secret_pattern() {
        let secrets = [
            "sk-ant-api03-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789_-abcd",
            "sk-proj-AbCdEfGhIjKlMnOpQrStUvWx",
            "sk-AbCdEfGhIjKlMnOpQrStUvWx",
            "ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789",
            "gho_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789",
            "github_pat_11ABCDEFG0123456789_abcdefghijklmnopqrstuvwxyz",
            "AIzaSyA-abcdefghijklmnopqrstuvwxyz01234",
            "xoxb-123456789012-abcdefABCDEF",
            "xoxp-123456789012-abcdefABCDEF",
        ];
        for secret in secrets {
            let text = format!("export TOKEN={secret} # used by CI");
            let redacted = redact_secrets(&text);
            assert!(!redacted.contains(secret), "{secret} leaked: {redacted}");
            assert!(redacted.contains(REDACTED), "{redacted}");
            assert!(redacted.starts_with("export TOKEN=") && redacted.ends_with(" # used by CI"));
        }
    }

    #[test]
    fn masks_tokens_glued_to_identifiers_and_lowercase_bearer() {
        assert_eq!(
            redact_secrets("FOO_ghp_AbCdEfGhIjKlMnOpQrStUvWxYz0123456789 x"),
            "FOO_[REDACTED] x"
        );
        assert_eq!(
            redact_secrets("OPENAI_KEY_sk-AbCdEfGhIjKlMnOpQrStUvWx"),
            "OPENAI_KEY_[REDACTED]"
        );
        assert_eq!(
            redact_secrets("authorization: bearer abcdefghijklmnopqrstuvwxyz"),
            "authorization: bearer [REDACTED]"
        );
    }

    #[test]
    fn masks_bearer_token_but_keeps_header_name() {
        let text = "curl -H 'Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig' https://x";
        assert_eq!(
            redact_secrets(text),
            "curl -H 'Authorization: Bearer [REDACTED]' https://x"
        );
    }

    #[test]
    fn masks_whole_pem_private_key_block() {
        let text = "key:\n-----BEGIN RSA PRIVATE KEY-----\nMIIEow\nIBAAKC\n-----END RSA PRIVATE KEY-----\ndone";
        assert_eq!(redact_secrets(text), "key:\n[REDACTED]\ndone");
        let openssh =
            "-----BEGIN OPENSSH PRIVATE KEY-----\nb3Bl\n-----END OPENSSH PRIVATE KEY-----";
        assert_eq!(redact_secrets(openssh), REDACTED);
    }

    #[test]
    fn masks_unterminated_pem_block_through_end_of_text() {
        let text = "paste:\n-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC";
        assert_eq!(redact_secrets(text), "paste:\n[REDACTED]");
    }

    #[test]
    fn masks_pgp_private_key_block() {
        let pgp = "export:\n-----BEGIN PGP PRIVATE KEY BLOCK-----\nlQOY\n-----END PGP PRIVATE KEY BLOCK-----\nend";
        assert_eq!(redact_secrets(pgp), "export:\n[REDACTED]\nend");
        let unterminated = "export:\n-----BEGIN PGP PRIVATE KEY BLOCK-----\nlQOY";
        assert_eq!(redact_secrets(unterminated), "export:\n[REDACTED]");
    }

    #[test]
    fn leaves_normal_code_paths_and_prose_untouched() {
        let text = "fn task-runner() { let sk = 1; }\n/home/alice/disk-sk-utils/src/main.rs\n\
                    Use Bearer auth here.\nsk-short\nghp_short\n-----BEGIN PUBLIC KEY-----\nMIIB\n-----END PUBLIC KEY-----";
        assert_eq!(redact_secrets(text), text);
    }
}
