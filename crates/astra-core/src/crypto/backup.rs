use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes256Gcm, Nonce};
use pbkdf2::pbkdf2_hmac;
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::crypto::e2ee::{E2EE_ALG, E2eeIdentity, decode_base64_lenient, encode_base64};
use crate::error::{CoreError, CoreResult};

pub const E2EE_BACKUP_FORMAT: &str = "astra-nexus-e2ee-backup";
pub const E2EE_BACKUP_VERSION: u32 = 1;
pub const E2EE_BACKUP_KDF: &str = "PBKDF2-HMAC-SHA256";
pub const E2EE_BACKUP_CIPHER: &str = "AES-256-GCM";
pub const E2EE_BACKUP_PBKDF2_ITERATIONS: u32 = 310_000;
pub const E2EE_BACKUP_MIN_ITERATIONS: u32 = 100_000;
pub const E2EE_BACKUP_MAX_ITERATIONS: u32 = 5_000_000;
pub const E2EE_BACKUP_MIN_PASSPHRASE_CHARS: usize = 6;
pub const E2EE_BACKUP_MAX_FILE_BYTES: usize = 256 * 1024;
const E2EE_BACKUP_KDF_SALT_DOMAIN: &[u8] = b"AstraNexus-E2EE-Backup-v1\0";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct E2eeKeyBackupEnvelope {
    format: String,
    version: u32,
    kdf: String,
    iterations: u32,
    cipher: String,
    salt_b64: String,
    iv_b64: String,
    ciphertext_b64: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    exported_at_ms: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct E2eeKeyBackupPayload {
    schema: u32,
    algorithm: String,
    user_id: String,
    username: String,
    public_key_b64: String,
    private_key_raw_b64: String,
    #[serde(default)]
    private_key_pkcs8_b64: String,
    created_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct DecryptedE2eeKeyBackup {
    pub identity: E2eeIdentity,
    pub user_id: String,
    pub username: String,
    pub public_key_b64: String,
    pub created_at_ms: i64,
}

fn build_backup_aad(env: &E2eeKeyBackupEnvelope) -> Vec<u8> {
    format!(
        "{}|v{}|{}|{}|{}|{}|{}",
        env.format, env.version, env.kdf, env.iterations, env.cipher, env.salt_b64, env.iv_b64
    )
    .into_bytes()
}

fn derive_backup_key(passphrase: &str, salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut domain_salt = Vec::with_capacity(E2EE_BACKUP_KDF_SALT_DOMAIN.len() + salt.len());
    domain_salt.extend_from_slice(E2EE_BACKUP_KDF_SALT_DOMAIN);
    domain_salt.extend_from_slice(salt);
    let mut key = [0u8; 32];
    pbkdf2_hmac::<Sha256>(passphrase.as_bytes(), &domain_salt, iterations, &mut key);
    key
}

/// Encrypts `identity` and account metadata using PBKDF2-HMAC-SHA256 + AES-256-GCM.
/// No private scalar or public identity metadata is stored outside the AEAD ciphertext.
pub fn encrypt_e2ee_key_backup(
    identity: &E2eeIdentity,
    user_id: &str,
    username: &str,
    passphrase: &str,
    now_ms: i64,
) -> CoreResult<Vec<u8>> {
    if passphrase.chars().count() < E2EE_BACKUP_MIN_PASSPHRASE_CHARS {
        return Err(CoreError::InvalidArgument(
            "Парольная фраза должна содержать минимум 6 символов".into(),
        ));
    }

    let mut salt = [0u8; 32];
    let mut iv = [0u8; 12];
    getrandom::fill(&mut salt).map_err(|e| CoreError::Crypto(e.to_string()))?;
    getrandom::fill(&mut iv).map_err(|e| CoreError::Crypto(e.to_string()))?;

    let mut raw_scalar = identity.to_raw_private_bytes();
    let private_key_raw_b64 = encode_base64(&raw_scalar);
    raw_scalar.fill(0);

    let private_key_pkcs8_b64 = identity.to_pkcs8_base64()?;
    let payload = E2eeKeyBackupPayload {
        schema: 1,
        algorithm: E2EE_ALG.to_string(),
        user_id: user_id.trim().to_string(),
        username: username.trim().to_string(),
        public_key_b64: identity.public_key_base64().to_string(),
        private_key_raw_b64,
        private_key_pkcs8_b64,
        created_at_ms: now_ms,
    };

    let mut plain_bytes = serde_json::to_vec(&payload)?;
    let mut env = E2eeKeyBackupEnvelope {
        format: E2EE_BACKUP_FORMAT.to_string(),
        version: E2EE_BACKUP_VERSION,
        kdf: E2EE_BACKUP_KDF.to_string(),
        iterations: E2EE_BACKUP_PBKDF2_ITERATIONS,
        cipher: E2EE_BACKUP_CIPHER.to_string(),
        salt_b64: encode_base64(&salt),
        iv_b64: encode_base64(&iv),
        ciphertext_b64: String::new(),
        exported_at_ms: Some(now_ms),
    };
    let aad = build_backup_aad(&env);

    let nonce = Nonce::from(iv);
    let mut key = derive_backup_key(passphrase, &salt, env.iterations);
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|e| CoreError::Crypto(format!("AES-256-GCM init failed: {e}")));
    let ct_res = cipher.and_then(|c| {
        c.encrypt(
            &nonce,
            Payload {
                msg: &plain_bytes,
                aad: &aad,
            },
        )
        .map_err(|e| CoreError::Crypto(format!("AES-256-GCM encrypt failed: {e}")))
    });
    key.fill(0);
    plain_bytes.fill(0);
    let ciphertext = ct_res?;
    env.ciphertext_b64 = encode_base64(&ciphertext);

    Ok(serde_json::to_vec_pretty(&env)?)
}

/// Validates and decrypts an encrypted Astra E2EE key backup file.
pub fn decrypt_e2ee_key_backup(
    backup_bytes: &[u8],
    passphrase: &str,
) -> CoreResult<DecryptedE2eeKeyBackup> {
    if backup_bytes.is_empty() || backup_bytes.len() > E2EE_BACKUP_MAX_FILE_BYTES {
        return Err(CoreError::Protocol(
            "Файл бэкапа пуст или повреждён (превышен размер)".into(),
        ));
    }
    if passphrase.is_empty() {
        return Err(CoreError::InvalidArgument(
            "Введите парольную фразу для расшифровки бэкапа".into(),
        ));
    }

    let env: E2eeKeyBackupEnvelope = serde_json::from_slice(backup_bytes).map_err(|_| {
        CoreError::Protocol("Повреждённый файл бэкапа E2EE: неверный формат".into())
    })?;

    if env.format != E2EE_BACKUP_FORMAT
        || env.version != E2EE_BACKUP_VERSION
        || env.kdf != E2EE_BACKUP_KDF
        || env.cipher != E2EE_BACKUP_CIPHER
        || !(E2EE_BACKUP_MIN_ITERATIONS..=E2EE_BACKUP_MAX_ITERATIONS).contains(&env.iterations)
    {
        return Err(CoreError::Protocol(
            "Неподдерживаемый или повреждённый файл бэкапа ключей E2EE".into(),
        ));
    }

    let salt = decode_base64_lenient(&env.salt_b64).map_err(|_| {
        CoreError::Protocol("Неподдерживаемый или повреждённый файл бэкапа ключей E2EE".into())
    })?;
    let iv = decode_base64_lenient(&env.iv_b64).map_err(|_| {
        CoreError::Protocol("Неподдерживаемый или повреждённый файл бэкапа ключей E2EE".into())
    })?;
    let ciphertext = decode_base64_lenient(&env.ciphertext_b64).map_err(|_| {
        CoreError::Protocol("Неподдерживаемый или повреждённый файл бэкапа ключей E2EE".into())
    })?;
    if salt.len() != 32 || iv.len() != 12 || ciphertext.len() < 16 {
        return Err(CoreError::Protocol(
            "Неподдерживаемый или повреждённый файл бэкапа ключей E2EE".into(),
        ));
    }

    let iv_arr: [u8; 12] = iv.as_slice().try_into().map_err(|_| {
        CoreError::Protocol("Неподдерживаемый или повреждённый файл бэкапа ключей E2EE".into())
    })?;
    let nonce = Nonce::from(iv_arr);
    let aad = build_backup_aad(&env);
    let mut key = derive_backup_key(passphrase, &salt, env.iterations);
    let cipher = Aes256Gcm::new_from_slice(&key)
        .map_err(|_| CoreError::DecryptionFailed("Ошибка инициализации AES-256-GCM".into()));
    let plain_res = cipher.and_then(|c| {
        c.decrypt(
            &nonce,
            Payload {
                msg: &ciphertext,
                aad: &aad,
            },
        )
        .map_err(|_| {
            CoreError::DecryptionFailed("Неверный пароль или повреждённый файл бэкапа E2EE".into())
        })
    });
    key.fill(0);
    let mut plain = plain_res?;

    let payload_res: CoreResult<E2eeKeyBackupPayload> =
        serde_json::from_slice(&plain).map_err(|_| {
            CoreError::Protocol("Повреждённое содержимое расшифрованного бэкапа E2EE".into())
        });
    plain.fill(0);
    let payload = payload_res?;

    if payload.schema != 1 || payload.algorithm != E2EE_ALG {
        return Err(CoreError::Protocol(
            "Неподдерживаемый алгоритм ключей внутри бэкапа E2EE".into(),
        ));
    }

    let mut raw = decode_base64_lenient(&payload.private_key_raw_b64)
        .map_err(|_| CoreError::Protocol("Повреждён приватный ключ в бэкапе E2EE".into()))?;
    let identity_res = E2eeIdentity::from_raw_private_bytes(&raw);
    raw.fill(0);
    let identity = identity_res
        .map_err(|_| CoreError::Protocol("Невалидный P-256 ключ внутри бэкапа E2EE".into()))?;

    let expected_pub = payload.public_key_b64.trim();
    if expected_pub.is_empty() || identity.public_key_base64() != expected_pub {
        return Err(CoreError::Protocol(
            "Несовпадение публичного и приватного ключей в бэкапе E2EE".into(),
        ));
    }
    if !payload.private_key_pkcs8_b64.trim().is_empty() {
        let pkcs8_id = E2eeIdentity::from_pkcs8_base64(&payload.private_key_pkcs8_b64)
            .map_err(|_| CoreError::Protocol("Повреждён PKCS#8 ключ в бэкапе E2EE".into()))?;
        if pkcs8_id.public_key_base64() != identity.public_key_base64() {
            return Err(CoreError::Protocol(
                "Несовпадение raw и PKCS#8 ключей в бэкапе E2EE".into(),
            ));
        }
    }

    Ok(DecryptedE2eeKeyBackup {
        identity,
        user_id: payload.user_id,
        username: payload.username,
        public_key_b64: expected_pub.to_string(),
        created_at_ms: payload.created_at_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn e2ee_backup_roundtrip_export_import_and_rejects_wrong_passphrase() {
        let alice = E2eeIdentity::generate().expect("generate alice");
        let bob = E2eeIdentity::generate().expect("generate bob");

        let short_err =
            encrypt_e2ee_key_backup(&alice, "usr_1", "alice", "12345", 1_700_000_000_000)
                .expect_err("short passphrase must be rejected");
        assert!(matches!(short_err, CoreError::InvalidArgument(_)));

        let exported =
            encrypt_e2ee_key_backup(&alice, "usr_1", "alice", "correct-horse-99", 1_700_000)
                .expect("export backup");
        let exported_str = std::str::from_utf8(&exported).expect("valid UTF-8 JSON");

        // Outer file must NEVER contain private scalar, PKCS#8 DER, or public key in plaintext
        let raw_scalar_b64 = encode_base64(&alice.to_raw_private_bytes());
        let pkcs8_b64 = alice.to_pkcs8_base64().unwrap();
        assert!(!exported_str.contains(&raw_scalar_b64));
        assert!(!exported_str.contains(&pkcs8_b64));
        assert!(!exported_str.contains(alice.public_key_base64()));
        assert!(!exported_str.contains("usr_1"));

        // Wrong passphrase must fail with DecryptionFailed
        let wrong_err = decrypt_e2ee_key_backup(&exported, "wrong-passphrase")
            .expect_err("wrong passphrase must fail");
        assert!(matches!(wrong_err, CoreError::DecryptionFailed(_)));

        // Valid passphrase restores identical keypair and ECDH shared secret
        let restored =
            decrypt_e2ee_key_backup(&exported, "correct-horse-99").expect("decrypt valid");
        assert_eq!(restored.user_id, "usr_1");
        assert_eq!(restored.username, "alice");
        assert_eq!(restored.created_at_ms, 1_700_000);
        assert_eq!(restored.public_key_b64, alice.public_key_base64());
        assert_eq!(
            restored.identity.to_raw_private_bytes(),
            alice.to_raw_private_bytes()
        );
        assert_eq!(
            restored
                .identity
                .derive_aes256_key(bob.public_key_base64(), "dm:usr_1_usr_2")
                .unwrap(),
            alice
                .derive_aes256_key(bob.public_key_base64(), "dm:usr_1_usr_2")
                .unwrap()
        );
    }

    #[test]
    fn e2ee_backup_rejects_corrupted_json_tampered_aad_and_invalid_envelope() {
        let alice = E2eeIdentity::generate().expect("generate");
        let exported =
            encrypt_e2ee_key_backup(&alice, "usr_1", "alice", "my-pass-123", 42).unwrap();

        assert!(matches!(
            decrypt_e2ee_key_backup(b"not json", "my-pass-123"),
            Err(CoreError::Protocol(_))
        ));
        assert!(matches!(
            decrypt_e2ee_key_backup(b"", "my-pass-123"),
            Err(CoreError::Protocol(_))
        ));

        // Flip a bit inside ciphertext
        let mut tampered_ct: E2eeKeyBackupEnvelope = serde_json::from_slice(&exported).unwrap();
        let mut ct_bytes = decode_base64_lenient(&tampered_ct.ciphertext_b64).unwrap();
        ct_bytes[0] ^= 0x55;
        tampered_ct.ciphertext_b64 = encode_base64(&ct_bytes);
        let tampered_ct_bytes = serde_json::to_vec(&tampered_ct).unwrap();
        assert!(matches!(
            decrypt_e2ee_key_backup(&tampered_ct_bytes, "my-pass-123"),
            Err(CoreError::DecryptionFailed(_))
        ));

        // Modify authenticated KDF iterations in envelope header -> AAD mismatch
        let mut tampered_aad: E2eeKeyBackupEnvelope = serde_json::from_slice(&exported).unwrap();
        tampered_aad.iterations += 1;
        let tampered_aad_bytes = serde_json::to_vec(&tampered_aad).unwrap();
        assert!(matches!(
            decrypt_e2ee_key_backup(&tampered_aad_bytes, "my-pass-123"),
            Err(CoreError::DecryptionFailed(_))
        ));

        // Invalid format/version/bounds rejected cleanly before KDF
        let mut bad_fmt: E2eeKeyBackupEnvelope = serde_json::from_slice(&exported).unwrap();
        bad_fmt.format = "other-app".into();
        assert!(matches!(
            decrypt_e2ee_key_backup(&serde_json::to_vec(&bad_fmt).unwrap(), "my-pass-123"),
            Err(CoreError::Protocol(_))
        ));

        let mut low_iters: E2eeKeyBackupEnvelope = serde_json::from_slice(&exported).unwrap();
        low_iters.iterations = 1_000;
        assert!(matches!(
            decrypt_e2ee_key_backup(&serde_json::to_vec(&low_iters).unwrap(), "my-pass-123"),
            Err(CoreError::Protocol(_))
        ));
    }
}
