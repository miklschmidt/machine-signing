//! TPM 2.0 backend (Linux).
//!
//! The key is an unrestricted ECDSA P-256 signing key under the owner
//! hierarchy's ECC P-256 storage primary. The primary is deterministic, so it
//! is recreated on each use instead of being made persistent. The blob holds
//! the marshalled public area and the TPM-encrypted private area. It is only
//! usable on the TPM that created it.

use anyhow::{Context as _, Result, anyhow, bail};
use p256::ecdsa::Signature;
use p256::elliptic_curve::sec1::ToEncodedPoint as _;
use ssh_key::sha2::{Digest as _, Sha256};
use std::str::FromStr;
use tss_esapi::{
    Context, TctiNameConf, WrapperErrorKind,
    attributes::ObjectAttributesBuilder,
    constants::tss::{TPM2_RH_NULL, TPM2_ST_HASHCHECK},
    handles::KeyHandle,
    interface_types::{
        algorithm::{EccSchemeAlgorithm, HashingAlgorithm, PublicAlgorithm},
        ecc::EccCurve,
        resource_handles::Hierarchy,
    },
    structures::{
        Digest, EccParameter, EccPoint, EccScheme, HashScheme, KeyDerivationFunctionScheme,
        Private, Public, PublicBuilder, PublicEccParametersBuilder, SignatureScheme,
        SymmetricDefinitionObject,
    },
    traits::{Marshall, UnMarshall},
    tss2_esys::TPMT_TK_HASHCHECK,
    utils::PublicKey,
};

const DEFAULT_DEVICE: &str = "/dev/tpmrm0";

pub fn generate(touch_id: bool) -> Result<Vec<u8>> {
    anyhow::ensure!(!touch_id, "a TPM key cannot ask for Touch ID");
    let mut ctx = connect()?;
    let created = ctx.execute_with_nullauth_session(|ctx| {
        let primary = ctx.create_primary(
            Hierarchy::Owner,
            storage_template()?,
            None,
            None,
            None,
            None,
        )?;
        let created = ctx.create(
            primary.key_handle,
            signing_template()?,
            None,
            None,
            None,
            None,
        );
        ctx.flush_context(primary.key_handle.into())?;
        created
    })?;
    encode_blob(&created.out_public, &created.out_private)
}

/// A TPM key never asks for Touch ID.
pub fn needs_touch_id(_blob: &[u8]) -> Result<bool> {
    Ok(false)
}

pub fn public_key(blob: &[u8]) -> Result<Vec<u8>> {
    let (public, _) = decode_blob(blob)?;
    match PublicKey::try_from(public)? {
        PublicKey::Ecc { x, y } => {
            let mut sec1 = vec![0x04];
            sec1.extend(field_bytes(&x)?);
            sec1.extend(field_bytes(&y)?);
            Ok(sec1)
        }
        PublicKey::Rsa(_) => bail!("the key file holds an RSA key, not a P-256 key"),
    }
}

pub fn sign(blob: &[u8], data: &[u8]) -> Result<Signature> {
    let (public, private) = decode_blob(blob)?;
    let digest = Digest::try_from(Sha256::digest(data).to_vec())?;
    let mut ctx = connect()?;
    let signature = ctx.execute_with_nullauth_session(|ctx| -> Result<_> {
        let primary = ctx.create_primary(
            Hierarchy::Owner,
            storage_template()?,
            None,
            None,
            None,
            None,
        )?;
        let key = ctx.load(primary.key_handle, private, public);
        ctx.flush_context(primary.key_handle.into())?;
        let key: KeyHandle = key.map_err(|err| {
            anyhow!(
                "the TPM refused the saved key ({err}). If the TPM was cleared or the key file \
                 comes from another machine, delete the key file and run `machine-signing init` \
                 to create a new key"
            )
        })?;
        let ticket = TPMT_TK_HASHCHECK {
            tag: TPM2_ST_HASHCHECK,
            hierarchy: TPM2_RH_NULL,
            digest: Default::default(),
        };
        let signature = ctx.sign(key, digest, SignatureScheme::Null, ticket.try_into()?);
        ctx.flush_context(key.into())?;
        Ok(signature?)
    })?;
    let tss_esapi::structures::Signature::EcDsa(ecc) = signature else {
        bail!("the TPM returned a signature that is not ECDSA");
    };
    let r = field_bytes(ecc.signature_r().value())?;
    let s = field_bytes(ecc.signature_s().value())?;
    Ok(Signature::from_scalars(r, s)?)
}

