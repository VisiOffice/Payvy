//! Customer secrets kept in the database (bank API tokens, and encrypted NACHA
//! bank details), sealed with XChaCha20-Poly1305 under keys that live only in
//! the server's environment (`PAYVY_SECRETS_KEY` for API tokens,
//! `PAYVY_NACHA_KEY` for NACHA bank details and files). A database dump without
//! the key reveals nothing. Each secret is bound to its organization and
//! purpose, so a sealed value copied to another row or organization won't open.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use uuid::Uuid;

pub struct Sealer {
    cipher: XChaCha20Poly1305,
    env_var: &'static str,
}

impl Sealer {
    /// From 64 hex characters (32 bytes): `openssl rand -hex 32`.
    pub fn from_hex(key: &str) -> anyhow::Result<Self> {
        Self::from_hex_for("PAYVY_SECRETS_KEY", key)
    }

    /// Like [`Sealer::from_hex`], naming the environment variable in errors.
    pub fn from_hex_for(env_var: &'static str, key: &str) -> anyhow::Result<Self> {
        let bytes = hex::decode(key.trim())
            .map_err(|_| anyhow::anyhow!("{env_var} must be 64 hex characters"))?;
        anyhow::ensure!(
            bytes.len() == 32,
            "{env_var} must be 64 hex characters (32 bytes)"
        );
        Ok(Self {
            cipher: XChaCha20Poly1305::new_from_slice(&bytes)
                .map_err(|_| anyhow::anyhow!("bad key length"))?,
            env_var,
        })
    }

    fn aad(org: Uuid, purpose: &str) -> Vec<u8> {
        format!("payvy:{org}:{purpose}").into_bytes()
    }

    /// The nonce followed by the ciphertext.
    pub fn seal_bytes(
        &self,
        org: Uuid,
        purpose: &str,
        plaintext: &[u8],
    ) -> anyhow::Result<Vec<u8>> {
        let mut nonce = [0u8; 24];
        getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
        let aad = Self::aad(org, purpose);
        let sealed = self
            .cipher
            .encrypt(
                XNonce::from_slice(&nonce),
                Payload {
                    msg: plaintext,
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("couldn't seal the secret"))?;
        Ok([nonce.as_slice(), &sealed].concat())
    }

    pub fn open_bytes(&self, org: Uuid, purpose: &str, sealed: &[u8]) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(sealed.len() > 24, "sealed secret is too short");
        let (nonce, body) = sealed.split_at(24);
        let aad = Self::aad(org, purpose);
        self.cipher
            .decrypt(
                XNonce::from_slice(nonce),
                Payload {
                    msg: body,
                    aad: &aad,
                },
            )
            .map_err(|_| {
                anyhow::anyhow!(
                    "couldn't open a stored secret: {} changed, or the row was tampered with",
                    self.env_var
                )
            })
    }

    /// The nonce followed by the ciphertext.
    pub fn seal(&self, org: Uuid, purpose: &str, secret: &str) -> anyhow::Result<Vec<u8>> {
        self.seal_bytes(org, purpose, secret.as_bytes())
    }

    pub fn open(&self, org: Uuid, purpose: &str, sealed: &[u8]) -> anyhow::Result<String> {
        let plain = self.open_bytes(org, purpose, sealed)?;
        Ok(String::from_utf8(plain)?)
    }
}

/// Vault interface for NACHA vendor bank details and exported batch files.
///
/// Phase 1 backs this with [`SealerVault`] keyed by `PAYVY_NACHA_KEY` (separate
/// from `PAYVY_SECRETS_KEY`). A later Cloud KMS envelope backend (signed REST
/// via `sigv4.rs`, no AWS SDK) implements this same trait.
pub trait BankVault: Send + Sync {
    fn seal(&self, org: Uuid, purpose: &str, plaintext: &[u8]) -> anyhow::Result<Vec<u8>>;
    fn open(&self, org: Uuid, purpose: &str, ciphertext: &[u8]) -> anyhow::Result<Vec<u8>>;

    fn seal_str(&self, org: Uuid, purpose: &str, plaintext: &str) -> anyhow::Result<Vec<u8>> {
        self.seal(org, purpose, plaintext.as_bytes())
    }

    fn open_str(&self, org: Uuid, purpose: &str, ciphertext: &[u8]) -> anyhow::Result<String> {
        let plain = self.open(org, purpose, ciphertext)?;
        Ok(String::from_utf8(plain)?)
    }
}

/// Phase 1 [`BankVault`] backed by [`Sealer`] (`XChaCha20-Poly1305`) and `PAYVY_NACHA_KEY`.
pub struct SealerVault(Sealer);

impl SealerVault {
    pub fn from_hex(key: &str) -> anyhow::Result<Self> {
        Ok(Self(Sealer::from_hex_for("PAYVY_NACHA_KEY", key)?))
    }
}

impl BankVault for SealerVault {
    fn seal(&self, org: Uuid, purpose: &str, plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.0.seal_bytes(org, purpose, plaintext)
    }

    fn open(&self, org: Uuid, purpose: &str, ciphertext: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.0.open_bytes(org, purpose, ciphertext)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_secrets_open_only_where_they_were_sealed() {
        let s = Sealer::from_hex(&"ab".repeat(32)).unwrap();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let sealed = s
            .seal(a, "bank:x", "secret-token:mercury_production_abc")
            .unwrap();
        assert!(!String::from_utf8_lossy(&sealed).contains("mercury_production"));
        assert_eq!(
            s.open(a, "bank:x", &sealed).unwrap(),
            "secret-token:mercury_production_abc"
        );
        assert!(s.open(b, "bank:x", &sealed).is_err());
        assert!(s.open(a, "bank:y", &sealed).is_err());
        let other = Sealer::from_hex(&"cd".repeat(32)).unwrap();
        assert!(other.open(a, "bank:x", &sealed).is_err());
        assert!(Sealer::from_hex("short").is_err());
    }

    #[test]
    fn bank_vault_binds_ciphertext_to_org_purpose_and_nacha_key() {
        let v = SealerVault::from_hex(&"12".repeat(32)).unwrap();
        let (org_a, org_b) = (Uuid::new_v4(), Uuid::new_v4());
        let ct = v
            .seal_str(org_a, "nacha_recipient:1", "000987654321")
            .unwrap();
        assert!(!String::from_utf8_lossy(&ct).contains("987654321"));
        assert_eq!(
            v.open_str(org_a, "nacha_recipient:1", &ct).unwrap(),
            "000987654321"
        );
        assert!(v.open_str(org_b, "nacha_recipient:1", &ct).is_err());
        assert!(v.open_str(org_a, "nacha_recipient:2", &ct).is_err());
        let other = SealerVault::from_hex(&"34".repeat(32)).unwrap();
        let err = other.open_str(org_a, "nacha_recipient:1", &ct).unwrap_err();
        assert!(err.to_string().contains("PAYVY_NACHA_KEY"), "{err}");
    }
}
