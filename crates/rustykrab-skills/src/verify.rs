use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use rustykrab_core::Error;

/// Verifies ed25519 signatures on skill packages.
///
/// Every skill loaded from ClawHub (or any external source) must carry
/// a valid signature from a trusted publisher key. This prevents the
/// ClawHavoc class of supply-chain attacks where malicious skills
/// were installed without any integrity verification.
pub struct SkillVerifier {
    trusted_keys: Vec<VerifyingKey>,
}

impl SkillVerifier {
    /// Create a verifier with a set of trusted publisher public keys.
    pub fn new(trusted_keys: Vec<VerifyingKey>) -> Self {
        Self { trusted_keys }
    }

    /// Parse a hex-encoded ed25519 public key and add it to the trust set.
    pub fn add_trusted_key_hex(&mut self, hex_key: &str) -> Result<(), Error> {
        let bytes =
            hex::decode(hex_key).map_err(|e| Error::Config(format!("invalid hex key: {e}")))?;
        let key_bytes: [u8; 32] = bytes
            .try_into()
            .map_err(|_| Error::Config("ed25519 public key must be 32 bytes".into()))?;
        let key = VerifyingKey::from_bytes(&key_bytes)
            .map_err(|e| Error::Config(format!("invalid ed25519 key: {e}")))?;
        self.trusted_keys.push(key);
        Ok(())
    }

    /// Verify that `content` was signed by one of the trusted keys.
    ///
    /// `signature_bytes` should be a 64-byte ed25519 signature.
    pub fn verify(&self, content: &[u8], signature_bytes: &[u8]) -> Result<(), Error> {
        let signature = Signature::from_slice(signature_bytes)
            .map_err(|e| Error::Auth(format!("invalid signature format: {e}")))?;

        for key in &self.trusted_keys {
            if key.verify(content, &signature).is_ok() {
                return Ok(());
            }
        }

        Err(Error::Auth(
            "skill signature does not match any trusted publisher key".into(),
        ))
    }

    /// Convenience: verify a skill manifest + bundled code.
    ///
    /// The signed payload is `manifest_bytes || code_bytes` concatenated.
    pub fn verify_skill_bundle(
        &self,
        manifest_bytes: &[u8],
        code_bytes: &[u8],
        signature_bytes: &[u8],
    ) -> Result<(), Error> {
        let mut payload = Vec::with_capacity(manifest_bytes.len() + code_bytes.len());
        payload.extend_from_slice(manifest_bytes);
        payload.extend_from_slice(code_bytes);
        self.verify(&payload, signature_bytes)
    }

    /// Return how many trusted keys are configured.
    pub fn trusted_key_count(&self) -> usize {
        self.trusted_keys.len()
    }
}

/// Utility: generate a new ed25519 signing keypair (for skill publishers).
pub fn generate_signing_keypair() -> (ed25519_dalek::SigningKey, VerifyingKey) {
    use rand::TryRngCore;
    let mut seed = [0u8; 32];
    rand::rngs::OsRng
        .try_fill_bytes(&mut seed)
        .expect("OS RNG failed");
    let signing_key = ed25519_dalek::SigningKey::from_bytes(&seed);
    let verifying_key = signing_key.verifying_key();
    (signing_key, verifying_key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::Signer;

    // RFC 8032 section 7.1, TEST 1 (empty message) and TEST 2 (one byte).
    // Fixed vectors pin the verifier to the standard across library upgrades:
    // a signature made by any conforming signer must keep verifying.
    const RFC8032: [(&str, &str, &str); 2] = [
        (
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "",
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e06522490155\
             5fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        ),
        (
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "72",
            "92a009a9f0d4cab8720e820b5f642540a2b27b5416503f8fb3762223ebdb69da\
             085ac1e43e15996e458f3613d0f11d8c387b2eaeb4302aeeb00d291612bb0c00",
        ),
    ];

    fn verifier_for(hex_key: &str) -> SkillVerifier {
        let mut v = SkillVerifier::new(Vec::new());
        v.add_trusted_key_hex(hex_key).unwrap();
        v
    }

    #[test]
    fn rfc8032_vectors_verify() {
        for (key, msg, sig) in RFC8032 {
            let v = verifier_for(key);
            let msg = hex::decode(msg).unwrap();
            let sig = hex::decode(sig).unwrap();
            v.verify(&msg, &sig).unwrap();
        }
    }

    #[test]
    fn rfc8032_vectors_reject_tampering_and_other_keys() {
        let (key, msg, sig) = RFC8032[1];
        let msg = hex::decode(msg).unwrap();
        let sig = hex::decode(sig).unwrap();

        // changed content
        assert!(verifier_for(key).verify(b"s", &sig).is_err());
        // one flipped signature bit
        let mut bad = sig.clone();
        bad[0] ^= 1;
        assert!(verifier_for(key).verify(&msg, &bad).is_err());
        // truncated signature
        assert!(verifier_for(key).verify(&msg, &sig[..63]).is_err());
        // a valid signature, but from a key that is not trusted
        assert!(verifier_for(RFC8032[0].0).verify(&msg, &sig).is_err());
        // no trusted keys at all
        assert!(SkillVerifier::new(Vec::new()).verify(&msg, &sig).is_err());
    }

    #[test]
    fn generated_keypair_signs_a_bundle_the_verifier_accepts() {
        let (signing, verifying) = generate_signing_keypair();
        let (other, _) = generate_signing_keypair();
        assert_ne!(signing.to_bytes(), other.to_bytes());

        let v = SkillVerifier::new(vec![verifying]);
        assert_eq!(v.trusted_key_count(), 1);
        let sig = signing.sign(b"manifestcode").to_bytes();
        v.verify_skill_bundle(b"manifest", b"code", &sig).unwrap();
        assert!(v.verify_skill_bundle(b"manifest", b"c0de", &sig).is_err());
        let foreign = other.sign(b"manifestcode").to_bytes();
        assert!(v
            .verify_skill_bundle(b"manifest", b"code", &foreign)
            .is_err());
    }
}
