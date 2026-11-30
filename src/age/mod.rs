//! `age-plugin-machine`: hardware-backed age plugin using C2SP `p256tag` HPKE stanzas.
//!
//! Works with SOPS and `age` on Linux (TPM 2.0) and macOS (Apple silicon Secure Enclave)
//! without storing plaintext private keys on disk.

pub mod hpke;

use crate::key::{AgreementKey, HARDWARE, HardwareKind};
use age_core::format::{FileKey, Stanza};
use age_core::primitives::{bech32_decode, bech32_encode};
use age_core::secrecy::ExposeSecret as _;
use age_plugin::{Callbacks, PluginHandler, identity, recipient};
use anyhow::{Context as _, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use bech32::Hrp;
use p256::PublicKey;
use std::collections::{HashMap, HashSet};
use std::io;

pub const PLUGIN_NAME: &str = "machine";
pub const TAG_PLUGIN_NAME: &str = "tag";

const MACHINE_RECIPIENT_HRP: &str = "age1machine";
const TAG_RECIPIENT_HRP: &str = "age1tag";
const MACHINE_IDENTITY_HRP: &str = "AGE-PLUGIN-MACHINE-";

/// Which recipient prefix to output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecipientKind {
    /// `age1machine1...` — plugin recipient that works with SOPS today.
    Machine,
    /// `age1tag1...` — C2SP standardized `p256tag` recipient.
    Tag,
}

/// Public key recipient for `p256tag` encryption.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recipient {
    pub public: PublicKey,
}

impl Recipient {
    /// Parses a 33-byte compressed SEC1 P-256 point.
    pub fn from_compressed_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != 33 || !matches!(bytes[0], 0x02 | 0x03) {
            bail!(
                "invalid recipient: expected a 33-byte compressed P-256 public key, got {} bytes",
                bytes.len()
            );
        }
        let public = PublicKey::from_sec1_bytes(bytes)
            .map_err(|_| anyhow!("invalid recipient: not a valid P-256 public key"))?;
        Ok(Self { public })
    }

    pub fn encode(&self, kind: RecipientKind) -> String {
        let hrp = match kind {
            RecipientKind::Machine => Hrp::parse_unchecked(MACHINE_RECIPIENT_HRP),
            RecipientKind::Tag => Hrp::parse_unchecked(TAG_RECIPIENT_HRP),
        };
        bech32_encode(hrp, &hpke::compressed_sec1(&self.public))
    }

    pub fn parse_str(s: &str) -> Result<Self> {
        let s = s.trim();
        let bytes: Vec<u8> = bech32_decode(
            s,
            |err| anyhow!("invalid Bech32 recipient: {err}"),
            |hrp| {
                let lower = hrp.as_str().to_ascii_lowercase();
                if lower == MACHINE_RECIPIENT_HRP || lower == TAG_RECIPIENT_HRP {
                    Ok(())
                } else {
                    Err(anyhow!("unsupported recipient prefix: {lower}"))
                }
            },
            |_, iter| Ok(iter.collect()),
        )?;
        Self::from_compressed_bytes(&bytes)
    }
}

/// Hardware-backed age identity.
///
/// Binary payload inside `AGE-PLUGIN-MACHINE-1...`:
/// `[hardware_kind: u8] || [compressed_p256_pubkey: 33 bytes] || [hardware_wrapped_blob...]`
///
/// Embedding the 33-byte public key lets `recipients`, encryption (`add-identity`), and `p256tag`
/// stanza matching run completely offline without touching the TPM or Secure Enclave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub hardware: HardwareKind,
    pub public: PublicKey,
    pub blob: Vec<u8>,
}

