//! Helpers shared by several channel adapters.

/// TLS connector for channel WebSockets (Feishu, WeCom Bot).
///
/// Explicitly builds a rustls ClientConfig to avoid the CryptoProvider
/// auto-detection panic when both `ring` and `aws-lc-rs` are present.
/// `label` names the channel in the error message.
#[cfg(any(feature = "feishu", feature = "wecom-bot"))]
pub(crate) fn make_tls_connector(label: &str) -> eyre::Result<tokio_tungstenite::Connector> {
    use eyre::WrapErr;
    use std::sync::Arc;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut root_store = rustls::RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        root_store.add(cert).ok();
    }
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .wrap_err_with(|| format!("{label}: failed to configure TLS"))?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    Ok(tokio_tungstenite::Connector::Rustls(Arc::new(config)))
}
