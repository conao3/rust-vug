//! Signatures on the key-to-id answers of a binary cache (`docs/cache.md`).

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

use crate::starlark::lowercase_hex;

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Decodes exactly `2 * N` lowercase hex characters, the form `to_hex` writes.
fn from_hex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if !lowercase_hex(text, N * 2) {
        return None;
    }
    let mut out = [0u8; N];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// A new key pair as (secret, public), each 64 lowercase hex characters.
pub fn generate() -> Result<(String, String), String> {
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| format!("random bytes: {e}"))?;
    let key = SigningKey::from_bytes(&seed);
    Ok((to_hex(&seed), to_hex(key.verifying_key().as_bytes())))
}

/// The signature of `message` under the secret key, 128 lowercase hex
/// characters. The secret key is 64 hex characters; surrounding whitespace is
/// ignored.
pub fn sign(secret: &str, message: &str) -> Result<String, String> {
    let seed = from_hex::<32>(&secret.trim().to_ascii_lowercase())
        .ok_or("secret key: expected 64 hex characters")?;
    Ok(to_hex(
        &SigningKey::from_bytes(&seed)
            .sign(message.as_bytes())
            .to_bytes(),
    ))
}

/// Whether `signature` is the signature of `message` under the public key.
///
/// Both encodings are lowercase hex without surrounding whitespace, and the
/// check is strict: small-order keys and points and non-canonical signatures
/// are rejected, so each message has one accepted encoding of a signature.
pub fn verify(public: &str, message: &str, signature: &str) -> bool {
    let Some(key) = from_hex::<32>(public).and_then(|b| VerifyingKey::from_bytes(&b).ok()) else {
        return false;
    };
    let Some(signature) = from_hex::<64>(signature) else {
        return false;
    };
    key.verify_strict(message.as_bytes(), &Signature::from_bytes(&signature))
        .is_ok()
}