impl Identity {
    /// Generates a new hardware-backed key-agreement identity on this machine.
    pub fn generate(touch_id: bool) -> Result<Self> {
        if touch_id && cfg!(target_os = "linux") {
            bail!(
                "--touch-id needs the Secure Enclave of a Mac. A {HARDWARE} key cannot ask for Touch ID"
            );
        }
        let (blob, public) = AgreementKey::generate(touch_id)?;
        Ok(Self {
            hardware: HardwareKind::CURRENT,
            public,
            blob,
        })
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(1 + 33 + self.blob.len());
        bytes.push(self.hardware as u8);
        bytes.extend_from_slice(&hpke::compressed_sec1(&self.public));
        bytes.extend_from_slice(&self.blob);
        bytes
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() <= 34 {
            bail!("invalid machine age identity: payload is too short");
        }
        let hardware = HardwareKind::from_byte(bytes[0])
            .ok_or_else(|| anyhow!("unknown machine age identity hardware version {}", bytes[0]))?;
        let recipient = Recipient::from_compressed_bytes(&bytes[1..34])
            .context("invalid public key inside machine age identity")?;
        let blob = bytes[34..].to_vec();
        Ok(Self {
            hardware,
            public: recipient.public,
            blob,
        })
    }

    pub fn encode(&self) -> String {
        let hrp = Hrp::parse_unchecked(MACHINE_IDENTITY_HRP);
        bech32_encode(hrp, &self.to_bytes()).to_ascii_uppercase()
    }

    pub fn parse_str(s: &str) -> Result<Self> {
        let s = s.trim();
        let bytes: Vec<u8> = bech32_decode(
            s,
            |err| anyhow!("invalid Bech32 identity: {err}"),
            |hrp| {
                if hrp.as_str().eq_ignore_ascii_case(MACHINE_IDENTITY_HRP) {
                    Ok(())
                } else {
                    Err(anyhow!("unsupported identity prefix: {}", hrp.as_str()))
                }
            },
            |_, iter| Ok(iter.collect()),
        )?;
        Self::from_bytes(&bytes)
    }

    pub fn recipient(&self) -> Recipient {
        Recipient {
            public: self.public,
        }
    }

    /// Formats a standard age identity file block with helpful header comments.
    pub fn format_file(&self, kind: RecipientKind, touch_id: bool) -> String {
        let created = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
        let access = match self.hardware {
            HardwareKind::Tpm => "TPM 2.0",
            HardwareKind::SecureEnclave if touch_id => "Secure Enclave (Touch ID / password)",
            HardwareKind::SecureEnclave => {
                "Secure Enclave (after first unlock; survives screen lock)"
            }
        };
        let recipient = self.recipient();
        let primary = recipient.encode(kind);
        let alt = match kind {
            RecipientKind::Machine => format!(
                "# public key (C2SP p256tag): {}",
                recipient.encode(RecipientKind::Tag)
            ),
            RecipientKind::Tag => format!(
                "# public key (plugin): {}",
                recipient.encode(RecipientKind::Machine)
            ),
        };
        format!(
            "# created: {created}\n\
             # hardware: {access}\n\
             # public key: {primary}\n\
             {alt}\n\
             {}\n",
            self.encode()
        )
    }
}

/// Parses all `AGE-PLUGIN-MACHINE-1...` identities from an age identity file (skipping blanks and `#` comments).
pub fn parse_identities_from_str(contents: &str) -> Result<Vec<Identity>> {
    let mut out = Vec::new();
    for (idx, raw_line) in contents.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let id = Identity::parse_str(line)
            .with_context(|| format!("invalid identity on line {}", idx + 1))?;
        out.push(id);
    }
    Ok(out)
}

/// `age_plugin::PluginHandler` for `age-plugin-machine`.
pub struct Handler;

impl PluginHandler for Handler {
    type RecipientV1 = MachineRecipientPlugin;
    type IdentityV1 = MachineIdentityPlugin;

    fn recipient_v1(self) -> io::Result<Self::RecipientV1> {
        Ok(MachineRecipientPlugin::default())
    }

    fn identity_v1(self) -> io::Result<Self::IdentityV1> {
        Ok(MachineIdentityPlugin::default())
    }
}

#[derive(Default)]
pub struct MachineRecipientPlugin {
    recipients: Vec<Recipient>,
}

