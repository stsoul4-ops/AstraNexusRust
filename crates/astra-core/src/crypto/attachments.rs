use serde::{Deserialize, Serialize};

use crate::crypto::e2ee::{
    decode_base64_lenient, decrypt_aes_256_gcm, encode_base64, encrypt_aes_256_gcm,
};
use crate::error::{CoreError, CoreResult};
use crate::models::E2eeAttachmentMetaItem;

pub const E2EE_META_PREFIX: &str = "__ASTRA_E2EE_META_V1__:";
pub const E2EE_ATTACHMENT_FILENAME: &str = "encrypted.bin";
pub const E2EE_ATTACHMENT_MIME: &str = "application/AstraE2EE";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedAttachmentPayload {
    pub atts: Option<Vec<E2eeAttachmentMetaItem>>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentEncryptInput {
    pub mime: Option<String>,
    pub name: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub blur: Option<String>,
    pub spoiler: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncryptedAttachmentResult {
    pub ciphertext: Vec<u8>,
    pub meta: E2eeAttachmentMetaItem,
}

#[derive(Serialize, Deserialize)]
struct MetaEnvelopeJson {
    atts: Vec<E2eeAttachmentMetaItem>,
}

/// Formats `__ASTRA_E2EE_META_V1__:{...}\n<caption>` matching `e2ee.ts:formatPayloadWithAttachmentsMeta`.
pub fn format_payload_with_meta(atts: &[E2eeAttachmentMetaItem], caption: &str) -> String {
    if atts.is_empty() {
        return caption.to_string();
    }
    let clean: Vec<E2eeAttachmentMetaItem> = atts
        .iter()
        .map(|a| E2eeAttachmentMetaItem {
            k: a.k.clone(),
            iv: a.iv.clone(),
            mime: if a.mime.trim().is_empty() {
                "application/octet-stream".to_string()
            } else {
                a.mime.trim().to_string()
            },
            name: if a.name.trim().is_empty() {
                "file".to_string()
            } else {
                a.name.trim().to_string()
            },
            w: a.w.filter(|&v| v > 0),
            h: a.h.filter(|&v| v > 0),
            blur: a.blur.clone().filter(|b| !b.is_empty()),
            spoiler: a.spoiler.filter(|&s| s),
        })
        .collect();
    let json = serde_json::to_string(&MetaEnvelopeJson { atts: clean }).unwrap_or_default();
    format!("{E2EE_META_PREFIX}{json}\n{caption}")
}

/// Parses `__ASTRA_E2EE_META_V1__:{...}\n<caption>` matching `e2ee.ts:parsePayloadWithAttachmentsMeta`.
pub fn parse_payload_with_meta(raw_plaintext: &str) -> ParsedAttachmentPayload {
    let Some(after_prefix) = raw_plaintext.strip_prefix(E2EE_META_PREFIX) else {
        return ParsedAttachmentPayload {
            atts: None,
            text: raw_plaintext.to_string(),
        };
    };

    let (json_slice, caption) = match after_prefix.find('\n') {
        Some(idx) => (&after_prefix[..idx], &after_prefix[idx + 1..]),
        None => (after_prefix, ""),
    };

    let Ok(val) = serde_json::from_str::<serde_json::Value>(json_slice) else {
        return ParsedAttachmentPayload {
            atts: None,
            text: raw_plaintext.to_string(),
        };
    };

    let Some(arr) = val.get("atts").and_then(|v| v.as_array()) else {
        return ParsedAttachmentPayload {
            atts: None,
            text: caption.to_string(),
        };
    };

    let mut valid_atts = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let k = obj
            .get("k")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        let iv = obj
            .get("iv")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if k.is_empty() || iv.is_empty() {
            continue;
        }
        let mime = obj
            .get("mime")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("application/octet-stream")
            .to_string();
        let name = obj
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("file")
            .to_string();
        let w = obj
            .get("w")
            .and_then(|v| v.as_f64())
            .filter(|&n| n > 0.0)
            .map(|n| n.round() as u32);
        let h = obj
            .get("h")
            .and_then(|v| v.as_f64())
            .filter(|&n| n > 0.0)
            .map(|n| n.round() as u32);
        let blur = obj
            .get("blur")
            .and_then(|v| v.as_str())
            .filter(|s| s.starts_with("data:image/"))
            .map(ToOwned::to_owned);
        let spoiler = obj.get("spoiler").and_then(|v| v.as_bool());

        valid_atts.push(E2eeAttachmentMetaItem {
            k: k.to_string(),
            iv: iv.to_string(),
            mime,
            name,
            w,
            h,
            blur,
            spoiler,
        });
    }

    ParsedAttachmentPayload {
        atts: if valid_atts.is_empty() {
            None
        } else {
            Some(valid_atts)
        },
        text: caption.to_string(),
    }
}

/// Encrypts raw attachment bytes with a fresh 32-byte AES-256-GCM key and 12-byte IV.
pub fn encrypt_attachment_bytes(
    plaintext: &[u8],
    info: AttachmentEncryptInput,
) -> CoreResult<EncryptedAttachmentResult> {
    let mut key = [0u8; 32];
    let mut iv = [0u8; 12];
    getrandom::fill(&mut key).map_err(|e| CoreError::Crypto(e.to_string()))?;
    getrandom::fill(&mut iv).map_err(|e| CoreError::Crypto(e.to_string()))?;

    let ciphertext = encrypt_aes_256_gcm(&key, &iv, plaintext)?;
    let meta = E2eeAttachmentMetaItem {
        k: encode_base64(&key),
        iv: encode_base64(&iv),
        mime: info
            .mime
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("application/octet-stream")
            .to_string(),
        name: info
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("file")
            .to_string(),
        w: info.width.filter(|&v| v > 0),
        h: info.height.filter(|&v| v > 0),
        blur: info.blur.filter(|b| b.starts_with("data:image/")),
        spoiler: if info.spoiler { Some(true) } else { None },
    };

    Ok(EncryptedAttachmentResult { ciphertext, meta })
}

/// Decrypts raw AES-256-GCM attachment ciphertext using `meta.k` and `meta.iv`.
pub fn decrypt_attachment_bytes(
    ciphertext: &[u8],
    meta: &E2eeAttachmentMetaItem,
) -> CoreResult<Vec<u8>> {
    let key_vec = decode_base64_lenient(&meta.k)?;
    let iv_vec = decode_base64_lenient(&meta.iv)?;
    if key_vec.len() != 32 || iv_vec.len() != 12 {
        return Err(CoreError::Crypto(
            "invalid E2EE attachment key (32B) or IV (12B) length".into(),
        ));
    }
    let mut key = [0u8; 32];
    let mut iv = [0u8; 12];
    key.copy_from_slice(&key_vec);
    iv.copy_from_slice(&iv_vec);

    decrypt_aes_256_gcm(&key, &iv, ciphertext)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decrypts_cryptokit_attachment_vector() {
        let meta = E2eeAttachmentMetaItem {
            k: "AQIDBAUGBwgJCgsMDQ4PEBESExQVFhcYGRobHB0eHyA=".into(),
            iv: "8OHSw7Sllod4aVpL".into(),
            mime: "application/octet-stream".into(),
            name: "payload.bin".into(),
            w: None,
            h: None,
            blur: None,
            spoiler: None,
        };
        let ct = decode_base64_lenient(
            "xZrtValxgxYnD62Jf34+R4hBYljbdR1Mhg9hM1wBB3byUNmB2/4oDctFTeiMSuVWq1acVj9CIar7Jw==",
        )
        .expect("ct");
        let plain = decrypt_attachment_bytes(&ct, &meta).expect("decrypt");
        assert_eq!(plain, b"Astra binary attachment payload 0123456789");
    }

    #[test]
    fn roundtrip_attachment_and_meta_header() {
        let data = b"hello encrypted photo bytes!";
        let res = encrypt_attachment_bytes(
            data,
            AttachmentEncryptInput {
                mime: Some("image/webp".into()),
                name: Some("cat.webp".into()),
                width: Some(1280),
                height: Some(720),
                blur: Some("data:image/jpeg;base64,AAAA".into()),
                spoiler: true,
            },
        )
        .expect("encrypt");

        let decrypted = decrypt_attachment_bytes(&res.ciphertext, &res.meta).expect("decrypt");
        assert_eq!(decrypted, data);

        let payload = format_payload_with_meta(std::slice::from_ref(&res.meta), "Look at this!");
        assert!(payload.starts_with(E2EE_META_PREFIX));
        let parsed = parse_payload_with_meta(&payload);
        assert_eq!(parsed.text, "Look at this!");
        let atts = parsed.atts.expect("atts");
        assert_eq!(atts.len(), 1);
        assert_eq!(atts[0].name, "cat.webp");
        assert_eq!(atts[0].mime, "image/webp");
        assert_eq!(atts[0].w, Some(1280));
        assert_eq!(atts[0].spoiler, Some(true));
    }
}
