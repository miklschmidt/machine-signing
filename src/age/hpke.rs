//! RFC 9180 HPKE Base Mode for C2SP `p256tag` age stanzas.
//!
//! Parameters (per https://c2sp.org/age#p256tag-recipient-stanza):
//! - KEM:  DHKEM(P-256, HKDF-SHA256) (0x0010)
//! - KDF:  HKDF-SHA256 (0x0001)
//! - AEAD: ChaCha20Poly1305 (0x0003)
//! - info: `"age-encryption.org/p256tag"`
//! - aad:  `""` (empty)

use anyhow::{Result, anyhow, bail};
use chacha20poly1305::{
    ChaCha20Poly1305,
    aead::{Aead, KeyInit, Payload},
};
use hkdf::Hkdf;
use p256::ecdh::diffie_hellman;
use p256::elliptic_curve::sec1::ToEncodedPoint as _;
use p256::{PublicKey, SecretKey};
use sha2::{Digest as _, Sha256};

pub(super) const P256TAG_STANZA: &str = "p256tag";
pub(super) const P256TAG_INFO: &[u8] = b"age-encryption.org/p256tag";

const KEM_SUITE_ID: &[u8] = b"KEM\x00\x10";
const HPKE_SUITE_ID: &[u8] = b"HPKE\x00\x10\x00\x01\x00\x03";

pub(super) fn compressed_sec1(pk: &PublicKey) -> [u8; 33] {
    let encoded = pk.to_encoded_point(true);
    let mut out = [0u8; 33];
    out.copy_from_slice(encoded.as_bytes());
    out
}

pub(super) fn uncompressed_sec1(pk: &PublicKey) -> [u8; 65] {
    let encoded = pk.to_encoded_point(false);
    let mut out = [0u8; 65];
    out.copy_from_slice(encoded.as_bytes());
    out
}

/// Computes the 4-byte C2SP `p256tag` stanza tag:
/// `HKDF-Extract-SHA-256(ikm = enc || SHA-256(recipient_compressed)[:4], salt = "age-encryption.org/p256tag")[:4]`
pub(super) fn compute_tag(enc: &[u8; 65], recipient_compressed: &[u8; 33]) -> [u8; 4] {
    let recip_hash = Sha256::digest(recipient_compressed);
    let mut ikm = [0u8; 69];
    ikm[..65].copy_from_slice(enc);
    ikm[65..].copy_from_slice(&recip_hash[..4]);
    let (prk, _) = Hkdf::<Sha256>::extract(Some(P256TAG_INFO), &ikm);
    let mut tag = [0u8; 4];
    tag.copy_from_slice(&prk[..4]);
    tag
}

fn labeled_extract(suite_id: &[u8], salt: &[u8], label: &[u8], ikm: &[u8]) -> [u8; 32] {
    let mut labeled_ikm = Vec::with_capacity(7 + suite_id.len() + label.len() + ikm.len());
    labeled_ikm.extend_from_slice(b"HPKE-v1");
    labeled_ikm.extend_from_slice(suite_id);
    labeled_ikm.extend_from_slice(label);
    labeled_ikm.extend_from_slice(ikm);
    let (prk, _) = Hkdf::<Sha256>::extract(Some(salt), &labeled_ikm);
    prk.into()
}

fn labeled_expand(suite_id: &[u8], prk: &[u8; 32], label: &[u8], info: &[u8], out: &mut [u8]) {
    let len = u16::try_from(out.len()).expect("HPKE expand length fits in u16");
    let mut labeled_info = Vec::with_capacity(2 + 7 + suite_id.len() + label.len() + info.len());
    labeled_info.extend_from_slice(&len.to_be_bytes());
    labeled_info.extend_from_slice(b"HPKE-v1");
    labeled_info.extend_from_slice(suite_id);
    labeled_info.extend_from_slice(label);
    labeled_info.extend_from_slice(info);
    Hkdf::<Sha256>::from_prk(prk)
        .expect("32-byte PRK is valid for HKDF-SHA256")
        .expand(&labeled_info, out)
        .expect("HPKE expand length is valid");
}

fn extract_and_expand(dh: &[u8; 32], enc: &[u8; 65], pk_r: &[u8; 65]) -> [u8; 32] {
    let eae_prk = labeled_extract(KEM_SUITE_ID, b"", b"eae_prk", dh);
    let mut kem_context = [0u8; 130];
    kem_context[..65].copy_from_slice(enc);
    kem_context[65..].copy_from_slice(pk_r);
    let mut shared_secret = [0u8; 32];
    labeled_expand(
        KEM_SUITE_ID,
        &eae_prk,
        b"shared_secret",
        &kem_context,
        &mut shared_secret,
    );
    shared_secret
}