impl recipient::RecipientPluginV1 for MachineRecipientPlugin {
    fn add_recipient(
        &mut self,
        index: usize,
        plugin_name: &str,
        bytes: &[u8],
    ) -> Result<(), recipient::Error> {
        if plugin_name != PLUGIN_NAME && plugin_name != TAG_PLUGIN_NAME {
            return Err(recipient::Error::Recipient {
                index,
                message: format!("unsupported plugin recipient type `{plugin_name}`"),
            });
        }
        let recipient =
            Recipient::from_compressed_bytes(bytes).map_err(|err| recipient::Error::Recipient {
                index,
                message: format!("{err:#}"),
            })?;
        self.recipients.push(recipient);
        Ok(())
    }

    fn add_identity(
        &mut self,
        index: usize,
        plugin_name: &str,
        bytes: &[u8],
    ) -> Result<(), recipient::Error> {
        if plugin_name != PLUGIN_NAME {
            return Err(recipient::Error::Identity {
                index,
                message: format!("unsupported plugin identity type `{plugin_name}`"),
            });
        }
        let identity = Identity::from_bytes(bytes).map_err(|err| recipient::Error::Identity {
            index,
            message: format!("{err:#}"),
        })?;
        self.recipients.push(identity.recipient());
        Ok(())
    }

    fn labels(&mut self) -> HashSet<String> {
        HashSet::new()
    }

    fn wrap_file_keys(
        &mut self,
        file_keys: Vec<FileKey>,
        _callbacks: impl Callbacks<recipient::Error>,
    ) -> io::Result<Result<Vec<Vec<Stanza>>, Vec<recipient::Error>>> {
        let mut all_stanzas = Vec::with_capacity(file_keys.len());
        let mut errors = Vec::new();

        for file_key in file_keys {
            let mut stanzas = Vec::with_capacity(self.recipients.len());
            for recipient in &self.recipients {
                match hpke::seal_p256tag(&recipient.public, file_key.expose_secret()) {
                    Ok((tag, enc, body)) => {
                        stanzas.push(Stanza {
                            tag: hpke::P256TAG_STANZA.to_owned(),
                            args: vec![STANDARD_NO_PAD.encode(tag), STANDARD_NO_PAD.encode(enc)],
                            body: body.to_vec(),
                        });
                    }
                    Err(err) => {
                        errors.push(recipient::Error::Internal {
                            message: format!("{err:#}"),
                        });
                    }
                }
            }
            all_stanzas.push(stanzas);
        }

        if !errors.is_empty() {
            return Ok(Err(errors));
        }
        Ok(Ok(all_stanzas))
    }
}

#[derive(Default)]
pub struct MachineIdentityPlugin {
    identities: Vec<Identity>,
}

struct ParsedStanza {
    stanza_index: usize,
    tag: [u8; 4],
    enc: [u8; 65],
    body: [u8; 32],
}

fn parse_p256tag_stanza(
    file_index: usize,
    stanza_index: usize,
    stanza: &Stanza,
) -> Result<Option<ParsedStanza>, identity::Error> {
    if stanza.tag != hpke::P256TAG_STANZA {
        return Ok(None);
    }
    let bad = |message: String| identity::Error::Stanza {
        file_index,
        stanza_index,
        message,
    };
    if stanza.args.len() != 2 {
        return Err(bad(format!(
            "p256tag stanza must have 2 arguments, got {}",
            stanza.args.len()
        )));
    }
    let tag_bytes = STANDARD_NO_PAD
        .decode(&stanza.args[0])
        .map_err(|_| bad("p256tag stanza tag is not canonical unpadded base64".into()))?;
    let tag: [u8; 4] = tag_bytes
        .try_into()
        .map_err(|_| bad("p256tag stanza tag must be 4 bytes".into()))?;

    let enc_bytes = STANDARD_NO_PAD
        .decode(&stanza.args[1])
        .map_err(|_| bad("p256tag stanza enc is not canonical unpadded base64".into()))?;
    let enc: [u8; 65] = enc_bytes
        .try_into()
        .map_err(|_| bad("p256tag stanza enc must be 65 bytes".into()))?;
    if enc[0] != 0x04 || PublicKey::from_sec1_bytes(&enc).is_err() {
        return Err(bad(
            "p256tag stanza enc is not a valid uncompressed P-256 public key".into(),
        ));
    }
    let body: [u8; 32] = stanza.body.as_slice().try_into().map_err(|_| {
        bad(format!(
            "p256tag stanza body must be 32 bytes, got {}",
            stanza.body.len()
        ))
    })?;

    Ok(Some(ParsedStanza {
        stanza_index,
        tag,
        enc,
        body,
    }))
}

