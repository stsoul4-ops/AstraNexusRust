use std::collections::{HashMap, HashSet};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use hkdf::Hkdf;
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey};
use p256::{PublicKey, SecretKey};
use sha2::Sha256;

use crate::crypto::attachments::parse_payload_with_meta;
use crate::error::{CoreError, CoreResult};
use crate::models::{
    E2eeDeviceEnvelope, E2eeEnvelope, NexusAttachment, NexusMessage, canonicalize_channel_id,
};

pub const E2EE_ALG: &str = "P256-AES256GCM";
pub const E2EE_HKDF_SALT: &[u8] = b"AstraNexus-E2EE-v1";

/// Decodes standard or URL-safe Base64 (with or without `=` padding) — mirrors `base64ToBytes` in `e2ee.ts`.
pub fn decode_base64_lenient(raw: &str) -> CoreResult<Vec<u8>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::InvalidBase64("empty base64 payload".into()));
    }
    let mut normalized = trimmed.replace('-', "+").replace('_', "/");
    let rem = normalized.len() % 4;
    if rem != 0 {
        normalized.extend(std::iter::repeat_n('=', 4 - rem));
    }
    BASE64
        .decode(normalized.as_bytes())
        .map_err(|e| CoreError::InvalidBase64(e.to_string()))
}

pub fn encode_base64(bytes: &[u8]) -> String {
    BASE64.encode(bytes)
}

/// NIST P-256 identity keypair (wire-compatible with WebCrypto `e2ee.ts`, Android JCA, Apple CryptoKit).
#[derive(Clone)]
pub struct E2eeIdentity {
    secret: SecretKey,
    public_raw_b64: String,
}

impl std::fmt::Debug for E2eeIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("E2eeIdentity")
            .field("public_raw_b64", &self.public_raw_b64)
            .finish_non_exhaustive()
    }
}

impl E2eeIdentity {
    /// Generates a fresh random NIST P-256 keypair using OS CSPRNG (`getrandom`).
    pub fn generate() -> CoreResult<Self> {
        let mut scalar = [0u8; 32];
        for _ in 0..8 {
            getrandom::fill(&mut scalar).map_err(|e| CoreError::Crypto(e.to_string()))?;
            if let Ok(secret) = SecretKey::from_slice(&scalar) {
                return Ok(Self::from_secret_key(secret));
            }
        }
        Err(CoreError::Crypto(
            "failed to generate valid P-256 scalar".into(),
        ))
    }

    /// Reconstructs an identity from a raw 32-byte big-endian P-256 scalar (`d`).
    pub fn from_raw_private_bytes(raw: &[u8]) -> CoreResult<Self> {
        let secret = SecretKey::from_slice(raw)
            .map_err(|e| CoreError::Crypto(format!("invalid P-256 private scalar: {e}")))?;
        Ok(Self::from_secret_key(secret))
    }

    /// Reconstructs an identity from DER-encoded PKCS#8 PrivateKeyInfo (used by Android JCA & WebCrypto).
    pub fn from_pkcs8_der(der: &[u8]) -> CoreResult<Self> {
        let secret = SecretKey::from_pkcs8_der(der)
            .map_err(|e| CoreError::Crypto(format!("invalid PKCS#8 P-256 private key: {e}")))?;
        Ok(Self::from_secret_key(secret))
    }

    /// Reconstructs an identity from Base64-encoded PKCS#8 DER.
    pub fn from_pkcs8_base64(raw_b64: &str) -> CoreResult<Self> {
        let der = decode_base64_lenient(raw_b64)?;
        Self::from_pkcs8_der(&der)
    }

    /// Exports DER-encoded PKCS#8 PrivateKeyInfo (backward-compatible with existing Android Keystore slots).
    pub fn to_pkcs8_der(&self) -> CoreResult<Vec<u8>> {
        let doc = self
            .secret
            .to_pkcs8_der()
            .map_err(|e| CoreError::Crypto(format!("PKCS#8 encode failed: {e}")))?;
        Ok(doc.as_bytes().to_vec())
    }

    /// Exports standard Base64-encoded PKCS#8 DER.
    pub fn to_pkcs8_base64(&self) -> CoreResult<String> {
        Ok(encode_base64(&self.to_pkcs8_der()?))
    }

    fn from_secret_key(secret: SecretKey) -> Self {
        let public = secret.public_key();
        let point = public.to_sec1_point(false);
        let raw_bytes = point.as_bytes();
        debug_assert_eq!(raw_bytes.len(), 65);
        debug_assert_eq!(raw_bytes[0], 0x04);
        let public_raw_b64 = encode_base64(raw_bytes);
        Self {
            secret,
            public_raw_b64,
        }
    }

