//! Standard Webhooks signing (Bifrost `framework/webhooks/signer.go`).
//!
//! The signature is `v1,<base64(HMAC-SHA256(key, "{id}.{ts}.{body}"))>` where
//! the key is the base64 payload of a `whsec_…` secret (24–64 bytes).

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

const SECRET_PREFIX: &str = "whsec_";

/// A fresh signing secret: `whsec_` + base64 of 32 random bytes (two v4
/// UUIDs from the OS RNG: 244 random bits).
pub fn generate_secret() -> String {
    let mut key = [0u8; 32];
    key[..16].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    key[16..].copy_from_slice(uuid::Uuid::new_v4().as_bytes());
    format!("{SECRET_PREFIX}{}", STANDARD.encode(key))
}

fn decode_secret(secret: &str) -> Result<Vec<u8>, String> {
    if secret.is_empty() {
        return Err("webhook signing secret is empty".into());
    }
    let encoded = secret.strip_prefix(SECRET_PREFIX).unwrap_or(secret);
    let key = STANDARD
        .decode(encoded)
        .map_err(|e| format!("invalid webhook signing secret: {e}"))?;
    if !(24..=64).contains(&key.len()) {
        return Err(format!(
            "webhook signing secret must decode to 24-64 bytes, got {}",
            key.len()
        ));
    }
    Ok(key)
}

/// Whether a caller-supplied secret (config.json) can sign deliveries.
pub fn validate_secret(secret: &str) -> Result<(), String> {
    decode_secret(secret).map(|_| ())
}

/// Sign one delivery: `v1,<base64>`.
pub fn sign(secret: &str, webhook_id: &str, timestamp: i64, body: &[u8]) -> Result<String, String> {
    let key = decode_secret(secret)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(&key).map_err(|e| e.to_string())?;
    mac.update(format!("{webhook_id}.{timestamp}.").as_bytes());
    mac.update(body);
    Ok(format!(
        "v1,{}",
        STANDARD.encode(mac.finalize().into_bytes())
    ))
}

/// Verify a `webhook-signature` header (space-separated candidates) the way a
/// receiver should. Constant-time compare of each candidate.
pub fn verify(secret: &str, webhook_id: &str, timestamp: i64, body: &[u8], header: &str) -> bool {
    let Ok(expected) = sign(secret, webhook_id, timestamp, body) else {
        return false;
    };
    header.split(' ').any(|c| {
        c.len() == expected.len()
            && c.bytes()
                .zip(expected.bytes())
                .fold(0u8, |acc, (a, b)| acc | (a ^ b))
                == 0
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_vector() {
        // Same vector Bifrost (and the Standard Webhooks spec) pins.
        let sig = sign(
            "whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw",
            "msg_p5jXN8AQM9LWM0D4loKWxJek",
            1614265330,
            br#"{"test": 2432232314}"#,
        )
        .unwrap();
        assert_eq!(sig, "v1,g0hM9SsE+OTPJTGt/tmIKtSyZlE3uFJELVlNIOLJ1OE=");
    }

    #[test]
    fn prefix_optional_and_key_bounds() {
        let a = sign("whsec_MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw", "wh-1", 1, b"{}").unwrap();
        let b = sign("MfKQ9r8GKYqrTwjUPD8ILPZIo2LaLaSw", "wh-1", 1, b"{}").unwrap();
        assert_eq!(a, b);
        assert!(sign("whsec_", "wh-1", 1, b"{}").is_err());
        assert!(sign("whsec_not-base64!!!", "wh-1", 1, b"{}").is_err());
        assert!(
            sign(
                &format!("whsec_{}", STANDARD.encode([0u8; 23])),
                "w",
                1,
                b""
            )
            .is_err()
        );
        assert!(
            sign(
                &format!("whsec_{}", STANDARD.encode([0u8; 65])),
                "w",
                1,
                b""
            )
            .is_err()
        );
        assert!(
            sign(
                &format!("whsec_{}", STANDARD.encode([0u8; 24])),
                "w",
                1,
                b""
            )
            .is_ok()
        );
    }

    #[test]
    fn generated_secret_signs_and_verifies() {
        let s = generate_secret();
        assert!(s.starts_with("whsec_"));
        assert_eq!(s.len(), "whsec_".len() + 44);
        let sig = sign(&s, "id", 42, b"body").unwrap();
        assert!(verify(&s, "id", 42, b"body", &format!("v1,other {sig}")));
        assert!(!verify(&s, "id", 43, b"body", &sig));
    }
}
