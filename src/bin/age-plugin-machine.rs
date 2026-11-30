//! `age-plugin-machine`: age/SOPS plugin backed by the TPM (Linux) or Secure Enclave (macOS).

use anyhow::{Context as _, Result, bail};
use machine_signing::age::{Handler, Identity, RecipientKind, parse_identities_from_str};
use std::ffi::OsString;
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

const USAGE: &str = "\
Usage:
  age-plugin-machine keygen [--touch-id] [--tag] [-o <file>]
      Generate a hardware-bound P-256 age identity in the TPM or Secure Enclave.
      On macOS, keys are unlocked after first login and survive screen locks without prompting.
      --touch-id requires Touch ID or your login password on each decryption (macOS only).
      --tag prints the C2SP `age1tag1...` recipient as the primary `# public key:` line.
      -o <file> writes the identity to a new file with mode 0600 and prints the recipient to stderr.

  age-plugin-machine recipients [--tag] [-i <file> | <file>]
      Print the public recipient(s) for an identity file (or stdin when no file is given).
      --tag prints `age1tag1...` instead of `age1machine1...`.

  age-plugin-machine --age-plugin=<state-machine>
      Invoked automatically by `age` and `sops` (`recipient-v1` or `identity-v1`).";

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    if let Some(sm) = parse_age_plugin_flag(&args) {
        return match age_plugin::run_state_machine(&sm, Handler) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("age-plugin-machine: {err}");
                ExitCode::FAILURE
            }
        };
    }

    let result = match args.first().and_then(|a| a.to_str()) {
        Some("keygen") => run_keygen(&args[1..]),
        Some("recipients") => run_recipients(&args[1..]),
        Some("-h" | "--help" | "help") => {
            println!("{USAGE}");
            Ok(())
        }
        Some("-V" | "--version") => {
            println!("age-plugin-machine {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("age-plugin-machine: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn parse_age_plugin_flag(args: &[OsString]) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let Some(s) = arg.to_str() else { continue };
        if let Some(val) = s.strip_prefix("--age-plugin=") {
            return Some(val.to_owned());
        }
        if s == "--age-plugin" {
            return iter.next().and_then(|v| v.to_str()).map(str::to_owned);
        }
    }
    None
}

fn run_keygen(args: &[OsString]) -> Result<()> {
    let mut touch_id = false;
    let mut kind = RecipientKind::Machine;
    let mut output: Option<PathBuf> = None;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--touch-id") => touch_id = true,
            Some("--tag") => kind = RecipientKind::Tag,
            Some("-o" | "--output") => {
                let path = iter.next().context("-o/--output requires a file path")?;
                output = Some(PathBuf::from(path));
            }
            Some(flag) => bail!("unknown option `{flag}`\n\n{USAGE}"),
            None => bail!("invalid UTF-8 argument"),
        }
    }

    let identity = Identity::generate(touch_id)?;
    let contents = identity.format_file(kind, touch_id);

    if let Some(path) = output {
        write_identity_file(&path, &contents)?;
        eprintln!("Public key: {}", identity.recipient().encode(kind));
    } else {
        io::stdout().write_all(contents.as_bytes())?;
    }
    Ok(())
}

fn write_identity_file(path: &Path, contents: &str) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("cannot create {}", parent.display()))?;
    }
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| {
            format!(
                "cannot create {} (refusing to overwrite existing file)",
                path.display()
            )
        })?;
    file.write_all(contents.as_bytes())
        .inspect_err(|_| {
            let _ = std::fs::remove_file(path);
        })
        .with_context(|| format!("cannot write {}", path.display()))?;
    Ok(())
}

fn run_recipients(args: &[OsString]) -> Result<()> {
    let mut kind = RecipientKind::Machine;
    let mut input: Option<PathBuf> = None;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.to_str() {
            Some("--tag") => kind = RecipientKind::Tag,
            Some("-i" | "--input") => {
                let path = iter.next().context("-i/--input requires a file path")?;
                input = Some(PathBuf::from(path));
            }
            Some("-") => input = None,
            Some(flag) if flag.starts_with('-') => bail!("unknown option `{flag}`\n\n{USAGE}"),
            _ if input.is_none() => input = Some(PathBuf::from(arg)),
            _ => bail!("unexpected extra argument\n\n{USAGE}"),
        }
    }

    let text = match input {
        Some(path) => std::fs::read_to_string(&path)
            .with_context(|| format!("cannot read {}", path.display()))?,
        None => {
            let mut buf = String::new();
            io::stdin().read_to_string(&mut buf)?;
            buf
        }
    };

    let identities = parse_identities_from_str(&text)?;
    if identities.is_empty() {
        bail!("no AGE-PLUGIN-MACHINE-1... identities found");
    }
    for id in identities {
        println!("{}", id.recipient().encode(kind));
    }
    Ok(())
}
