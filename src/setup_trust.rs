//! User-domain SSL trust for the local macOS setup command.
use crate::{macos_appkit::MainThread, store::Store, tls};
use anyhow::{Context, Result, ensure};
use rustls::pki_types::{CertificateDer, pem::PemObject};
use sha2::{Digest, Sha256};
use std::{fs, path::Path, process::Command};

pub(crate) fn configure(store: Store, confirm: impl FnOnce(&str) -> Result<bool>) -> Result<bool> {
    let (ca, leaf, local_only) = tls::setup_certificates(&store)?;
    drop(store);
    let dir = tempfile::tempdir()?;
    let leaf_path = dir.path().join("server.der");
    fs::write(&leaf_path, &leaf)?;
    let fingerprint = format!("{:x}", Sha256::digest(&ca));
    let verify = || -> Result<bool> {
        Ok(Command::new("/usr/bin/security")
            .args([
                "verify-cert",
                "-q",
                "-L",
                "-p",
                "ssl",
                "-n",
                "127.0.0.1",
                "-c",
            ])
            .arg(&leaf_path)
            .output()
            .context("check local SSL trust")?
            .status
            .success())
    };
    register(local_only, &fingerprint, confirm, verify, || {
        install(dir.path(), &ca)
    })
}

fn trust_command(file: &Path, add_to: Option<&Path>) -> Command {
    let mut command = Command::new("/usr/bin/security");
    command.args(["add-trusted-cert", "-r", "trustRoot", "-p", "ssl"]);
    // Without -k, security can write trust settings without storing the CA.
    // Omit it only when the exact certificate is already in the login keychain.
    if let Some(keychain) = add_to {
        command.arg("-k").arg(keychain);
    }
    command.arg(file);
    command
}

fn contains_ca(pem: &[u8], ca: &[u8]) -> Result<bool> {
    for cert in CertificateDer::pem_slice_iter(pem) {
        if cert?.as_ref() == ca {
            return Ok(true);
        }
    }
    Ok(false)
}

fn install(dir: &Path, ca: &[u8]) -> Result<()> {
    let keychain = MainThread::new()
        .context("main thread required")?
        .home_directory()?
        .join("Library/Keychains/login.keychain-db");
    let existing = Command::new("/usr/bin/security")
        .args(["find-certificate", "-a", "-p", "-c", "ACP Local IDE CA "])
        .arg(&keychain)
        .output()
        .context("inspect login keychain")?;
    ensure!(
        existing.status.success(),
        "ログインキーチェーンを確認できません。"
    );
    let present = contains_ca(&existing.stdout, ca)?;
    let file = dir.join("ca.der");
    fs::write(&file, ca)?;
    let status = trust_command(&file, (!present).then_some(keychain.as_path()))
        .status()
        .context("register local SSL certificate")?;
    ensure!(
        status.success(),
        "証明書を登録できませんでした。setup を再実行してください。"
    );
    Ok(())
}

fn register(
    local_only: bool,
    fingerprint: &str,
    confirm: impl FnOnce(&str) -> Result<bool>,
    verify: impl Fn() -> Result<bool>,
    install: impl FnOnce() -> Result<()>,
) -> Result<bool> {
    if verify()? {
        return Ok(true);
    }
    if !local_only {
        eprintln!(
            "既存の CA は自動登録の対象外です。tls export-ca で書き出し、信頼設定を確認してください。"
        );
        return Ok(false);
    }
    let prompt = format!(
        "ACP Local IDE CA (SHA-256: {fingerprint})\n127.0.0.1 用の証明書をユーザーのキーチェーンに登録し、SSL で信頼しますか？"
    );
    if !confirm(&prompt)? {
        return Ok(false);
    }
    install()?;
    ensure!(
        verify()?,
        "SSL の信頼を確認できません。信頼設定を確認して setup を再実行してください。"
    );
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn trust_targets_login_keychain_unless_exact_ca_already_exists() -> Result<()> {
        let keychain = Path::new("/test home/Library/Keychains/login.keychain-db");
        let file = Path::new("/tmp/test ca.der");
        let pem = b"-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----\n";
        assert!(!contains_ca(&[], &[1, 2, 3])?);
        assert!(!contains_ca(pem, &[1, 2, 4])?);
        assert!(contains_ca(pem, &[1, 2, 3])?);
        let new = trust_command(file, Some(keychain));
        assert_eq!(new.get_program(), "/usr/bin/security");
        assert_eq!(
            new.get_args().collect::<Vec<_>>(),
            [
                "add-trusted-cert",
                "-r",
                "trustRoot",
                "-p",
                "ssl",
                "-k",
                "/test home/Library/Keychains/login.keychain-db",
                "/tmp/test ca.der"
            ]
        );
        let existing = trust_command(file, None);
        assert_eq!(
            existing.get_args().collect::<Vec<_>>(),
            [
                "add-trusted-cert",
                "-r",
                "trustRoot",
                "-p",
                "ssl",
                "/tmp/test ca.der"
            ]
        );
        Ok(())
    }

    #[test]
    fn first_local_launch_before_setup_does_not_prevent_trust() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&temp.path().join("local"))?;
        let identity = tls::HttpsIdentity::load(&store, vec!["127.0.0.1".into()])?;
        let (ca, _, local) = tls::setup_certificates(&store)?;
        assert!(local);
        assert_eq!(identity.ca, ca);
        let remote = Store::open(&temp.path().join("remote"))?;
        tls::HttpsIdentity::load(&remote, vec!["example.org".into()])?;
        assert!(!tls::setup_certificates(&remote)?.2);
        Ok(())
    }

    #[test]
    fn resume_reuses_scoped_ca_and_preserves_legacy_identity() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let store = Store::open(&temp.path().join("data"))?;
        let (ca, _, local) = tls::setup_certificates(&store)?;
        assert!(local);
        assert_eq!(ca, tls::setup_certificates(&store)?.0);
        for name in ["192.0.2.1", "127.0.0.2", "::1", "example.org"] {
            assert!(
                tls::HttpsIdentity::load(&store, vec![name.into()]).is_err(),
                "{name}"
            );
        }
        let legacy = Store::open(&temp.path().join("legacy"))?;
        let previous = tls::ca_pem(&legacy)?;
        assert!(!tls::setup_certificates(&legacy)?.2);
        assert_eq!(previous, tls::ca_pem(&legacy)?);
        Ok(())
    }

    #[test]
    fn never_install_without_consent_or_on_legacy_or_trusted_profiles() -> Result<()> {
        for local in [true, false] {
            assert!(register(
                local,
                "",
                |_| unreachable!(),
                || Ok(true),
                || unreachable!()
            )?);
        }
        assert!(!register(
            false,
            "",
            |_| unreachable!(),
            || Ok(false),
            || unreachable!()
        )?);
        assert!(!register(
            true,
            "",
            |_| Ok(false),
            || Ok(false),
            || unreachable!()
        )?);
        assert!(register(true, "", |_| Ok(true), || Ok(false), || Ok(())).is_err());
        let trusted = Cell::new(false);
        assert!(register(
            true,
            "",
            |_| Ok(true),
            || Ok(trusted.get()),
            || {
                trusted.set(true);
                Ok(())
            }
        )?);
        Ok(())
    }
}
