//! Installation-specific CA and HTTPS listener configuration.

use crate::{access_files, store::Store};
use anyhow::{Context, Result, ensure};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, PKCS_ECDSA_P256_SHA256,
};
use rustls::{
    RootCertStore, ServerConfig,
    pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, pem::PemObject},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use time::{Duration, OffsetDateTime};
use zeroize::Zeroizing;

const IDENTITY_FILE: &str = "https-identity-v1.json";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Authority {
    certificate: String,
    key: String,
}

impl Drop for Authority {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.key.zeroize();
    }
}

impl Authority {
    fn load_or_create(store: &Store, local_only: bool) -> Result<Self> {
        if let Some(bytes) = access_files::read(store, IDENTITY_FILE)? {
            let bytes = Zeroizing::new(bytes);
            let authority: Self = serde_json::from_slice(&bytes)
                .map_err(|_| anyhow::anyhow!("invalid installation CA"))?;
            return Ok(authority);
        }

        let id = uuid::Uuid::new_v4();
        let params = ca_params(
            id,
            OffsetDateTime::now_utc() - Duration::minutes(5),
            local_only,
        );
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
        let authority = Self {
            certificate: params.self_signed(&key)?.pem(),
            key: key.serialize_pem(),
        };
        let bytes = Zeroizing::new(serde_json::to_vec(&authority)?);
        access_files::write(store, IDENTITY_FILE, &bytes)?;
        Ok(authority)
    }
}

fn ca_params(id: uuid::Uuid, start: OffsetDateTime, local_only: bool) -> CertificateParams {
    let mut params = CertificateParams::default();
    params
        .distinguished_name
        .push(DnType::CommonName, format!("ACP Local IDE CA {id}"));
    params.not_before = start;
    params.not_after = start + Duration::days(3650);
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    if local_only {
        use rcgen::{CidrSubnet, GeneralSubtree, NameConstraints};
        params.name_constraints = Some(NameConstraints {
            permitted_subtrees: vec![GeneralSubtree::IpAddress(CidrSubnet::from_v4_prefix(
                [127, 0, 0, 1],
                32,
            ))],
            // Restrict DNS separately: an IP constraint alone permits arbitrary DNS names.
            excluded_subtrees: vec![GeneralSubtree::DnsName(String::new())],
        });
    }
    params
}

#[cfg(target_os = "macos")]
pub(crate) fn setup_certificates(
    store: &Store,
) -> Result<(CertificateDer<'static>, CertificateDer<'static>, bool)> {
    use x509_parser::parse_x509_certificate;
    let authority = Authority::load_or_create(store, true)?;
    let ca = CertificateDer::from_pem_slice(authority.certificate.as_bytes())?;
    let (remaining, parsed) =
        parse_x509_certificate(&ca).map_err(|_| anyhow::anyhow!("invalid setup certificate"))?;
    ensure!(
        remaining.is_empty() && parsed.validity().is_valid(),
        "invalid or expired setup certificate"
    );
    let name = parsed
        .subject()
        .iter_common_name()
        .next()
        .and_then(|cn| cn.as_str().ok())
        .and_then(|cn| cn.strip_prefix("ACP Local IDE CA "))
        .context("unexpected CA name")?;
    let key = KeyPair::from_pem(&authority.key)?;
    // Compare the entire signed payload, including key, constraints, profile and name.
    let expected = ca_params(
        name.parse()?,
        parsed.validity().not_before.to_datetime(),
        true,
    )
    .self_signed(&key)?;
    let (_, canonical) = parse_x509_certificate(expected.der())
        .map_err(|_| anyhow::anyhow!("invalid setup profile"))?;
    let local_only = parsed.tbs_certificate.as_ref() == canonical.tbs_certificate.as_ref();
    let identity = HttpsIdentity::load(store, vec!["127.0.0.1".to_owned()])?;
    ensure!(identity.ca == ca, "installation CA changed");
    Ok((ca, identity.leaf, local_only))
}