    /// Exports the raw 32-byte big-endian private scalar (for storage inside OS Keychain / DPAPI / Android Keystore).
    pub fn to_raw_private_bytes(&self) -> [u8; 32] {
        let bytes = self.secret.to_bytes();
        let mut out = [0u8; 32];
        out.copy_from_slice(&bytes);
        out
    }

    /// Returns the 65-byte uncompressed SEC1 (`0x04 || X || Y`) public key in standard Base64.
    pub fn public_key_base64(&self) -> &str {
        &self.public_raw_b64
    }

    /// Derives the 32-byte AES-256-GCM symmetric key via:
    /// `HKDF-SHA256(ikm = ECDH(my_priv, peer_pub), salt = "AstraNexus-E2EE-v1", info = canon_dm_channel_id)`.
    pub fn derive_aes256_key(
        &self,
        peer_pub_raw_b64: &str,
        canon_dm_channel_id: &str,
    ) -> CoreResult<[u8; 32]> {
        let peer_pub = parse_p256_public_key(peer_pub_raw_b64)?;
        let shared =
            p256::ecdh::diffie_hellman(self.secret.to_nonzero_scalar(), peer_pub.as_affine());
        let hk = Hkdf::<Sha256>::new(Some(E2EE_HKDF_SALT), shared.raw_secret_bytes().as_slice());
        let mut okm = [0u8; 32];
        hk.expand(canon_dm_channel_id.as_bytes(), &mut okm)
            .map_err(|e| CoreError::Crypto(format!("HKDF-SHA256 expand failed: {e}")))?;
        Ok(okm)
    }

    /// Encrypts a DM plaintext into a multi-device `E2eeEnvelope` 100% compatible with `e2ee.ts:encryptDmText`.
    pub fn encrypt_dm_text(
        &self,
        plaintext: &str,
        peer_pub_raw_b64: &str,
        dm_channel_id: &str,
        extra_device_pubs: &[String],
    ) -> CoreResult<E2eeEnvelope> {
        let clean_peer = peer_pub_raw_b64.trim();
        if clean_peer.is_empty() {
            return Err(CoreError::InvalidPublicKey(
                "peer E2EE public key is empty".into(),
            ));
        }
        let canon_ch = canonicalize_channel_id(dm_channel_id);
        let plain_bytes = plaintext.as_bytes();

        let primary = self.encrypt_for_target_pub(clean_peer, &canon_ch, plain_bytes)?;
        let mut envelopes = HashMap::new();
        envelopes.insert(clean_peer.to_string(), primary.clone());

        let mut secondary_pubs = HashSet::new();
        secondary_pubs.insert(self.public_raw_b64.clone());
        for raw_pub in extra_device_pubs {
            let clean = raw_pub.trim();
            if !clean.is_empty() && clean != clean_peer {
                secondary_pubs.insert(clean.to_string());
            }
        }

        for dev_pub in secondary_pubs {
            if envelopes.contains_key(&dev_pub) {
                continue;
            }
            if let Ok(env) = self.encrypt_for_target_pub(&dev_pub, &canon_ch, plain_bytes) {
                envelopes.insert(dev_pub, env);
            }
        }

        Ok(E2eeEnvelope {
            alg: E2EE_ALG.to_string(),
            iv: primary.iv,
            ct: primary.ct,
            sender_pub: Some(self.public_raw_b64.clone()),
            recipient_pub: Some(clean_peer.to_string()),
            envelopes: Some(envelopes),
        })
    }

    fn encrypt_for_target_pub(
        &self,
        target_pub_b64: &str,
        canon_ch: &str,
        plain_bytes: &[u8],
    ) -> CoreResult<E2eeDeviceEnvelope> {
        let aes_key = self.derive_aes256_key(target_pub_b64, canon_ch)?;
        let mut iv = [0u8; 12];
        getrandom::fill(&mut iv).map_err(|e| CoreError::Crypto(e.to_string()))?;
        let ct = encrypt_aes_256_gcm(&aes_key, &iv, plain_bytes)?;
        Ok(E2eeDeviceEnvelope {
            iv: encode_base64(&iv),
            ct: encode_base64(&ct),
        })
    }