impl MachineIdentityPlugin {
    /// Core unwrap logic with injectable ECDH function (for deterministic unit tests and hardware execution).
    pub fn unwrap_file_keys_with<F>(
        &self,
        files: Vec<Vec<Stanza>>,
        current_hardware: HardwareKind,
        mut ecdh: F,
    ) -> HashMap<usize, Result<FileKey, Vec<identity::Error>>>
    where
        F: FnMut(&Identity, &[u8; 65]) -> Result<[u8; 32]>,
    {
        let mut results = HashMap::new();

        for (file_index, stanzas) in files.into_iter().enumerate() {
            let mut parsed = Vec::new();
            let mut stanza_errors = Vec::new();

            for (stanza_index, stanza) in stanzas.iter().enumerate() {
                match parse_p256tag_stanza(file_index, stanza_index, stanza) {
                    Ok(Some(p)) => parsed.push(p),
                    Ok(None) => {}
                    Err(err) => stanza_errors.push(err),
                }
            }

            if !stanza_errors.is_empty() {
                results.insert(file_index, Err(stanza_errors));
                continue;
            }

            let mut hardware_errors = Vec::new();
            let mut unwrapped = None;

            'outer: for stanza in &parsed {
                for id in &self.identities {
                    let expected_tag =
                        hpke::compute_tag(&stanza.enc, &hpke::compressed_sec1(&id.public));
                    if expected_tag != stanza.tag {
                        continue;
                    }
                    if id.hardware != current_hardware {
                        hardware_errors.push(identity::Error::Stanza {
                            file_index,
                            stanza_index: stanza.stanza_index,
                            message: format!(
                                "matching identity belongs to a {} key and cannot decrypt on {}",
                                id.hardware.description(),
                                current_hardware.description()
                            ),
                        });
                        continue;
                    }
                    match ecdh(id, &stanza.enc).and_then(|dh| {
                        hpke::open_p256tag(&dh, &stanza.enc, &id.public, &stanza.body)
                    }) {
                        Ok(key_bytes) => {
                            unwrapped = Some(FileKey::init_with_mut(|fk| {
                                fk.copy_from_slice(&key_bytes);
                            }));
                            break 'outer;
                        }
                        Err(err) => {
                            hardware_errors.push(identity::Error::Stanza {
                                file_index,
                                stanza_index: stanza.stanza_index,
                                message: format!("{err:#}"),
                            });
                        }
                    }
                }
            }

            if let Some(file_key) = unwrapped {
                results.insert(file_index, Ok(file_key));
            } else if !hardware_errors.is_empty() {
                results.insert(file_index, Err(hardware_errors));
            }
        }

        results
    }
}

impl identity::IdentityPluginV1 for MachineIdentityPlugin {
    fn add_identity(
        &mut self,
        index: usize,
        plugin_name: &str,
        bytes: &[u8],
    ) -> Result<(), identity::Error> {
        if plugin_name != PLUGIN_NAME {
            return Err(identity::Error::Identity {
                index,
                message: format!("unsupported plugin identity type `{plugin_name}`"),
            });
        }
        let identity = Identity::from_bytes(bytes).map_err(|err| identity::Error::Identity {
            index,
            message: format!("{err:#}"),
        })?;
        self.identities.push(identity);
        Ok(())
    }