pub fn generate_agreement(touch_id: bool) -> Result<Vec<u8>> {
    anyhow::ensure!(!touch_id, "a TPM key cannot ask for Touch ID");
    let mut ctx = connect()?;
    let created = ctx.execute_with_nullauth_session(|ctx| {
        let primary = ctx.create_primary(
            Hierarchy::Owner,
            storage_template()?,
            None,
            None,
            None,
            None,
        )?;
        let created = ctx.create(
            primary.key_handle,
            agreement_template()?,
            None,
            None,
            None,
            None,
        );
        ctx.flush_context(primary.key_handle.into())?;
        created
    })?;
    encode_blob(&created.out_public, &created.out_private)
}

pub fn agreement_public_key(blob: &[u8]) -> Result<Vec<u8>> {
    public_key(blob)
}

/// Computes the 32-byte P-256 ECDH shared secret with a 65-byte uncompressed SEC1 peer public key.
pub fn ecdh(blob: &[u8], peer_sec1: &[u8]) -> Result<[u8; 32]> {
    let (public, private) = decode_blob(blob)?;
    let peer = p256::PublicKey::from_sec1_bytes(peer_sec1)
        .map_err(|_| anyhow!("peer public key is not a valid P-256 point"))?;
    let encoded = peer.to_encoded_point(false);
    let x = encoded
        .x()
        .context("peer public key is missing X coordinate")?;
    let y = encoded
        .y()
        .context("peer public key is missing Y coordinate")?;
    let peer_point = EccPoint::new(
        EccParameter::try_from(x.as_slice().to_vec())?,
        EccParameter::try_from(y.as_slice().to_vec())?,
    );

    let mut ctx = connect()?;
    let z_point = ctx.execute_with_nullauth_session(|ctx| -> Result<_> {
        let primary = ctx.create_primary(
            Hierarchy::Owner,
            storage_template()?,
            None,
            None,
            None,
            None,
        )?;
        let key = ctx.load(primary.key_handle, private, public);
        ctx.flush_context(primary.key_handle.into())?;
        let key: KeyHandle = key.map_err(|err| {
            anyhow!(
                "the TPM refused the saved age key ({err}). If the TPM was cleared or the \
                 identity comes from another machine, it cannot decrypt here"
            )
        })?;
        let shared = ctx.ecdh_z_gen(key, peer_point);
        ctx.flush_context(key.into())?;
        Ok(shared?)
    })?;
    Ok(field_bytes(z_point.x().value())?.into())
}

fn connect() -> Result<Context> {
    // TPM2TOOLS_TCTI or TCTI selects another TPM, for example a software TPM.
    match TctiNameConf::from_environment_variable() {
        Ok(tcti) => {
            let raw = std::env::var("TPM2TOOLS_TCTI")
                .or_else(|_| std::env::var("TCTI"))
                .unwrap_or_else(|_| format!("{tcti:?}"));
            if let Some(path) = raw.strip_prefix("device:").filter(|p| !p.is_empty()) {
                check_device(path)?;
            }
            return Context::new(tcti)
                .map_err(|err| anyhow!("cannot connect to the TPM ({raw}): {err}"));
        }
        Err(tss_esapi::Error::WrapperError(WrapperErrorKind::ParamsMissing)) => {}
        Err(err) => {
            bail!("TPM2TOOLS_TCTI or TCTI is not a valid TCTI configuration: {err}");
        }
    }
    check_device(DEFAULT_DEVICE)?;
    let tcti = TctiNameConf::from_str(&format!("device:{DEFAULT_DEVICE}"))?;
    Context::new(tcti)
        .map_err(|err| anyhow!("cannot connect to the TPM at {DEFAULT_DEVICE}: {err}"))
}

fn check_device(path: &str) -> Result<()> {
    if let Err(io) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
    {
        if io.kind() == std::io::ErrorKind::PermissionDenied {
            bail!(
                "cannot open {path}: permission denied.\n\
                 Add your user to the tss group, then log in again:\n  sudo usermod -aG tss $USER"
            );
        }
        bail!("cannot open {path}: {io}. machine-signing needs a TPM 2.0 on Linux");
    }
    Ok(())
}

