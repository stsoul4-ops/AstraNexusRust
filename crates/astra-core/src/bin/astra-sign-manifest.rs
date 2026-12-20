use std::fs;
use std::path::Path;
use std::process;

use astra_core::updater::{canonicalize_latest_yml_for_signature, sign_latest_yml_ed25519};
use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;

fn decode_seed(raw: &[u8]) -> Result<[u8; 32], String> {
    if raw.len() == 32 {
        let mut seed = [0u8; 32];
        seed.copy_from_slice(raw);
        return Ok(seed);
    }
    let text = std::str::from_utf8(raw)
        .map_err(|_| "seed file must be 32 raw bytes or UTF-8 base64".to_string())?;
    let trimmed = text.trim();
    let decoded = BASE64
        .decode(trimmed)
        .map_err(|e| format!("failed to decode base64 Ed25519 seed: {e}"))?;
    if decoded.len() != 32 {
        return Err(format!(
            "decoded Ed25519 seed must be 32 bytes, got {}",
            decoded.len()
        ));
    }
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&decoded);
    Ok(seed)
}

fn cmd_genkey(seed_path: &Path) -> Result<(), String> {
    if seed_path.exists() {
        return Err(format!(
            "refusing to overwrite existing key file: {}",
            seed_path.display()
        ));
    }
    if let Some(parent) = seed_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("create_dir_all failed: {e}"))?;
    }
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| format!("CSPRNG failure: {e}"))?;
    let key_pair = Ed25519KeyPair::from_seed_unchecked(&seed)
        .map_err(|e| format!("Ed25519 key derivation failed: {e}"))?;
    let seed_b64 = BASE64.encode(seed);
    let pub_b64 = BASE64.encode(key_pair.public_key().as_ref());
    fs::write(seed_path, format!("{seed_b64}\n"))
        .map_err(|e| format!("failed to write seed file: {e}"))?;
    println!("Seed written to: {}", seed_path.display());
    println!("UPDATE_MANIFEST_ED25519_PUBLIC_KEY_B64 = Some(\"{pub_b64}\")");
    Ok(())
}

fn cmd_sign(seed_path: &Path, yml_path: &Path) -> Result<(), String> {
    let raw_seed = fs::read(seed_path)
        .map_err(|e| format!("failed to read seed file {}: {e}", seed_path.display()))?;
    let seed = decode_seed(&raw_seed)?;
    let raw_yml = fs::read_to_string(yml_path)
        .map_err(|e| format!("failed to read manifest {}: {e}", yml_path.display()))?;
    let canonical = canonicalize_latest_yml_for_signature(&raw_yml);
    if canonical.is_empty() {
        return Err("manifest is empty".into());
    }
    let sig_b64 = sign_latest_yml_ed25519(&canonical, &seed).map_err(|e| e.to_string())?;
    let signed = format!("{canonical}ed25519Signature: {sig_b64}\n");
    fs::write(yml_path, signed.as_bytes()).map_err(|e| {
        format!(
            "failed to write signed manifest {}: {e}",
            yml_path.display()
        )
    })?;
    println!("Signed {} (Ed25519)", yml_path.display());
    Ok(())
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [cmd, seed_file] if cmd == "genkey" => cmd_genkey(Path::new(seed_file)),
        [cmd, seed_file, yml_file] if cmd == "sign" => {
            cmd_sign(Path::new(seed_file), Path::new(yml_file))
        }
        _ => Err(
            "Usage:\n  astra-sign-manifest genkey <seed_file>\n  astra-sign-manifest sign <seed_file> <latest_yml>"
                .into(),
        ),
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("astra-sign-manifest error: {err}");
        process::exit(1);
    }
}
