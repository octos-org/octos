//! Helpers shared by several channel adapters.

/// HMAC-SHA256 for webhook signature validation (LINE, DingTalk).
#[cfg(any(feature = "line", feature = "dingtalk"))]
pub(crate) fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    const BLOCK_SIZE: usize = 64;

    let mut key = if key.len() > BLOCK_SIZE {
        Sha256::digest(key).to_vec()
    } else {
        key.to_vec()
    };
    key.resize(BLOCK_SIZE, 0);

    let mut ipad = [0x36u8; BLOCK_SIZE];
    let mut opad = [0x5cu8; BLOCK_SIZE];
    for i in 0..BLOCK_SIZE {
        ipad[i] ^= key[i];
        opad[i] ^= key[i];
    }

    let mut inner = ipad.to_vec();
    inner.extend_from_slice(message);
    let inner_hash = Sha256::digest(&inner);

    let mut outer = opad.to_vec();
    outer.extend_from_slice(&inner_hash);
    Sha256::digest(&outer).into()
}

/// TLS connector for channel WebSockets (Feishu, QQ Bot, WeCom Bot).
///
/// Explicitly builds a rustls ClientConfig to avoid the CryptoProvider
/// auto-detection panic when both `ring` and `aws-lc-rs` are present.
/// `label` names the channel in the error message.
#[cfg(any(feature = "feishu", feature = "qq-bot", feature = "wecom-bot"))]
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
