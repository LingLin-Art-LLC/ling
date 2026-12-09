//! ML-DSA-65 and ML-DSA-87 (FIPS 204, ex-Dilithium) post-quantum digital
//! signatures.
//!
//! Separate from `pq.rs` (key encapsulation) since ML-DSA is a signature
//! scheme, not a KEM. Mirrors `asymmetric::Ed25519Keypair`'s shape so the
//! two can be composed into a hybrid signature by callers.
//!
//! Two parameter sets, same wrapper shape: ML-DSA-65 (NIST security
//! category 3) and ML-DSA-87 (category 5, the highest FIPS 204 defines —
//! larger keys/signatures for a larger security margin; `lingtp://`'s
//! handshake authentication uses -87). Both come from the same `ml-dsa`
//! dependency already pulled in for -65; -87 is just its other type
//! parameter, not a new crate.

use alloc::vec::Vec;
use ml_dsa::{
    EncodedSignature, EncodedVerifyingKey, Keypair, MlDsa65, MlDsa87, Seed, Signature, Signer,
    SigningKey, Verifier, VerifyingKey,
};
use zeroize::Zeroizing;

use crate::rng;

pub struct MlDsa65Keypair {
    signing_key: SigningKey<MlDsa65>,
}

impl MlDsa65Keypair {
    pub fn generate() -> Self {
        // ML-DSA keygen expands a 32-byte seed ξ; draw it from the crate RNG
        // (same as the crate's own `generate()`, minus the getrandom dependency).
        Self::from_seed(rng::random_bytes::<32>())
    }

    pub fn from_seed(seed: [u8; 32]) -> Self {
        let seed: Seed = seed.into();
        Self { signing_key: SigningKey::<MlDsa65>::from_seed(&seed) }
    }

    pub fn public_key(&self) -> Vec<u8> {
        self.signing_key.verifying_key().encode().to_vec()
    }

    pub fn sign(&self, msg: &[u8]) -> Vec<u8> {
        self.signing_key.sign(msg).encode().to_vec()
    }

    pub fn verify(pubkey: &[u8], msg: &[u8], sig: &[u8]) -> Result<(), &'static str> {
        let vk_enc =
            EncodedVerifyingKey::<MlDsa65>::try_from(pubkey).map_err(|_| "invalid pubkey")?;
        let vk = VerifyingKey::<MlDsa65>::decode(&vk_enc);

        let sig_enc =
            EncodedSignature::<MlDsa65>::try_from(sig).map_err(|_| "invalid signature")?;
        let signature = Signature::<MlDsa65>::decode(&sig_enc).ok_or("invalid signature")?;

        vk.verify(msg, &signature).map_err(|_| "signature invalid")
    }

    pub fn to_bytes(&self) -> Zeroizing<[u8; 32]> {
        let seed: Seed = self.signing_key.to_seed();
        Zeroizing::new(seed.into())
    }
}

pub struct MlDsa87Keypair {
    signing_key: SigningKey<MlDsa87>,
}

impl MlDsa87Keypair {
    pub fn generate() -> Self {
        // ML-DSA keygen expands a 32-byte seed ξ; draw it from the crate RNG
        // (same as the crate's own `generate()`, minus the getrandom dependency).
        Self::from_seed(rng::random_bytes::<32>())
    }

    pub fn from_seed(seed: [u8; 32]) -> Self {
        let seed: Seed = seed.into();
        Self { signing_key: SigningKey::<MlDsa87>::from_seed(&seed) }
    }

    pub fn public_key(&self) -> Vec<u8> {
        self.signing_key.verifying_key().encode().to_vec()
    }

    pub fn sign(&self, msg: &[u8]) -> Vec<u8> {
        self.signing_key.sign(msg).encode().to_vec()
    }

    pub fn verify(pubkey: &[u8], msg: &[u8], sig: &[u8]) -> Result<(), &'static str> {
        let vk_enc =
            EncodedVerifyingKey::<MlDsa87>::try_from(pubkey).map_err(|_| "invalid pubkey")?;
        let vk = VerifyingKey::<MlDsa87>::decode(&vk_enc);

        let sig_enc =
            EncodedSignature::<MlDsa87>::try_from(sig).map_err(|_| "invalid signature")?;
        let signature = Signature::<MlDsa87>::decode(&sig_enc).ok_or("invalid signature")?;

        vk.verify(msg, &signature).map_err(|_| "signature invalid")
    }

    pub fn to_bytes(&self) -> Zeroizing<[u8; 32]> {
        let seed: Seed = self.signing_key.to_seed();
        Zeroizing::new(seed.into())
    }
}