    fn unwrap_file_keys(
        &mut self,
        files: Vec<Vec<Stanza>>,
        _callbacks: impl Callbacks<identity::Error>,
    ) -> io::Result<HashMap<usize, Result<FileKey, Vec<identity::Error>>>> {
        Ok(
            self.unwrap_file_keys_with(files, HardwareKind::CURRENT, |id, enc| {
                AgreementKey::ecdh(&id.blob, enc)
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use age_plugin::identity::IdentityPluginV1 as _;
    use age_plugin::recipient::RecipientPluginV1 as _;
    use p256::SecretKey;
    use p256::ecdh::diffie_hellman;

    struct NoopCallbacks;
    impl<E> Callbacks<E> for NoopCallbacks {
        fn message(&mut self, _message: &str) -> age_core::plugin::Result<()> {
            Ok(Ok(()))
        }
        fn confirm(
            &mut self,
            _message: &str,
            _yes_string: &str,
            _no_string: Option<&str>,
        ) -> age_core::plugin::Result<bool> {
            Ok(Ok(true))
        }
        fn request_public(&mut self, _message: &str) -> age_core::plugin::Result<String> {
            Ok(Ok(String::new()))
        }
        fn request_secret(
            &mut self,
            _message: &str,
        ) -> age_core::plugin::Result<age_core::secrecy::SecretString> {
            Ok(Ok(String::new().into()))
        }
        fn error(&mut self, _error: E) -> age_core::plugin::Result<()> {
            Ok(Ok(()))
        }
    }

    fn software_identity(hardware: HardwareKind) -> (SecretKey, Identity) {
        let sk = SecretKey::random(&mut rand_core::OsRng);
        let id = Identity {
            hardware,
            public: sk.public_key(),
            blob: sk.to_bytes().to_vec(),
        };
        (sk, id)
    }

    fn software_ecdh(id: &Identity, enc: &[u8; 65]) -> Result<[u8; 32]> {
        let sk = SecretKey::from_slice(&id.blob)?;
        let peer = PublicKey::from_sec1_bytes(enc)?;
        Ok((*diffie_hellman(sk.to_nonzero_scalar(), peer.as_affine()).raw_secret_bytes()).into())
    }

    #[test]
    fn recipient_and_identity_bech32_round_trip() {
        let (_, id) = software_identity(HardwareKind::SecureEnclave);
        let encoded_id = id.encode();
        assert!(encoded_id.starts_with("AGE-PLUGIN-MACHINE-1"));
        assert_eq!(Identity::parse_str(&encoded_id).unwrap(), id);

        let machine_rec = id.recipient().encode(RecipientKind::Machine);
        let tag_rec = id.recipient().encode(RecipientKind::Tag);
        assert!(machine_rec.starts_with("age1machine1"));
        assert!(tag_rec.starts_with("age1tag1"));
        assert_eq!(Recipient::parse_str(&machine_rec).unwrap(), id.recipient());
        assert_eq!(Recipient::parse_str(&tag_rec).unwrap(), id.recipient());
    }

    #[test]
    fn recipient_matches_age_plugin_se_tag_vector() {
        // From remko/age-plugin-se Tests/PluginTests.swift:
        // Recipient age1tag1qf0l9gks6x65ha077wq3w3u8fy02tpg3cd9w5j0jlgpfgqkcut2lwksa782
        let tag = "age1tag1qf0l9gks6x65ha077wq3w3u8fy02tpg3cd9w5j0jlgpfgqkcut2lwksa782";
        let rec = Recipient::parse_str(tag).unwrap();
        assert_eq!(rec.encode(RecipientKind::Tag), tag);
    }

    #[test]
    fn wrap_and_unwrap_both_machine_and_tag_recipients() {
        let (_, id1) = software_identity(HardwareKind::CURRENT);
        let (_, id2) = software_identity(HardwareKind::CURRENT);

        let mut rp = MachineRecipientPlugin::default();
        assert!(
            rp.add_recipient(0, "machine", &hpke::compressed_sec1(&id1.public))
                .is_ok()
        );
        assert!(
            rp.add_recipient(1, "tag", &hpke::compressed_sec1(&id2.public))
                .is_ok()
        );

        let fk = FileKey::init_with_mut(|b| b.copy_from_slice(&[0xAB; 16]));
        let stanzas = rp
            .wrap_file_keys(vec![fk], NoopCallbacks)
            .unwrap()
            .ok()
            .unwrap();
        assert_eq!(stanzas.len(), 1);
        assert_eq!(stanzas[0].len(), 2);
        assert_eq!(stanzas[0][0].tag, "p256tag");
        assert_eq!(stanzas[0][1].tag, "p256tag");

        // Decrypt with id2 only; id1 stanza is skipped via tag without calling ecdh.
        let mut ip = MachineIdentityPlugin::default();
        assert!(ip.add_identity(0, "machine", &id2.to_bytes()).is_ok());
        let mut ecdh_calls = 0usize;
        let out = ip.unwrap_file_keys_with(stanzas, HardwareKind::CURRENT, |id, enc| {
            ecdh_calls += 1;
            software_ecdh(id, enc)
        });
        assert_eq!(ecdh_calls, 1, "non-matching tag must skip hardware ECDH");
        let unwrapped = out.get(&0).unwrap().as_ref().ok().unwrap();
        assert_eq!(unwrapped.expose_secret(), &[0xAB; 16]);
    }

    #[test]
    fn ignores_unknown_stanzas_and_rejects_malformed_p256tag() {
        let (_, id) = software_identity(HardwareKind::CURRENT);
        let mut ip = MachineIdentityPlugin::default();
        assert!(ip.add_identity(0, "machine", &id.to_bytes()).is_ok());

        let unknown = Stanza {
            tag: "X25519".into(),
            args: vec!["anything".into()],
            body: vec![1, 2, 3],
        };
        let out =
            ip.unwrap_file_keys_with(vec![vec![unknown]], HardwareKind::CURRENT, software_ecdh);
        assert!(out.is_empty(), "unknown stanzas must be ignored");

        // Malformed p256tag (wrong body length) must return a stanza error.
        let (_, enc, _) = hpke::seal_p256tag(&id.public, &[0u8; 16]).unwrap();
        let bad_body = Stanza {
            tag: "p256tag".into(),
            args: vec![
                STANDARD_NO_PAD.encode([0u8; 4]),
                STANDARD_NO_PAD.encode(enc),
            ],
            body: vec![0u8; 31],
        };
        let out =
            ip.unwrap_file_keys_with(vec![vec![bad_body]], HardwareKind::CURRENT, software_ecdh);
        assert!(out.get(&0).unwrap().is_err());
    }

    #[test]
    fn cross_hardware_identity_reports_clear_error_when_matched() {
        let other_hw = match HardwareKind::CURRENT {
            HardwareKind::Tpm => HardwareKind::SecureEnclave,
            HardwareKind::SecureEnclave => HardwareKind::Tpm,
        };
        let (_, other_id) = software_identity(other_hw);

        // Encrypting to another OS's identity works offline (only needs its embedded pubkey).
        let mut rp = MachineRecipientPlugin::default();
        assert!(rp.add_identity(0, "machine", &other_id.to_bytes()).is_ok());
        let fk = FileKey::init_with_mut(|b| b.copy_from_slice(&[0x55; 16]));
        let stanzas = rp
            .wrap_file_keys(vec![fk], NoopCallbacks)
            .unwrap()
            .ok()
            .unwrap();

        // Attempting to decrypt on the wrong OS returns a clear hardware mismatch error.
        let mut ip = MachineIdentityPlugin::default();
        assert!(ip.add_identity(0, "machine", &other_id.to_bytes()).is_ok());
        let out = ip.unwrap_file_keys_with(stanzas, HardwareKind::CURRENT, software_ecdh);
        let errs = out.get(&0).unwrap().as_ref().err().unwrap();
        assert_eq!(errs.len(), 1);
    }

    #[test]
    fn parses_identity_file_ignoring_comments_and_blanks() {
        let (_, id) = software_identity(HardwareKind::SecureEnclave);
        let file = id.format_file(RecipientKind::Machine, false);
        let parsed = parse_identities_from_str(&file).unwrap();
        assert_eq!(parsed, vec![id]);
    }
}
