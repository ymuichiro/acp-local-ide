#![cfg(target_os = "macos")]

use anyhow::{Result, ensure};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

fn package(binary: &Path, output: &Path) -> Result<std::process::Output> {
    Ok(Command::new("python3")
        .arg("scripts/build_macos_preview.py")
        .arg("--binary")
        .arg(binary)
        .arg("--output")
        .arg(output)
        .output()?)
}

#[test]
fn unsigned_preview_bundle_has_the_actual_binary_and_never_overwrites() -> Result<()> {
    let temp = tempdir()?;
    let binary = Path::new(env!("CARGO_BIN_EXE_acp-local-ide-preview-app"));
    let bundle = temp.path().join("acp-local-ide-preview.app");
    let result = package(binary, &bundle)?;
    ensure!(result.status.success(), "bundle creation failed");
    let executable = bundle.join("Contents/MacOS/acp-local-ide-preview-app");
    assert_eq!(fs::read(binary)?, fs::read(&executable)?);
    let version = Command::new(&executable).arg("--version").output()?;
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8(version.stdout)?.trim(),
        concat!("acp-local-ide preview ", env!("CARGO_PKG_VERSION"))
    );
    let help = Command::new(&executable).arg("--help").output()?;
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout)?;
    assert!(help.starts_with("ACP Local IDE development preview\n"));
    assert!(help.contains("--backup-preview") && help.contains("--recover-supervised-lock"));
    let preview = temp.path().join("preview-data");
    acp_local_ide::preview::prepare_data_directory(&preview)?;
    fs::set_permissions(&preview, fs::Permissions::from_mode(0o700))?;
    let inspection = Command::new(&executable)
        .arg("--inspect-lock")
        .arg(&preview)
        .output()?;
    assert!(inspection.status.success());
    let report: serde_json::Value = serde_json::from_slice(&inspection.stdout)?;
    assert_eq!(report["lock"], "absent");
    assert_eq!(report["socket"], "absent");
    assert!(!preview.join("acp-local-ide.sqlite3").exists());
    let notice = fs::read_to_string(bundle.join("Contents/Resources/PREVIEW-README.txt"))?;
    assert!(notice.starts_with("ACP Local IDE 開発プレビュー\n"));
    assert!(notice.contains("「ACP Local IDE プレビューを終了」"));
    assert!(notice.contains("未署名"));
    assert!(notice.contains("実利用データには使用しない"));
    assert_eq!(
        fs::read("LICENSE")?,
        fs::read(bundle.join("Contents/Resources/LICENSE"))?
    );
    let valid = Command::new("python3")
        .arg("-c")
        .arg("import plistlib,sys; p=plistlib.load(open(sys.argv[1],'rb')); assert p['CFBundleDisplayName']==p['CFBundleName']=='ACP Local IDE Preview'; assert p['CFBundleExecutable']=='acp-local-ide-preview-app'; assert p['CFBundlePackageType']=='APPL'; assert p['CFBundleIconName']==p['CFBundleIconFile']=='AppIcon'; assert p['CFBundleIdentifier']=='local.acp-local-ide.preview'")
        .arg(bundle.join("Contents/Info.plist"))
        .status()?;
    assert!(valid.success());

    let archive = temp.path().join("acp-local-ide-preview.zip");
    let build_archive = || {
        Command::new("python3")
            .arg("scripts/package_macos_preview.py")
            .arg("--bundle")
            .arg(&bundle)
            .arg("--output")
            .arg(&archive)
            .output()
    };
    let result = build_archive()?;
    ensure!(
        result.status.success(),
        "archive creation failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    let inspected = Command::new("python3")
        .arg("-c")
        .arg(
            r#"import pathlib, sys, zipfile
with zipfile.ZipFile(sys.argv[1]) as archive:
    prefix = 'acp-local-ide-preview.app/Contents/'
    executable = prefix + 'MacOS/acp-local-ide-preview-app'
    expected = {
        executable, 'README.txt',
        prefix + 'Info.plist', prefix + 'Resources/PREVIEW-README.txt',
        prefix + 'Resources/AppIcon.icns', prefix + 'Resources/Assets.car',
        prefix + 'Resources/LICENSE', prefix + 'Resources/LICENSE-LUCIDE',
        prefix + 'Resources/THIRD-PARTY-CARGO.txt',
    }
    assert set(archive.namelist()) == expected
    assert f'"$HOME"/Applications/{executable} setup\n'.encode() in archive.read('README.txt')
    assert (archive.getinfo(executable).external_attr >> 16) & 0o111
    assert archive.read(prefix + 'Resources/THIRD-PARTY-CARGO.txt') == pathlib.Path(
        'docs/macos-cargo-license-inventory.txt'
    ).read_bytes()
"#,
        )
        .arg(&archive)
        .status()?;
    assert!(inspected.success());
    let unpacked = temp.path().join("unpacked");
    assert!(
        Command::new("/usr/bin/ditto")
            .args(["-x", "-k"])
            .arg(&archive)
            .arg(&unpacked)
            .status()?
            .success()
    );
    let unpacked_binary =
        unpacked.join("acp-local-ide-preview.app/Contents/MacOS/acp-local-ide-preview-app");
    assert!(
        Command::new(&unpacked_binary)
            .arg("--version")
            .status()?
            .success()
    );
    let archive_bytes = fs::read(&archive)?;
    assert!(!build_archive()?.status.success());
    assert_eq!(fs::read(&archive)?, archive_bytes);

    let sentinel = bundle.join("keep");
    fs::write(&sentinel, b"do not replace")?;
    let contaminated = temp.path().join("contaminated.zip");
    let refused = Command::new("python3")
        .arg("scripts/package_macos_preview.py")
        .arg("--bundle")
        .arg(&bundle)
        .arg("--output")
        .arg(&contaminated)
        .output()?;
    assert!(!refused.status.success() && !contaminated.exists());
    assert!(!package(binary, &bundle)?.status.success());
    assert_eq!(fs::read(sentinel)?, b"do not replace");

    let link = temp.path().join("linked-binary");
    symlink(binary, &link)?;
    let rejected = temp.path().join("rejected.app");
    assert!(!package(&link, &rejected)?.status.success());
    assert!(!rejected.exists());
    Ok(())
}

#[test]
fn setup_help_and_noninteractive_rejection_leave_data_untouched() -> Result<()> {
    let launcher = env!("CARGO_BIN_EXE_acp-local-ide-app");
    let temp = tempdir()?;
    let data = temp.path().join("uninitialized");
    let help = Command::new(launcher).args(["setup", "--help"]).output()?;
    assert!(help.status.success());
    assert!(String::from_utf8(help.stdout)?.contains("setup [--data-dir DIRECTORY]"));
    let rejected = Command::new(launcher)
        .args(["setup", "--data-dir"])
        .arg(&data)
        .output()?;
    assert!(!rejected.status.success());
    assert!(String::from_utf8(rejected.stderr)?.contains("interactive terminal"));
    assert!(!data.try_exists()?);
    Ok(())
}
