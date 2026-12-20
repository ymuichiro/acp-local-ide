//! Owner-only offline commands shared by the platform launchers.

use crate::{
    preview::prepare_data_directory,
    security::{Account, valid_id},
    store::Store,
    tls,
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    ffi::OsString,
    io::{self, IsTerminal, Read, Write},
    path::PathBuf,
};
use zeroize::Zeroizing;

pub const USAGE: &str = "auth --id ID --data-dir DIRECTORY\n    Enter the password at the prompt or pipe one line to stdin.\ntls export-ca --data-dir DIRECTORY [--mobileconfig]";

pub fn run_if_requested(args: &[OsString]) -> Option<Result<()>> {
    match args.first().and_then(|arg| arg.to_str()) {
        Some("auth" | "tls") => Some(run(args)),
        _ => None,
    }
}

fn run(args: &[OsString]) -> Result<()> {
    let mut args = args.iter().map(OsString::as_os_str).peekable();
    let auth: bool = match args.next().and_then(|arg| arg.to_str()) {
        Some("auth") => {
            // Preserve existing invocations of the former command.
            let _ = args.next_if(|argument| *argument == "set");
            true
        }
        Some("tls") if args.next().is_some_and(|arg| arg == "export-ca") => false,
        _ => bail!("{USAGE}"),
    };
    if args
        .next_if(|argument| matches!(argument.to_str(), Some("--help" | "-h")))
        .is_some()
    {
        ensure!(args.next().is_none(), "{USAGE}");
        println!("{USAGE}");
        return Ok(());
    }
    let mut directory = None;
    let mut id = None;
    let mut mobileconfig = false;
    while let Some(argument) = args.next() {
        match argument.to_str() {
            Some("--data-dir") if directory.is_none() => {
                directory = Some(PathBuf::from(
                    args.next().context("--data-dir requires a path")?,
                ));
            }
            Some("--id") if auth && id.is_none() => {
                id = Some(
                    args.next()
                        .and_then(|arg| arg.to_str())
                        .context("--id requires a name")?,
                );
            }
            Some("--mobileconfig") if !auth && !mobileconfig => mobileconfig = true,
            _ => bail!("{USAGE}"),
        }
    }

    let directory = directory.context("--data-dir is required")?;
    ensure!(
        directory.is_absolute(),
        "--data-dir must be an absolute path"
    );
    if auth {
        ensure!(id.is_some_and(valid_id), "provide a valid --id");
    }
    prepare_data_directory(&directory)?;
    let store = Store::open(&directory).context("open the stopped application's data directory")?;
    if let Some(id) = id {
        let password: Zeroizing<String> = if io::stdin().is_terminal() {
            prompt_password()?
        } else {
            password_from_stdin(io::stdin().lock())?
        };
        set_web_account(&store, id, &password)?;
        println!("Saved web login for {id}.");
    } else {
        let pem = tls::ca_pem(&store)?;
        let certificate = if mobileconfig {
            tls::mobileconfig(&pem)?
        } else {
            pem
        };
        io::stdout().lock().write_all(certificate.as_bytes())?;
    }
    Ok(())
}

fn prompt_password() -> Result<Zeroizing<String>> {
    ensure!(
        io::stderr().is_terminal(),
        "the password prompt requires a terminal"
    );
    let password: Zeroizing<String> = Zeroizing::new(rpassword::prompt_password("Password: ")?);
    let confirmation: Zeroizing<String> =
        Zeroizing::new(rpassword::prompt_password("Confirm password: ")?);
    ensure!(*password == *confirmation, "passwords do not match");
    Ok(password)
}

#[cfg(target_os = "macos")]
pub const SETUP_USAGE: &str = "setup [--data-dir DIRECTORY]  Configure login and HTTPS interactively while the app is stopped.";

#[cfg(target_os = "macos")]
fn prompt_line(prompt: &str) -> Result<String> {
    eprint!("{prompt}");
    io::stderr().flush()?;
    let mut line: String = String::new();
    ensure!(io::stdin().read_line(&mut line)? > 0, "Setup cancelled.");
    Ok(line.trim().to_owned())
}

#[cfg(target_os = "macos")]
fn setup_login(
    directory: &std::path::Path,
    prompt: impl FnOnce() -> Result<(String, Zeroizing<String>)>,
) -> Result<Store> {
    let open = || Store::open(directory).context("Quit ACP Local IDE before running setup.");
    let store: Store = open()?;
    if Account::load(&store)?.is_some() {
        eprintln!("Keeping existing web login.");
        return Ok(store);
    }
    // Never wait for terminal input with a persistent instance.lock held.
    drop(store);
    let (id, password) = prompt()?;
    ensure!(!password.is_empty(), "Password cannot be empty.");
    let store: Store = open()?;
    ensure!(
        Account::load(&store)?.is_none(),
        "Login changed during setup. Run setup again."
    );
    set_web_account(&store, &id, &password)?;
    eprintln!("Saved web login for {id}.");
    Ok(store)
}