    /// Decrypts an `E2eeEnvelope` (checking multi-device `envelopes[my_pub]` first, then primary `iv`/`ct`),
    /// matching `e2ee.ts:decryptMessageIfNeeded`.
    pub fn decrypt_envelope(
        &self,
        envelope: &E2eeEnvelope,
        dm_channel_id: &str,
        is_own_message: bool,
        peer_public_key_fallback: Option<&str>,
    ) -> CoreResult<String> {
        let canon_ch = canonicalize_channel_id(dm_channel_id);

        // 1. Multi-device per-device envelope lookup keyed by our own public key
        if let Some(dev_env) = envelope
            .envelopes
            .as_ref()
            .and_then(|map| map.get(&self.public_raw_b64))
        {
            let mut sender_candidates = Vec::new();
            push_unique_pub(&mut sender_candidates, envelope.sender_pub.as_deref());
            push_unique_pub(&mut sender_candidates, peer_public_key_fallback);
            push_unique_pub(&mut sender_candidates, Some(&self.public_raw_b64));

            if let Ok(text) = self.try_decrypt_with_candidates(
                &dev_env.iv,
                &dev_env.ct,
                &canon_ch,
                &sender_candidates,
            ) {
                return Ok(text);
            }
        }

        // 2. Primary envelope decryption
        let mut candidates = Vec::new();
        if is_own_message {
            push_unique_pub(&mut candidates, envelope.recipient_pub.as_deref());
            push_unique_pub(&mut candidates, peer_public_key_fallback);
            if let Some(sender) = envelope.sender_pub.as_deref()
                && sender.trim() != self.public_raw_b64
            {
                push_unique_pub(&mut candidates, Some(sender));
            }
        } else {
            push_unique_pub(&mut candidates, envelope.sender_pub.as_deref());
            push_unique_pub(&mut candidates, peer_public_key_fallback);
        }

        self.try_decrypt_with_candidates(&envelope.iv, &envelope.ct, &canon_ch, &candidates)
    }

    fn try_decrypt_with_candidates(
        &self,
        iv_b64: &str,
        ct_b64: &str,
        canon_ch: &str,
        candidates: &[String],
    ) -> CoreResult<String> {
        let iv = decode_base64_lenient(iv_b64)?;
        let ct = decode_base64_lenient(ct_b64)?;
        if iv.len() != 12 || ct.len() < 16 {
            return Err(CoreError::DecryptionFailed(
                "invalid AES-256-GCM IV/ciphertext length".into(),
            ));
        }
        let mut iv_arr = [0u8; 12];
        iv_arr.copy_from_slice(&iv);

        for candidate_pub in candidates {
            if let Ok(key) = self.derive_aes256_key(candidate_pub, canon_ch)
                && let Ok(plain) = decrypt_aes_256_gcm(&key, &iv_arr, &ct)
                && let Ok(text) = String::from_utf8(plain)
            {
                return Ok(text);
            }
        }
        Err(CoreError::DecryptionFailed(
            "no candidate public key decrypted envelope".into(),
        ))
    }

    /// Decrypts `msg.e2ee` (if present) and applies `__ASTRA_E2EE_META_V1__:` attachment enrichment in RAM.
    pub fn decrypt_message_if_needed(
        &self,
        msg: &NexusMessage,
        current_user_id: &str,
        peer_public_key_fallback: Option<&str>,
    ) -> CoreResult<NexusMessage> {
        let Some(envelope) = msg.e2ee.as_ref() else {
            return Ok(msg.clone());
        };
        let is_own = msg.user_id == current_user_id;
        let decoded =
            self.decrypt_envelope(envelope, &msg.channel_id, is_own, peer_public_key_fallback)?;
        Ok(apply_decoded_plaintext_to_message(msg, &decoded))
    }
}

pub fn parse_p256_public_key(pub_raw_b64: &str) -> CoreResult<PublicKey> {
    let raw = decode_base64_lenient(pub_raw_b64)?;
    if raw.len() != 65 || raw[0] != 0x04 {
        return Err(CoreError::InvalidPublicKey(format!(
            "expected 65-byte uncompressed P-256 point starting with 0x04, got {} bytes",
            raw.len()
        )));
    }
    PublicKey::from_sec1_bytes(&raw)
        .map_err(|e| CoreError::InvalidPublicKey(format!("invalid P-256 point: {e}")))
}

pub fn encrypt_aes_256_gcm(key: &[u8; 32], iv: &[u8; 12], plaintext: &[u8]) -> CoreResult<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| CoreError::Crypto(format!("AES-256-GCM init: {e}")))?;
    let nonce = Nonce::from(*iv);
    cipher
        .encrypt(&nonce, plaintext)
        .map_err(|e| CoreError::Crypto(format!("AES-256-GCM encrypt: {e}")))
}

