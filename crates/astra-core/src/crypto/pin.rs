use pbkdf2::pbkdf2_hmac;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use subtle::ConstantTimeEq;

use crate::crypto::e2ee::{decode_base64_lenient, encode_base64};
use crate::error::{CoreError, CoreResult};

pub const PIN_PBKDF2_ITERATIONS: u32 = 100_000;
const PIN_MIN_ITERATIONS: u32 = 10_000;
const PIN_DOMAIN_PREFIX: &str = "AstraPinLock:";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PinHashRecord {
    pub salt_b64: String,
    pub hash_b64: String,
    pub iterations: u32,
}

/// Derives the 32-byte PBKDF2-HMAC-SHA256 hash (`AstraPinLock:<pin>`) matching `pinLock.ts`.
pub fn derive_pin_hash_b64(pin: &str, salt: &[u8], iterations: u32) -> CoreResult<String> {
    let clean = pin.trim();
    if clean.len() != 4 || !clean.bytes().all(|b| b.is_ascii_digit()) {
        return Err(CoreError::InvalidArgument(
            "PIN must be exactly 4 ASCII digits".into(),
        ));
    }
    let effective_iters = iterations.max(PIN_MIN_ITERATIONS);
    let password = format!("{PIN_DOMAIN_PREFIX}{clean}");
    let mut derived = [0u8; 32];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), salt, effective_iters, &mut derived);
    Ok(encode_base64(&derived))
}

/// Creates a new salted PBKDF2-HMAC-SHA256 PIN record (16-byte CSPRNG salt, 100,000 iterations).
pub fn create_pin_record(pin: &str) -> CoreResult<PinHashRecord> {
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|e| CoreError::Crypto(e.to_string()))?;
    let hash_b64 = derive_pin_hash_b64(pin, &salt, PIN_PBKDF2_ITERATIONS)?;
    Ok(PinHashRecord {
        salt_b64: encode_base64(&salt),
        hash_b64,
        iterations: PIN_PBKDF2_ITERATIONS,
    })
}

/// Verifies a 4-digit PIN in constant time (`subtle::ConstantTimeEq`).
pub fn verify_pin_record(pin: &str, record: &PinHashRecord) -> bool {
    let Ok(salt) = decode_base64_lenient(&record.salt_b64) else {
        return false;
    };
    let Ok(expected) = decode_base64_lenient(&record.hash_b64) else {
        return false;
    };
    let Ok(computed_b64) = derive_pin_hash_b64(pin, &salt, record.iterations) else {
        return false;
    };
    let Ok(computed) = decode_base64_lenient(&computed_b64) else {
        return false;
    };
    if computed.len() != expected.len() {
        return false;
    }
    bool::from(computed.as_slice().ct_eq(expected.as_slice()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_python_webcrypto_pbkdf2_vector() {
        let record = PinHashRecord {
            salt_b64: "ABEiM0RVZneImaq7zN3u/w==".into(),
            hash_b64: "RB/i7bEPX5FFi1oAi8+ho21GHP5Pl01gbTUVZi5whLw=".into(),
            iterations: PIN_PBKDF2_ITERATIONS,
        };
        assert!(verify_pin_record("4291", &record));
        assert!(!verify_pin_record("4292", &record));
        assert!(!verify_pin_record("abcd", &record));
    }

    #[test]
    fn create_and_verify_roundtrip() {
        let rec = create_pin_record("0719").expect("create pin");
        assert!(verify_pin_record("0719", &rec));
        assert!(!verify_pin_record("0000", &rec));
    }
}