#[cfg(target_os = "macos")]
pub fn setup(args: &[OsString], default_directory: impl FnOnce() -> Result<PathBuf>) -> Result<()> {
    let directory: PathBuf = match args {
        [arg] if arg == "--help" || arg == "-h" => {
            println!("{SETUP_USAGE}");
            return Ok(());
        }
        [] => default_directory()?,
        [arg, path] if arg == "--data-dir" => PathBuf::from(path),
        _ => bail!("{SETUP_USAGE}"),
    };
    ensure!(
        directory.is_absolute(),
        "--data-dir must be an absolute path"
    );
    ensure!(
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        "Setup requires an interactive terminal."
    );
    prepare_data_directory(&directory)?;
    let store: Store = setup_login(&directory, || {
        let mut id: String = prompt_line("Login ID [admin]: ")?;
        if id.is_empty() {
            id = "admin".to_owned();
        }
        ensure!(
            valid_id(&id),
            "ID must contain 1–64 letters, digits, dots, dashes or underscores"
        );
        Ok((id, prompt_password()?))
    })?;
    let ready: bool = crate::setup_trust::configure(store, |question| {
        let answer: String = prompt_line(&format!("{question} [y/N]: "))?;
        Ok(answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes"))
    })
    .context("HTTPS setup failed. Run setup again to resume.")?;
    ensure!(
        ready,
        "HTTPS setup incomplete. Your login is saved. Run setup again to resume."
    );
    println!("Setup complete. Open ACP Local IDE in Finder.");
    Ok(())
}

fn password_from_stdin(mut input: impl Read) -> Result<Zeroizing<String>> {
    let mut password: Zeroizing<String> = Zeroizing::new(String::new());
    input
        .read_to_string(&mut password)
        .context("could not read a UTF-8 password line from stdin")?;
    ensure!(!password.is_empty(), "provide a password line on stdin");
    let line_length: usize = password
        .strip_suffix("\r\n")
        .or_else(|| password.strip_suffix('\n'))
        .map_or(password.len(), str::len);
    password.truncate(line_length);
    ensure!(
        !password.contains(['\n', '\r']),
        "password on stdin must be a single line"
    );
    Ok(password)
}

/// Provision a stopped installation while holding its private store lock.
pub fn set_web_account(store: &Store, id: &str, password: &str) -> Result<()> {
    Account::set(store, id.to_owned(), password)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn setup_can_resume_without_replacing_login_or_ca() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory: PathBuf = temp.path().join("data");
        prepare_data_directory(&directory)?;
        assert!(
            setup_login(&directory, || {
                assert!(!directory.join("instance.lock").exists());
                bail!("cancelled")
            })
            .is_err()
        );
        assert!(
            setup_login(&directory, || Ok((
                "admin".into(),
                Zeroizing::new(String::new())
            )))
            .is_err()
        );
        let store = setup_login(&directory, || {
            Ok(("admin".into(), Zeroizing::new("test password".into())))
        })?;
        let pem: String = tls::ca_pem(&store)?;
        let login: Vec<u8> = std::fs::read(directory.join("web-account-v1.json"))?;
        drop(store);
        let store = setup_login(&directory, || panic!("existing account must skip prompt"))?;
        assert_eq!(pem, tls::ca_pem(&store)?);
        assert!(login == std::fs::read(directory.join("web-account-v1.json"))?);
        Ok(())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn setup_does_not_replace_a_concurrently_created_account() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let directory: PathBuf = temp.path().join("data");
        prepare_data_directory(&directory)?;
        let result = setup_login(&directory, || {
            let store: Store = Store::open(&directory)?;
            set_web_account(&store, "first", "test password")?;
            Ok(("second".into(), Zeroizing::new("another password".into())))
        });
        assert!(result.is_err());
        Ok(())
    }

    #[test]
    fn piped_password_preserves_spaces_and_accepts_line_endings() -> Result<()> {
        for input in [
            "  synthetic password  ",
            "  synthetic password  \n",
            "  synthetic password  \r\n",
        ] {
            assert!(password_from_stdin(input.as_bytes())?.as_str() == "  synthetic password  ");
        }
        assert!(password_from_stdin(b"\n".as_slice())?.is_empty());
        let full: String = "😀\t".repeat(1200);
        let with_line_ending: String = format!("{full}\r\n");
        assert!(password_from_stdin(with_line_ending.as_bytes())?.as_str() == full);
        Ok(())
    }

    #[test]
    fn piped_password_rejects_missing_multiline_and_invalid_input() {
        for invalid in [b"".as_slice(), b"first\nsecond\n", b"first\n\n", b"\xff\n"] {
            assert!(password_from_stdin(invalid).is_err());
        }
    }
}