pub fn decrypt_aes_256_gcm(
    key: &[u8; 32],
    iv: &[u8; 12],
    ciphertext: &[u8],
) -> CoreResult<Vec<u8>> {
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| CoreError::Crypto(format!("AES-256-GCM init: {e}")))?;
    let nonce = Nonce::from(*iv);
    cipher
        .decrypt(&nonce, ciphertext)
        .map_err(|e| CoreError::DecryptionFailed(format!("AES-256-GCM decrypt: {e}")))
}

pub fn apply_decoded_plaintext_to_message(msg: &NexusMessage, raw_decoded: &str) -> NexusMessage {
    let parsed = parse_payload_with_meta(raw_decoded);
    let mut out = msg.clone();
    out.decrypted_text = Some(parsed.text);

    if let Some(atts) = parsed.atts
        && !atts.is_empty()
    {
        let enrich = |att: &NexusAttachment, idx: usize| -> NexusAttachment {
            let meta = atts.get(idx).or_else(|| atts.first());
            let Some(meta) = meta else {
                return att.clone();
            };
            let mut next = att.clone();
            next.encrypted = Some(true);
            if !meta.name.is_empty() {
                next.file_name = Some(meta.name.clone());
            }
            if !meta.mime.is_empty() {
                next.file_type = Some(meta.mime.clone());
            }
            if meta.w.is_some() {
                next.width = meta.w;
            }
            if meta.h.is_some() {
                next.height = meta.h;
            }
            if meta.blur.is_some() {
                next.blur_data_url = meta.blur.clone();
            }
            if meta.spoiler.is_some() {
                next.spoiler = meta.spoiler;
            }
            next
        };

        if let Some(list) = out.attachments.as_ref() {
            out.attachments = Some(
                list.iter()
                    .enumerate()
                    .map(|(idx, a)| enrich(a, idx))
                    .collect(),
            );
        }
        if let Some(single) = out.attachment.as_ref() {
            out.attachment = Some(enrich(single, 0));
        }
        out.e2ee_att_meta = Some(atts);
    }
    out
}

