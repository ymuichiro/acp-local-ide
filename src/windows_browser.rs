//! Open a local URL through an installed Chrome Shell association. This does
//! not configure the default browser, launch a shell, or print the URL.

use anyhow::{Context, Result, bail, ensure};
use std::{ffi::OsString, os::windows::ffi::OsStringExt, path::Path, ptr};
use windows_sys::Win32::{
    Foundation::{ERROR_NO_MORE_ITEMS, ERROR_SUCCESS},
    System::{
        Com::{COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoInitializeEx, CoUninitialize},
        Registry::{HKEY_CLASSES_ROOT, RegEnumKeyExW},
    },
    UI::{
        Shell::{
            ASSOCF_NONE, ASSOCSTR_EXECUTABLE, AssocQueryStringW, SEE_MASK_CLASSNAME,
            SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW,
        },
        WindowsAndMessaging::SW_SHOWNORMAL,
    },
};

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}

fn chrome_progid(name: &str) -> bool {
    if name.eq_ignore_ascii_case("ChromeHTML") {
        return true;
    }
    let Some((prefix, suffix)) = name.split_once('.') else {
        return false;
    };
    prefix.eq_ignore_ascii_case("ChromeHTML")
        && !suffix.is_empty()
        && name.len() <= 39
        && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric())
}

fn associated_executable(progid: &str) -> Result<OsString> {
    let association = wide(progid);
    let verb = wide("open");
    let mut output = vec![0u16; 32_768];
    let mut length = u32::try_from(output.len())?;
    // SAFETY: all UTF-16 strings are terminated and the output buffer has the
    // specified capacity. AssocQueryStringW does not retain these pointers.
    let status = unsafe {
        AssocQueryStringW(
            ASSOCF_NONE,
            ASSOCSTR_EXECUTABLE,
            association.as_ptr(),
            verb.as_ptr(),
            output.as_mut_ptr(),
            &mut length,
        )
    };
    ensure!(
        status == 0 && length > 1 && length as usize <= output.len(),
        "Chrome association executable unavailable"
    );
    let end = output
        .iter()
        .position(|unit| *unit == 0)
        .context("unterminated association")?;
    ensure!(end > 0, "empty association executable");
    let path = OsString::from_wide(&output[..end]);
    ensure!(
        Path::new(&path)
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case("chrome.exe")),
        "association does not name Chrome"
    );
    crate::native_process::resolve(path.as_os_str(), &[], &[])
        .context("Chrome association executable cannot be verified")
}

fn chrome_association() -> Result<(String, OsString)> {
    // Check the unsuffixed machine registration first, then user-specific
    // ProgIDs. Discovery does not open any URL.
    if let Ok(path) = associated_executable("ChromeHTML") {
        return Ok(("ChromeHTML".to_owned(), path));
    }
    for index in 0..65_536u32 {
        let mut buffer = [0u16; 256];
        let mut length = buffer.len() as u32;
        // SAFETY: HKEY_CLASSES_ROOT is a predefined registry handle, and the
        // bounded UTF-16 output buffer and length are valid for this call.
        let status = unsafe {
            RegEnumKeyExW(
                HKEY_CLASSES_ROOT,
                index,
                buffer.as_mut_ptr(),
                &mut length,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        if status == ERROR_NO_MORE_ITEMS {
            bail!("Google Chrome association was not found");
        }
        ensure!(
            status == ERROR_SUCCESS && (length as usize) < buffer.len(),
            "Chrome associations could not be inspected"
        );
        let Ok(name) = String::from_utf16(&buffer[..length as usize]) else {
            continue;
        };
        if chrome_progid(&name)
            && let Ok(path) = associated_executable(&name)
        {
            return Ok((name, path));
        }
    }
    bail!("too many browser associations to inspect")
}

struct ComApartment;
impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: the matching initialization succeeded on this same thread.
        unsafe { CoUninitialize() };
    }
}

pub(crate) fn open(url: &str) -> Result<()> {
    // The caller constructed and validated this loopback URL; never accept a
    // browser-supplied or arbitrary external URL here.
    ensure!(
        url.starts_with("https://") && url.ends_with('/'),
        "invalid HTTPS launch URL"
    );
    // SAFETY: null reserved pointer and these documented apartment flags are valid.
    let result = unsafe {
        CoInitializeEx(
            ptr::null(),
            (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32,
        )
    };
    ensure!(result >= 0, "Windows Shell initialization failed");
    let _apartment = ComApartment;
    let (progid, executable) = chrome_association()?;
    ensure!(
        associated_executable(&progid)? == executable,
        "Chrome association changed"
    );
    let association = wide(&progid);
    let verb = wide("open");
    let url = wide(url);
    let mut request = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_CLASSNAME | SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC,
        lpVerb: verb.as_ptr(),
        lpFile: url.as_ptr(),
        lpClass: association.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    // SAFETY: request points to terminated strings kept alive for the call;
    // no process handle is requested and the Shell owns subsequent launch work.
    ensure!(
        unsafe { ShellExecuteExW(&mut request) } != 0,
        "Google Chrome could not be opened"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_chrome_html_registration_names_are_candidates() {
        for valid in ["ChromeHTML", "chromehtml.ABC234", "ChromeHTML.user123"] {
            assert!(chrome_progid(valid));
        }
        for invalid in [
            "ChromiumHTM",
            "ChromeHTML.",
            "ChromeHTML.a/b",
            "ChromeHTML.a.b",
            "ChromeHTML:other",
            "ChromeHTML.abcdefghijklmnopqrstuvwxyz12345",
        ] {
            assert!(!chrome_progid(invalid));
        }
    }
}