/// The ECC P-256 storage root key template from the TCG provisioning guidance.
fn storage_template() -> tss_esapi::Result<Public> {
    let attributes = ObjectAttributesBuilder::new()
        .with_fixed_tpm(true)
        .with_fixed_parent(true)
        .with_sensitive_data_origin(true)
        .with_user_with_auth(true)
        .with_no_da(true)
        .with_restricted(true)
        .with_decrypt(true)
        .build()?;
    PublicBuilder::new()
        .with_public_algorithm(PublicAlgorithm::Ecc)
        .with_name_hashing_algorithm(HashingAlgorithm::Sha256)
        .with_object_attributes(attributes)
        .with_ecc_parameters(
            PublicEccParametersBuilder::new_restricted_decryption_key(
                SymmetricDefinitionObject::AES_128_CFB,
                EccCurve::NistP256,
            )
            .build()?,
        )
        .with_ecc_unique_identifier(EccPoint::default())
        .build()
}

fn signing_template() -> tss_esapi::Result<Public> {
    let attributes = ObjectAttributesBuilder::new()
        .with_fixed_tpm(true)
        .with_fixed_parent(true)
        .with_sensitive_data_origin(true)
        .with_user_with_auth(true)
        .with_no_da(true)
        .with_sign_encrypt(true)
        .build()?;
    let scheme = EccScheme::create(
        EccSchemeAlgorithm::EcDsa,
        Some(HashingAlgorithm::Sha256),
        None,
    )?;
    PublicBuilder::new()
        .with_public_algorithm(PublicAlgorithm::Ecc)
        .with_name_hashing_algorithm(HashingAlgorithm::Sha256)
        .with_object_attributes(attributes)
        .with_ecc_parameters(
            PublicEccParametersBuilder::new_unrestricted_signing_key(scheme, EccCurve::NistP256)
                .build()?,
        )
        .with_ecc_unique_identifier(EccPoint::default())
        .build()
}

fn agreement_template() -> tss_esapi::Result<Public> {
    let attributes = ObjectAttributesBuilder::new()
        .with_fixed_tpm(true)
        .with_fixed_parent(true)
        .with_sensitive_data_origin(true)
        .with_user_with_auth(true)
        .with_no_da(true)
        .with_decrypt(true)
        .with_sign_encrypt(false)
        .with_restricted(false)
        .build()?;
    let ecc_params = PublicEccParametersBuilder::new()
        .with_ecc_scheme(EccScheme::EcDh(HashScheme::new(HashingAlgorithm::Sha256)))
        .with_curve(EccCurve::NistP256)
        .with_is_signing_key(false)
        .with_is_decryption_key(true)
        .with_restricted(false)
        .with_key_derivation_function_scheme(KeyDerivationFunctionScheme::Null)
        .build()?;
    PublicBuilder::new()
        .with_public_algorithm(PublicAlgorithm::Ecc)
        .with_name_hashing_algorithm(HashingAlgorithm::Sha256)
        .with_object_attributes(attributes)
        .with_ecc_parameters(ecc_params)
        .with_ecc_unique_identifier(EccPoint::default())
        .build()
}

/// Blob layout: u16 big-endian length of the marshalled public area, the public area, then the private area.
fn encode_blob(public: &Public, private: &Private) -> Result<Vec<u8>> {
    let public = public.marshall()?;
    let mut blob = u16::try_from(public.len())?.to_be_bytes().to_vec();
    blob.extend(public);
    blob.extend(private.value());
    Ok(blob)
}

fn decode_blob(blob: &[u8]) -> Result<(Public, Private)> {
    let malformed = || anyhow!("the key file is damaged");
    let (len, rest) = blob.split_first_chunk::<2>().ok_or_else(malformed)?;
    let len = usize::from(u16::from_be_bytes(*len));
    if rest.len() < len {
        return Err(malformed());
    }
    let (public, private) = rest.split_at(len);
    Ok((
        Public::unmarshall(public).map_err(|_| malformed())?,
        Private::try_from(private.to_vec()).map_err(|_| malformed())?,
    ))
}

/// Left-pads a big-endian TPM value to the 32 bytes of a P-256 field element.
fn field_bytes(bytes: &[u8]) -> Result<p256::FieldBytes> {
    let mut out = p256::FieldBytes::default();
    let Some(start) = out.len().checked_sub(bytes.len()) else {
        bail!(
            "the TPM returned a {}-byte value where P-256 has 32 bytes",
            bytes.len()
        );
    };
    out[start..].copy_from_slice(bytes);
    Ok(out)
}
