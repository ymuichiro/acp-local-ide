use acp_local_ide::application::RunningServer;
use anyhow::Result;
use rustls::{
    ClientConfig, RootCertStore,
    pki_types::{CertificateDer, ServerName},
};
use std::{net::SocketAddr, sync::Arc};
use tokio::net::TcpStream;
use tokio_rustls::{TlsConnector, client::TlsStream};

pub(crate) fn client_config(ca: &CertificateDer<'static>) -> Result<Arc<ClientConfig>> {
    let mut roots = RootCertStore::empty();
    roots.add(ca.clone())?;
    Ok(Arc::new(
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()?
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

#[allow(dead_code)]
pub(crate) async fn connect(server: &RunningServer) -> Result<TlsStream<TcpStream>> {
    connect_with_ca(server.address(), server.ca_certificate()).await
}

pub(crate) async fn connect_with_ca(
    address: SocketAddr,
    ca: &CertificateDer<'static>,
) -> Result<TlsStream<TcpStream>> {
    let stream = TcpStream::connect(address).await?;
    let name = ServerName::from(address.ip());
    Ok(TlsConnector::from(client_config(ca)?)
        .connect(name, stream)
        .await?)
}