/// SLH-DSA-SHAKE-256s (FIPS 205, ex-SPHINCS+): a *stateless hash-based*
/// signature, NIST category 5. Its security rests only on SHAKE256 behaving
/// like a hash function — no lattice (or any other structured) assumption — so
/// a signature that pairs it with ML-DSA-87 (verify both) stays sound if either
/// family is ever broken. Signatures are large (29 792 bytes) and signing is
/// slow (seconds), which suits rare, long-lived signatures such as release
/// manifests, not traffic. Stateless: unlike XMSS / XMSS^MT there is no one-time
/// key index to track, so an offline key restored from backup can't be misused
/// into a forgery by signing twice from the same state.
pub struct SlhDsa256sKeypair {
    signing_key: slh_dsa::SigningKey<slh_dsa::Shake256s>,
}

impl SlhDsa256sKeypair {
    /// Deterministic from a 32-byte seed: FIPS 205's three n-byte keygen inputs
    /// (SK.seed, SK.prf, PK.seed) are SHAKE256("LW1/slh-dsa-256s/keygen" ‖ seed)
    /// read out to 96 bytes.
    pub fn from_seed(seed: [u8; 32]) -> Self {
        use sha3::digest::{ExtendableOutput, Update, XofReader};
        let mut xof = sha3::Shake256::default();
        xof.update(b"LW1/slh-dsa-256s/keygen");
        xof.update(&seed);
        let mut out = Zeroizing::new([0u8; 96]);
        xof.finalize_xof().read(&mut out[..]);
        let signing_key = slh_dsa::SigningKey::<slh_dsa::Shake256s>::slh_keygen_internal(&out[0..32], &out[32..64], &out[64..96]);
        Self { signing_key }
    }

    pub fn generate() -> Self {
        Self::from_seed(rng::random_bytes::<32>())
    }

    /// Verifying key, 64 bytes.
    pub fn public_key(&self) -> Vec<u8> {
        let vk: &slh_dsa::VerifyingKey<slh_dsa::Shake256s> = self.signing_key.as_ref();
        vk.to_bytes().as_slice().to_vec()
    }

    /// Deterministic FIPS 205 signature over `msg` with context string `ctx`
    /// (at most 255 bytes, binding the signature to one use).
    pub fn sign(&self, msg: &[u8], ctx: &[u8]) -> Result<Vec<u8>, &'static str> {
        self.signing_key
            .try_sign_with_context(msg, ctx, None)
            .map(|s| s.to_bytes().as_slice().to_vec())
            .map_err(|_| "context too long")
    }

    pub fn verify(pubkey: &[u8], msg: &[u8], ctx: &[u8], sig: &[u8]) -> Result<(), &'static str> {
        let vk = slh_dsa::VerifyingKey::<slh_dsa::Shake256s>::try_from(pubkey).map_err(|_| "invalid pubkey")?;
        let sig = slh_dsa::Signature::<slh_dsa::Shake256s>::try_from(sig).map_err(|_| "invalid signature")?;
        vk.try_verify_with_context(msg, ctx, &sig).map_err(|_| "signature invalid")
    }
}

#[cfg(test)]
mod slh_tests {
    use super::SlhDsa256sKeypair;

    #[test]
    fn slh_dsa_256s_roundtrip_and_rejects() {
        let kp = SlhDsa256sKeypair::from_seed([7u8; 32]);
        let pk = kp.public_key();
        assert_eq!(pk.len(), 64);
        let sig = kp.sign(b"release sums", b"LW1/release-sums").unwrap();
        assert_eq!(sig.len(), 29792);
        assert!(SlhDsa256sKeypair::verify(&pk, b"release sums", b"LW1/release-sums", &sig).is_ok());
        // wrong message, wrong context, tampered signature, other key: all refused
        assert!(SlhDsa256sKeypair::verify(&pk, b"release sumz", b"LW1/release-sums", &sig).is_err());
        assert!(SlhDsa256sKeypair::verify(&pk, b"release sums", b"LW1/other", &sig).is_err());
        let mut bad = sig.clone();
        bad[100] ^= 1;
        assert!(SlhDsa256sKeypair::verify(&pk, b"release sums", b"LW1/release-sums", &bad).is_err());
        let other = SlhDsa256sKeypair::from_seed([8u8; 32]).public_key();
        assert!(SlhDsa256sKeypair::verify(&other, b"release sums", b"LW1/release-sums", &sig).is_err());
        // deterministic: same seed, same key and signature
        assert_eq!(SlhDsa256sKeypair::from_seed([7u8; 32]).public_key(), pk);
    }
}
