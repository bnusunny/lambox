//! The per-VM daemon token and the bootstrap envelope that carries only its hash
//! (`docs/design/SUPERVISOR-AND-HOOKS.md`, section 6).

use lambda_microvm_proto::{RunEnvelope, RunLimits};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};

/// A new random token: 32 bytes from the OS, as 64 lowercase hex characters.
pub fn generate() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes)
        .map_err(|e| Error::Invalid(format!("no randomness from the OS: {e}")))?;
    Ok(hex(&bytes))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Lowercase hex SHA-256 of the token, which is all the VM ever sees.
pub fn sha256_hex(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

/// The platform limits `runHookPayload` to 4096 bytes (measured, `PLATFORM-FINDINGS.md` T2).
pub const RUN_HOOK_PAYLOAD_MAX: usize = 4096;

/// The JSON string to pass as `runHookPayload`.
pub fn envelope(token: &str, app: Option<String>, exec_max: Option<u32>) -> Result<String> {
    let envelope = RunEnvelope {
        v: 1,
        token_sha256: sha256_hex(token),
        app,
        limits: exec_max.map(|n| RunLimits { exec_max: Some(n) }),
    };
    let text = serde_json::to_string(&envelope).map_err(|e| Error::Invalid(e.to_string()))?;
    if text.len() > RUN_HOOK_PAYLOAD_MAX {
        return Err(Error::Invalid(format!(
            "the run hook payload is {} bytes with the bootstrap envelope; the platform accepts {RUN_HOOK_PAYLOAD_MAX}",
            text.len()
        )));
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_64_hex_characters_and_differ() {
        let (a, b) = (generate().unwrap(), generate().unwrap());
        assert_eq!(a.len(), 64);
        assert!(
            a.bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        );
        assert_ne!(a, b);
    }

    #[test]
    fn the_envelope_holds_the_hash_and_never_the_token() {
        let token = "secret-token";
        let text = envelope(token, Some("tenant".into()), Some(4)).unwrap();
        assert!(!text.contains(token));
        let parsed: RunEnvelope = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed.token_sha256, sha256_hex(token));
        assert_eq!(parsed.app.as_deref(), Some("tenant"));
        assert_eq!(parsed.limits.and_then(|l| l.exec_max), Some(4));
    }

    #[test]
    fn an_oversized_app_payload_is_refused_before_the_api_call() {
        assert!(envelope("t", Some("x".repeat(4096)), None).is_err());
    }
}
