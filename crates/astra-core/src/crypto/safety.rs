use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Exact 32-emoji palette matching `e2ee.ts`, `AstraE2EECrypto.kt`, and `AstraV12Services.swift`.
pub const SAFETY_EMOJI_PALETTE: [&str; 32] = [
    "🔒", "🔑", "🛡️", "⚡", "🌌", "💎", "🔥", "🦊", "🐉", "👑", "🚀", "🌙", "⭐", "🍀", "🎯", "🎲",
    "🧭", "🔮", "🧬", "🛰️", "🌊", "🏔️", "🌸", "🍎", "🎧", "🎮", "🏆", "⚓", "🦋", "🐳", "🦄", "☀️",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SafetyFingerprint {
    pub emojis: Vec<String>,
    pub groups: Vec<String>,
    pub formatted_digits: String,
}

/// Computes the deterministic Safety Number (`SHA256("AstraNexus-Safety-v1|p1|p2")`)
/// with 100% parity across Desktop, Android, and Apple clients.
pub fn compute_safety_fingerprint(
    uid_a: &str,
    pub_a: &str,
    uid_b: &str,
    pub_b: &str,
) -> SafetyFingerprint {
    let clean_uid_a = uid_a.trim();
    let clean_pub_a = pub_a.trim();
    let clean_uid_b = uid_b.trim();
    let clean_pub_b = pub_b.trim();

    let (u1, p1, u2, p2) = if clean_uid_a < clean_uid_b {
        (clean_uid_a, clean_pub_a, clean_uid_b, clean_pub_b)
    } else {
        (clean_uid_b, clean_pub_b, clean_uid_a, clean_pub_a)
    };

    let payload = format!("AstraNexus-Safety-v1|{u1}:{p1}|{u2}:{p2}");
    let digest = Sha256::digest(payload.as_bytes());

    let emojis: Vec<String> = (0..6)
        .map(|i| SAFETY_EMOJI_PALETTE[(digest[i] as usize) % 32].to_string())
        .collect();

    let groups: Vec<String> = (0..6)
        .map(|i| {
            let val = (((digest[i * 2] as u16) << 8) | (digest[i * 2 + 1] as u16)) % 10_000;
            format!("{val:04}")
        })
        .collect();

    let formatted_digits = format!(
        "{} {} {} • {} {} {}",
        groups[0], groups[1], groups[2], groups[3], groups[4], groups[5]
    );

    SafetyFingerprint {
        emojis,
        groups,
        formatted_digits,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_cryptokit_safety_number_vector_and_is_symmetric() {
        let alice_pub = "BEjspGrC3oL5/+uCseAdiXUd1xGojHshYotZ5GHWkAU+TnRlXMtkfVXjsIno3GSAOTw0/+4OALVV+HgauWK4XnQ=";
        let bob_pub = "BJT2qsPt7AOEJa6up1gdIVyeVzEX7vw7QN/SMpTXMlYkFT1FixxUeoVTl1Kx8ZXBCqrBviCthUN7tPFqzutY2nM=";

        let fp_ab = compute_safety_fingerprint("usr_100_alice", alice_pub, "usr_200_bob", bob_pub);
        let fp_ba = compute_safety_fingerprint("usr_200_bob", bob_pub, "usr_100_alice", alice_pub);

        assert_eq!(fp_ab, fp_ba);
        assert_eq!(fp_ab.emojis, vec!["🦊", "🎲", "⚓", "🎧", "🌸", "🦊"]);
        assert_eq!(fp_ab.formatted_digits, "1967 5160 8439 • 2437 8280 3771");
    }
}
