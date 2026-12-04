use acp_local_ide::{application::RunningServer, management, store::Store};
use anyhow::Result;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{io::Write, os::unix::fs::OpenOptionsExt};

// Each isolated fixture has its own login and CA. Their public CA and
// synthetic password are exchanged with the probe over its private pipe.
pub(crate) const ID: &str = "browser-fixture";

pub(crate) fn provision(store: &Store) -> Result<String> {
    if let Some(path) = std::env::var_os("ACP_TEST_IDENTITY_FILE") {
        let key = std::fs::read(path)?;
        let target = store.data_directory().join("https-identity-v1.json");
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(target)?;
        file.write_all(&key)?;
        file.sync_all()?;
    }
    let password = format!("fixture-{}", uuid::Uuid::new_v4());
    management::set_web_account(store, ID, &password)?;
    Ok(password)
}

pub(crate) fn manifest(server: &RunningServer, password: &str, details: Value) -> Value {
    let mut value = json!({
        "address": server.address().to_string(),
        "url": server.url(),
        "ca": STANDARD.encode(server.ca_certificate().as_ref()),
        "id": ID,
        "password": password,
    });
    if let Some(details) = details.as_object() {
        value
            .as_object_mut()
            .expect("manifest object")
            .extend(details.clone());
    }
    value
}