fn push_unique_pub(target: &mut Vec<String>, candidate: Option<&str>) {
    if let Some(raw) = candidate {
        let clean = raw.trim();
        if !clean.is_empty() && !target.iter().any(|existing| existing == clean) {
            target.push(clean.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Exact cross-platform test vector generated independently by Apple CryptoKit
    /// (identical wire protocol to `AstraNexusWindows/src/services/e2ee.ts` WebCrypto & Android JCA).
    #[test]
    fn decrypts_cryptokit_cross_client_multi_device_vectors() {
        let alice_priv =
            hex::decode("40dde57823115cffbe4484e272cb205960caedf4c6a4a55af9bcf14f81cbd8af")
                .expect("alice hex");
        let bob_priv =
            hex::decode("411e3bc9f26d4817d91ae7327e19c10562fc4a84791f6644673c09589cfb9b4f")
                .expect("bob hex");
        let bob2_priv =
            hex::decode("5f3f2cdd2266dd377dc2a503f9c3a892c37519dbfffde4d940996d70f9b663da")
                .expect("bob2 hex");

        let alice = E2eeIdentity::from_raw_private_bytes(&alice_priv).expect("alice id");
        let bob = E2eeIdentity::from_raw_private_bytes(&bob_priv).expect("bob id");
        let bob2 = E2eeIdentity::from_raw_private_bytes(&bob2_priv).expect("bob2 id");

        assert_eq!(
            alice.public_key_base64(),
            "BEjspGrC3oL5/+uCseAdiXUd1xGojHshYotZ5GHWkAU+TnRlXMtkfVXjsIno3GSAOTw0/+4OALVV+HgauWK4XnQ="
        );
        assert_eq!(
            bob.public_key_base64(),
            "BJT2qsPt7AOEJa6up1gdIVyeVzEX7vw7QN/SMpTXMlYkFT1FixxUeoVTl1Kx8ZXBCqrBviCthUN7tPFqzutY2nM="
        );
        assert_eq!(
            bob2.public_key_base64(),
            "BELko0g/O1xw1zbWeLX0z+DXRfM4D0u6pcfGIFePvEQG5BKOvwMCf6wQZRfJCgKKd3lyZcBP3XAEgzEJlftmbdo="
        );

        let mut envelopes = HashMap::new();
        envelopes.insert(
            bob.public_key_base64().to_string(),
            E2eeDeviceEnvelope {
                iv: "ABEiM0RVZneImaq7".into(),
                ct: "6/tHpvvh4EBGRRMa9QVOuyUN5ZFDIEwvbQIozmI32/QdCfYg8pJny55iDKae3+cxIw0mMKBpUViPypxn93O/F6w=".into(),
            },
        );
        envelopes.insert(
            bob2.public_key_base64().to_string(),
            E2eeDeviceEnvelope {
                iv: "qrvM3e7/ABEiM0RV".into(),
                ct: "m7AqEQrhI0Ur0ZkzOhfl85iHvP3Bm8cRjR/JpkLB9RSv3QTYSV3lfXShdcZmzDc9XiW36aPT03RMbmP0YcaSGio=".into(),
            },
        );
        envelopes.insert(
            alice.public_key_base64().to_string(),
            E2eeDeviceEnvelope {
                iv: "EjRWeJCrze8SNFZ4".into(),
                ct: "r2nrwrQLNPAA444lFqcF6Lyh/pIqwJr83qYi783po+4kO72VUpQQXmZPlzCgzNPRCw/e88tDartYjLCSGau24QU=".into(),
            },
        );

        let env = E2eeEnvelope {
            alg: E2EE_ALG.into(),
            iv: "ABEiM0RVZneImaq7".into(),
            ct: "6/tHpvvh4EBGRRMa9QVOuyUN5ZFDIEwvbQIozmI32/QdCfYg8pJny55iDKae3+cxIw0mMKBpUViPypxn93O/F6w=".into(),
            sender_pub: Some(alice.public_key_base64().to_string()),
            recipient_pub: Some(bob.public_key_base64().to_string()),
            envelopes: Some(envelopes),
        };

        let expected = "Привет, Astra Nexus Rust! 🚀 E2EE test #1";
        let uncanonical_ch = "dm:usr_200_bob_usr_100_alice";

        // Bob primary device
        assert_eq!(
            bob.decrypt_envelope(&env, uncanonical_ch, false, None)
                .expect("bob decrypt"),
            expected
        );
        // Bob secondary device (via multi-device `envelopes`)
        assert_eq!(
            bob2.decrypt_envelope(&env, uncanonical_ch, false, None)
                .expect("bob2 decrypt"),
            expected
        );
        // Alice decrypting her own sent message (both via self-envelope and primary fallback)
        assert_eq!(
            alice
                .decrypt_envelope(&env, uncanonical_ch, true, None)
                .expect("alice decrypt"),
            expected
        );

        let env_without_multi = E2eeEnvelope {
            envelopes: None,
            ..env.clone()
        };
        assert_eq!(
            alice
                .decrypt_envelope(&env_without_multi, uncanonical_ch, true, None)
                .expect("alice primary fallback"),
            expected
        );
    }

    #[test]
    fn roundtrip_multi_device_encrypt_decrypt() {
        let alice = E2eeIdentity::generate().expect("alice");
        let bob = E2eeIdentity::generate().expect("bob");
        let bob_mobile = E2eeIdentity::generate().expect("bob mobile");

        let ch = "dm:usr_10_a_usr_20_b";
        let secret = "Секретное сообщение 42 🔐";
        let env = alice
            .encrypt_dm_text(
                secret,
                bob.public_key_base64(),
                ch,
                &[bob_mobile.public_key_base64().to_string()],
            )
            .expect("encrypt");

        assert_eq!(env.alg, E2EE_ALG);
        assert_eq!(env.envelopes.as_ref().map(|m| m.len()), Some(3));
        assert_eq!(bob.decrypt_envelope(&env, ch, false, None).unwrap(), secret);
        assert_eq!(
            bob_mobile.decrypt_envelope(&env, ch, false, None).unwrap(),
            secret
        );
        assert_eq!(
            alice.decrypt_envelope(&env, ch, true, None).unwrap(),
            secret
        );
    }

    #[test]
    fn pkcs8_der_and_base64_roundtrip_matches_raw_scalar() {
        let id = E2eeIdentity::generate().expect("generate");
        let der = id.to_pkcs8_der().expect("to_pkcs8_der");
        let b64 = id.to_pkcs8_base64().expect("to_pkcs8_base64");

        let from_der = E2eeIdentity::from_pkcs8_der(&der).expect("from_pkcs8_der");
        let from_b64 = E2eeIdentity::from_pkcs8_base64(&b64).expect("from_pkcs8_base64");

        assert_eq!(from_der.to_raw_private_bytes(), id.to_raw_private_bytes());
        assert_eq!(from_b64.to_raw_private_bytes(), id.to_raw_private_bytes());
        assert_eq!(from_der.public_key_base64(), id.public_key_base64());
        assert_eq!(from_b64.public_key_base64(), id.public_key_base64());
    }
}
