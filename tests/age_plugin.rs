//! End-to-end tests for `age-plugin-machine`: keygen, recipients, and full `age` plugin
//! encryption/decryption round-trips on Linux (software TPM) and macOS (Secure Enclave).

use age::plugin::{Identity, IdentityPluginV1, Recipient, RecipientPluginV1};
use age::{Callbacks, Decryptor, Encryptor, x25519};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Output, Stdio};

#[derive(Clone)]
struct TestCallbacks;

impl Callbacks for TestCallbacks {
    fn display_message(&self, _message: &str) {}
    fn confirm(&self, _message: &str, _yes_string: &str, _no_string: Option<&str>) -> Option<bool> {
        None
    }
    fn request_public_string(&self, _description: &str) -> Option<String> {
        None
    }
    fn request_passphrase(&self, _description: &str) -> Option<age::secrecy::SecretString> {
        None
    }
}

fn run(cmd: &mut Command) -> Output {
    let output = cmd.output().unwrap();
    assert!(
        output.status.success(),
        "{cmd:?} failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[cfg(target_os = "linux")]
mod tpm_harness {
    use std::net::{TcpListener, TcpStream};
    use std::process::{Child, Command};
    use std::time::{Duration, Instant};

    pub struct Swtpm {
        child: Child,
        pub tcti: String,
        _tmp: tempfile::TempDir,
    }

    impl Drop for Swtpm {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl Swtpm {
        pub fn start() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let state = tmp.path().join("tpm");
            std::fs::create_dir(&state).unwrap();
            let port = loop {
                let port = TcpListener::bind("127.0.0.1:0")
                    .unwrap()
                    .local_addr()
                    .unwrap()
                    .port();
                if port < u16::MAX && TcpListener::bind(("127.0.0.1", port + 1)).is_ok() {
                    break port;
                }
            };
            let child = Command::new("swtpm")
                .args(["socket", "--tpm2", "--flags", "not-need-init,startup-clear"])
                .arg("--tpmstate")
                .arg(format!("dir={}", state.display()))
                .args(["--server", &format!("type=tcp,port={port}")])
                .args(["--ctrl", &format!("type=tcp,port={}", port + 1)])
                .spawn()
                .expect("swtpm must be on PATH: run tests in `nix develop`");
            let deadline = Instant::now() + Duration::from_secs(10);
            while TcpStream::connect(("127.0.0.1", port)).is_err() {
                assert!(Instant::now() < deadline, "swtpm did not start");
                std::thread::sleep(Duration::from_millis(20));
            }
            Self {
                child,
                tcti: format!("swtpm:host=127.0.0.1,port={port}"),
                _tmp: tmp,
            }
        }
    }
}

fn encrypt_with_recipients(recipients: Vec<Box<dyn age::Recipient>>, plaintext: &[u8]) -> Vec<u8> {
    let encryptor = Encryptor::with_recipients(recipients.iter().map(|r| r.as_ref())).unwrap();
    let mut encrypted = Vec::new();
    let mut writer = encryptor.wrap_output(&mut encrypted).unwrap();
    writer.write_all(plaintext).unwrap();
    writer.finish().unwrap();
    encrypted
}

fn decrypt_with_identities(identities: Vec<Box<dyn age::Identity>>, ciphertext: &[u8]) -> Vec<u8> {
    let decryptor = Decryptor::new(ciphertext).unwrap();
    let mut decrypted = Vec::new();
    let mut reader = decryptor
        .decrypt(identities.iter().map(|i| i.as_ref()))
        .unwrap();
    reader.read_to_end(&mut decrypted).unwrap();
    decrypted
}

#[test]
fn age_plugin_end_to_end() {
    let plugin_exe = Path::new(env!("CARGO_BIN_EXE_age-plugin-machine"));
    let plugin_dir = plugin_exe.parent().unwrap();

    #[cfg(target_os = "linux")]
    let _swtpm = {
        let swtpm = tpm_harness::Swtpm::start();
        // SAFETY: single integration test in this binary, no concurrent env reads.
        unsafe { std::env::set_var("TCTI", &swtpm.tcti) };
        swtpm
    };

    // Put the compiled `age-plugin-machine` binary first on PATH so `age` finds it.
    let mut paths = vec![plugin_dir.to_path_buf()];
    if let Some(existing) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&existing));
    }
    let joined_path = std::env::join_paths(paths).unwrap();
    // SAFETY: single integration test in this binary, no concurrent env reads.
    unsafe { std::env::set_var("PATH", &joined_path) };

    let tmp = tempfile::tempdir().unwrap();
    let key_file = tmp.path().join("sops/age/keys.txt");

    // Generate a hardware-backed identity. On macOS CI VMs without a Secure Enclave, skip cleanly.
    let keygen = Command::new(plugin_exe)
        .args(["keygen", "-o"])
        .arg(&key_file)
        .output()
        .unwrap();
    if !keygen.status.success() {
        let stderr = String::from_utf8_lossy(&keygen.stderr);
        if cfg!(target_os = "macos") && stderr.contains("this Mac has no Secure Enclave") {
            eprintln!("skipping Secure Enclave age plugin e2e test on VM without Secure Enclave");
            return;
        }
        panic!("keygen failed: {stderr}");
    }

    // Key file permissions must be 0600, and keygen must refuse to overwrite an existing file.
    let mode = std::fs::metadata(&key_file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let overwrite = Command::new(plugin_exe)
        .args(["keygen", "-o"])
        .arg(&key_file)
        .output()
        .unwrap();
    assert!(!overwrite.status.success());

    // `recipients` prints `age1machine1...` by default and `age1tag1...` with `--tag`.
    let machine_recipient = String::from_utf8(
        run(Command::new(plugin_exe)
            .args(["recipients", "-i"])
            .arg(&key_file))
        .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    assert!(
        machine_recipient.starts_with("age1machine1"),
        "{machine_recipient}"
    );

    // Also test reading from stdin with `--tag`.
    let key_contents = std::fs::read_to_string(&key_file).unwrap();
    let mut child = Command::new(plugin_exe)
        .args(["recipients", "--tag"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(key_contents.as_bytes())
        .unwrap();
    let tag_out = child.wait_with_output().unwrap();
    assert!(tag_out.status.success());
    let tag_recipient = String::from_utf8(tag_out.stdout).unwrap().trim().to_owned();
    assert!(tag_recipient.starts_with("age1tag1"), "{tag_recipient}");

    // Extract the AGE-PLUGIN-MACHINE-1... line.
    let identity_line = key_contents
        .lines()
        .find(|l| l.starts_with("AGE-PLUGIN-MACHINE-1"))
        .expect("identity file must contain AGE-PLUGIN-MACHINE-1 line");

    let plugin_recipient: Recipient = machine_recipient.parse().unwrap();
    let plugin_identity: Identity = identity_line.parse().unwrap();

    // 1. Encrypt with `age1machine1...` + a native x25519 backup key (typical SOPS setup).
    let backup_id = x25519::Identity::generate();
    let backup_pub = backup_id.to_public();
    let plaintext = b"sops-secret-value: hunter2\n";

    let recipient_plugin =
        RecipientPluginV1::new("machine", &[plugin_recipient], &[], TestCallbacks).unwrap();
    let ciphertext = encrypt_with_recipients(
        vec![Box::new(recipient_plugin), Box::new(backup_pub)],
        plaintext,
    );

    // Verify the age header contains a standard C2SP `-> p256tag ` stanza.
    let header_text = String::from_utf8_lossy(&ciphertext);
    assert!(
        header_text.contains("\n-> p256tag "),
        "ciphertext header must use C2SP p256tag stanza:\n{header_text}"
    );

    // Decrypt with the hardware-backed identity (invokes `age-plugin-machine --age-plugin=identity-v1`).
    let identity_plugin = IdentityPluginV1::new(
        "machine",
        std::slice::from_ref(&plugin_identity),
        TestCallbacks,
    )
    .unwrap();
    let decrypted = decrypt_with_identities(vec![Box::new(identity_plugin)], &ciphertext);
    assert_eq!(decrypted, plaintext);

    // Also decrypt with the native backup key.
    let decrypted_backup = decrypt_with_identities(vec![Box::new(backup_id)], &ciphertext);
    assert_eq!(decrypted_backup, plaintext);

    // 2. Encrypt directly to the identity (`add-identity` path) and decrypt.
    let recipient_from_id = RecipientPluginV1::new(
        "machine",
        &[],
        std::slice::from_ref(&plugin_identity),
        TestCallbacks,
    )
    .unwrap();
    let ciphertext2 = encrypt_with_recipients(vec![Box::new(recipient_from_id)], plaintext);
    let identity_plugin2 =
        IdentityPluginV1::new("machine", &[plugin_identity], TestCallbacks).unwrap();
    let decrypted2 = decrypt_with_identities(vec![Box::new(identity_plugin2)], &ciphertext2);
    assert_eq!(decrypted2, plaintext);
}
