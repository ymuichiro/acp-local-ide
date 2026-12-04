//! Open the locally configured HTTPS address through the platform browser launcher.

use anyhow::Result;

fn validate_url(url: &str) -> Result<()> {
    let origin = url
        .strip_suffix('/')
        .ok_or_else(|| anyhow::anyhow!("invalid browser URL"))?;
    crate::web::HttpsOrigin::parse(origin)?;
    Ok(())
}

/// Open the installed Google Chrome by bundle identifier on macOS. This does
/// not claim the browser has completed the one-time credential exchange.
#[cfg(target_os = "macos")]
pub async fn open_chrome(url: &str) -> Result<()> {
    validate_url(url)?;
    crate::macos_appkit::open_chrome(url).await
}

#[cfg(target_os = "windows")]
pub async fn open_chrome(url: &str) -> Result<()> {
    use anyhow::Context;
    validate_url(url)?;
    let url = url.to_owned();
    let launch = tokio::task::spawn_blocking(move || crate::windows_browser::open(&url));
    tokio::time::timeout(std::time::Duration::from_secs(15), launch)
        .await
        .context("Chrome launch timed out")?
        .context("Chrome launch task failed")?
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub async fn open_chrome(url: &str) -> Result<()> {
    validate_url(url)?;
    anyhow::bail!("Chrome launch is not implemented for this operating system")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_launch_requires_a_clean_https_origin() -> Result<()> {
        validate_url("https://127.0.0.1:4317/")?;
        assert!(validate_url("http://127.0.0.1:4317/").is_err());
        assert!(validate_url("https://127.0.0.1:4317/?password=unused").is_err());
        Ok(())
    }
}