fn key_schedule(shared_secret: &[u8; 32], info: &[u8]) -> ([u8; 32], [u8; 12]) {
    let psk_id_hash = labeled_extract(HPKE_SUITE_ID, b"", b"psk_id_hash", b"");
    let info_hash = labeled_extract(HPKE_SUITE_ID, b"", b"info_hash", info);

    let mut ks_context = [0u8; 65];
    ks_context[0] = 0x00; // mode_base
    ks_context[1..33].copy_from_slice(&psk_id_hash);
    ks_context[33..65].copy_from_slice(&info_hash);

    let secret = labeled_extract(HPKE_SUITE_ID, shared_secret, b"secret", b"");
    let mut key = [0u8; 32];
    labeled_expand(HPKE_SUITE_ID, &secret, b"key", &ks_context, &mut key);
    let mut base_nonce = [0u8; 12];
    labeled_expand(
        HPKE_SUITE_ID,
        &secret,
        b"base_nonce",
        &ks_context,
        &mut base_nonce,
    );
    (key, base_nonce)
}

/// RFC 9180 `SealBase` using a caller-supplied ephemeral key (for testing and wrapping).
fn seal_base_with_ephemeral(
    pk_r: &PublicKey,
    sk_e: &SecretKey,
    info: &[u8],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<([u8; 65], Vec<u8>)> {
    let pk_e = sk_e.public_key();
    let enc = uncompressed_sec1(&pk_e);
    let pk_r_bytes = uncompressed_sec1(pk_r);

    let shared = diffie_hellman(sk_e.to_nonzero_scalar(), pk_r.as_affine());
    let dh: [u8; 32] = (*shared.raw_secret_bytes()).into();

    let shared_secret = extract_and_expand(&dh, &enc, &pk_r_bytes);
    let (key, nonce) = key_schedule(&shared_secret, info);
    let cipher = ChaCha20Poly1305::new((&key).into());
    let ciphertext = cipher
        .encrypt(
            (&nonce).into(),
            Payload {
                msg: plaintext,
                aad,
            },
        )
        .map_err(|_| anyhow!("HPKE ChaCha20Poly1305 encryption failed"))?;
    Ok((enc, ciphertext))
}

/// RFC 9180 `OpenBase` given the raw 32-byte P-256 ECDH shared secret computed by hardware (or software).
fn open_base_with_dh(
    dh: &[u8; 32],
    enc: &[u8; 65],
    pk_r: &PublicKey,
    info: &[u8],
    aad: &[u8],
    ciphertext: &[u8],
) -> Result<Vec<u8>> {
    let pk_r_bytes = uncompressed_sec1(pk_r);
    let shared_secret = extract_and_expand(dh, enc, &pk_r_bytes);
    let (key, nonce) = key_schedule(&shared_secret, info);
    let cipher = ChaCha20Poly1305::new((&key).into());
    cipher
        .decrypt(
            (&nonce).into(),
            Payload {
                msg: ciphertext,
                aad,
            },
        )
        .map_err(|_| anyhow!("HPKE ChaCha20Poly1305 decryption failed"))
}

/// Wraps a 16-byte age file key into a `p256tag` stanza tuple `(tag, enc, body)`.
pub(super) fn seal_p256tag(
    recipient: &PublicKey,
    file_key: &[u8; 16],
) -> Result<([u8; 4], [u8; 65], [u8; 32])> {
    let sk_e = SecretKey::random(&mut rand_core::OsRng);
    let (enc, ct) = seal_base_with_ephemeral(recipient, &sk_e, P256TAG_INFO, b"", file_key)?;
    let body: [u8; 32] = ct
        .try_into()
        .map_err(|_| anyhow!("HPKE ciphertext for 16-byte file key was not 32 bytes"))?;
    let tag = compute_tag(&enc, &compressed_sec1(recipient));
    Ok((tag, enc, body))
}

/// Unwraps a 32-byte `p256tag` stanza body using the hardware-computed 32-byte ECDH shared secret.
pub(super) fn open_p256tag(
    dh: &[u8; 32],
    enc: &[u8; 65],
    recipient: &PublicKey,
    body: &[u8; 32],
) -> Result<[u8; 16]> {
    let plaintext = open_base_with_dh(dh, enc, recipient, P256TAG_INFO, b"", body)?;
    if plaintext.len() != 16 {
        bail!(
            "unwrapped age file key was {} bytes, expected 16",
            plaintext.len()
        );
    }
    let mut file_key = [0u8; 16];
    file_key.copy_from_slice(&plaintext);
    Ok(file_key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdh::diffie_hellman;

    fn hex(s: &str) -> Vec<u8> {
        let s: String = s.chars().filter(|c| !c.is_whitespace()).collect();
        assert_eq!(s.len() % 2, 0);
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    /// Verifies DHKEM(P-256, HKDF-SHA256) key encoding and SealBase/OpenBase round-trip using
    /// keys from RFC 9180 Appendix A.3.1.
    #[test]
    fn dhkem_p256_matches_rfc_9180_appendix_a31() {
        let sk_e_bytes = hex("4995788ef4b9d6132b249ce59a77281493eb39af373d236a1fe415cb0c2d7beb");
        let sk_r_bytes = hex("f3ce7fdae57e1a310d87ab67bbe6f81824e278e498f60d2057b63090c66f9874");
        let expected_enc = hex(
            "04a92719c6195d5085104f469a8b9814d5838ff72b60501e2c4466e5e67b325a\
             c98536d7b61a1af4b78e5b7f951c0900be863c403ce65c9bfcb9382657222d18c4",
        );
        let sk_e = SecretKey::from_slice(&sk_e_bytes).unwrap();
        let sk_r = SecretKey::from_slice(&sk_r_bytes).unwrap();
        let enc = uncompressed_sec1(&sk_e.public_key());
        assert_eq!(enc.as_slice(), expected_enc.as_slice());

        let pk_r = sk_r.public_key();
        let plaintext = b"Beauty is truth, truth beauty";
        let info = b"HPKE self test";
        let aad = b"additional data";
        let (enc_out, ct) = seal_base_with_ephemeral(&pk_r, &sk_e, info, aad, plaintext).unwrap();
        assert_eq!(enc_out, enc);

        let dh: [u8; 32] =
            (*diffie_hellman(sk_r.to_nonzero_scalar(), sk_e.public_key().as_affine())
                .raw_secret_bytes())
            .into();
        let opened = open_base_with_dh(&dh, &enc_out, &pk_r, info, aad, &ct).unwrap();
        assert_eq!(opened, plaintext);
    }

    #[test]
    fn p256tag_round_trip_and_tag_verification() {
        let sk_r = SecretKey::random(&mut rand_core::OsRng);
        let pk_r = sk_r.public_key();
        let file_key = [0x42u8; 16];

        let (tag, enc, body) = seal_p256tag(&pk_r, &file_key).unwrap();
        assert_eq!(tag, compute_tag(&enc, &compressed_sec1(&pk_r)));

        let peer = PublicKey::from_sec1_bytes(&enc).unwrap();
        let dh: [u8; 32] =
            (*diffie_hellman(sk_r.to_nonzero_scalar(), peer.as_affine()).raw_secret_bytes()).into();
        let unwrapped = open_p256tag(&dh, &enc, &pk_r, &body).unwrap();
        assert_eq!(unwrapped, file_key);

        // Tampering with ciphertext fails authentication.
        let mut tampered = body;
        tampered[0] ^= 1;
        assert!(open_p256tag(&dh, &enc, &pk_r, &tampered).is_err());
    }

    /// Cross-checks our RFC 9180 HPKE implementation in both directions against the independent
    /// `age-core` + `hpke` crate implementation of `DHKEM(P-256, HKDF-SHA256)` + `ChaCha20Poly1305`.
    #[test]
    fn interoperates_with_age_core_hpke() {
        use age_core::primitives::{hpke_open, hpke_seal};
        use hpke::{Deserializable as _, Serializable as _, kem::DhP256HkdfSha256};

        let sk_r = SecretKey::random(&mut rand_core::OsRng);
        let pk_r = sk_r.public_key();
        let file_key = [0x99u8; 16];

        let hpke_sk_r =
            <DhP256HkdfSha256 as hpke::Kem>::PrivateKey::from_bytes(&sk_r.to_bytes()).unwrap();
        let hpke_pk_r =
            <DhP256HkdfSha256 as hpke::Kem>::PublicKey::from_bytes(&uncompressed_sec1(&pk_r))
                .unwrap();

        // Direction 1: we seal, independent `age_core::primitives::hpke_open` opens.
        let (_tag, enc, body) = seal_p256tag(&pk_r, &file_key).unwrap();
        let encapped = <DhP256HkdfSha256 as hpke::Kem>::EncappedKey::from_bytes(&enc).unwrap();
        let opened_by_age_core =
            hpke_open::<DhP256HkdfSha256>(&encapped, &hpke_sk_r, P256TAG_INFO, &body).unwrap();
        assert_eq!(opened_by_age_core.as_slice(), &file_key);

        // Direction 2: independent `age_core::primitives::hpke_seal` seals, we open via raw ECDH.
        let (encapped2, ct2) = hpke_seal::<DhP256HkdfSha256, _>(
            &hpke_pk_r,
            P256TAG_INFO,
            &file_key,
            &mut rand_core::OsRng,
        );
        let enc2: [u8; 65] = encapped2.to_bytes().as_slice().try_into().unwrap();
        let body2: [u8; 32] = ct2.try_into().unwrap();
        let peer2 = PublicKey::from_sec1_bytes(&enc2).unwrap();
        let dh2: [u8; 32] = (*diffie_hellman(sk_r.to_nonzero_scalar(), peer2.as_affine())
            .raw_secret_bytes())
        .into();
        let opened_by_us = open_p256tag(&dh2, &enc2, &pk_r, &body2).unwrap();
        assert_eq!(opened_by_us, file_key);
    }
}