pub(crate) fn ca_pem(store: &Store) -> Result<String> {
    Ok(Authority::load_or_create(store, false)?.certificate.clone())
}

pub(crate) struct HttpsIdentity {
    #[cfg(target_os = "macos")]
    leaf: CertificateDer<'static>,
    pub config: Arc<ServerConfig>,
    pub ca: CertificateDer<'static>,
}

impl HttpsIdentity {
    pub fn load(store: &Store, names: Vec<String>) -> Result<Self> {
        // A first Finder launch can precede setup. Do not strand it with an
        // unrestricted CA that setup must later refuse to register.
        let local_only = cfg!(target_os = "macos")
            && names == ["127.0.0.1"]
            && crate::security::Account::load(store)?.is_none();
        let authority = Authority::load_or_create(store, local_only)?;
        let now = OffsetDateTime::now_utc();
        let ca = CertificateDer::from_pem_slice(authority.certificate.as_bytes())
            .context("invalid installation CA certificate")?;
        let key = KeyPair::from_pem(&authority.key).context("invalid installation CA key")?;
        let issuer = Issuer::from_ca_cert_pem(&authority.certificate, key)?;
        let mut leaf = CertificateParams::new(names.clone())?;
        leaf.distinguished_name
            .push(DnType::CommonName, "ACP Local IDE");
        leaf.not_before = now - Duration::minutes(5);
        leaf.not_after = now + Duration::days(90);
        leaf.use_authority_key_identifier_extension = true;
        leaf.key_usages.push(KeyUsagePurpose::DigitalSignature);
        leaf.extended_key_usages
            .push(ExtendedKeyUsagePurpose::ServerAuth);
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
        let chain = vec![leaf.signed_by(&key, &issuer)?.der().clone(), ca.clone()];

        // Fail before listening if the stored CA and key cannot produce a
        // certificate trusted for every configured browser-facing name.
        let mut roots = RootCertStore::empty();
        roots.add(ca.clone())?;
        let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
            Arc::new(roots),
            Arc::new(rustls::crypto::ring::default_provider()),
        )
        .build()?;
        use rustls::client::danger::ServerCertVerifier;
        use rustls::pki_types::{ServerName, UnixTime};
        let at = UnixTime::now();
        ensure!(!names.is_empty(), "HTTPS requires a server name");
        for name in names {
            verifier
                .verify_server_cert(&chain[0], &[], &ServerName::try_from(name)?, &[], at)
                .context("installation CA cannot validate the server name")?;
        }
        #[cfg(target_os = "macos")]
        let leaf = chain[0].clone();
        let mut config =
            ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()?
                .with_no_client_auth()
                .with_single_cert(
                    chain,
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
                )?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Self {
            #[cfg(target_os = "macos")]
            leaf,
            config: Arc::new(config),
            ca,
        })
    }
}

/// An Apple certificate profile contains only the public installation CA.
pub(crate) fn mobileconfig(pem: &str) -> Result<String> {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let certificate = CertificateDer::from_pem_slice(pem.as_bytes())?;
    let profile = uuid::Uuid::new_v4();
    let payload = uuid::Uuid::new_v4();
    let certificate = STANDARD.encode(certificate.as_ref());
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>PayloadType</key><string>Configuration</string>
    <key>PayloadVersion</key><integer>1</integer>
    <key>PayloadIdentifier</key><string>local.acp-local-ide.ca.{profile}</string>
    <key>PayloadUUID</key><string>{profile}</string>
    <key>PayloadDisplayName</key><string>ACP Local IDE Installation CA</string>
    <key>PayloadContent</key><array><dict>
        <key>PayloadType</key><string>com.apple.security.root</string>
        <key>PayloadVersion</key><integer>1</integer>
        <key>PayloadIdentifier</key><string>local.acp-local-ide.ca.root.{payload}</string>
        <key>PayloadUUID</key><string>{payload}</string>
        <key>PayloadDisplayName</key><string>ACP Local IDE Installation CA</string>
        <key>PayloadContent</key><data>{certificate}</data>
    </dict></array>
</dict>
</plist>
"#
    ))
}
