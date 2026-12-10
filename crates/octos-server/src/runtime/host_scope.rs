//! Process-wide restrictions for a private stdio embedding host. These narrow
//! the runtime's extension surface; OS isolation remains the host's duty.
use std::sync::OnceLock;

static PROFILE: OnceLock<String> = OnceLock::new();

#[cfg(feature = "api")]
pub fn enable(profile: &str) -> eyre::Result<()> {
    if profile.is_empty()
        || profile.len() > 64
        || profile.starts_with('-')
        || !profile
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        eyre::bail!("invalid scoped profile");
    }
    PROFILE
        .set(profile.to_owned())
        .map_err(|_| eyre::eyre!("host scope already set"))
}
pub fn profile() -> Option<&'static str> {
    PROFILE.get().map(String::as_str)
}
pub fn active() -> bool {
    profile().is_some()
}

/// SearXNG is explicitly allowed by Octos to point at a private network. A
/// room member can choose the search query, so a shared host must not expose
/// that owner-configured endpoint as an arbitrary local-network query proxy.
#[cfg_attr(not(feature = "web"), allow(dead_code))]
pub(crate) fn restrict_search_provider_keys(keys: &mut std::collections::HashMap<String, String>) {
    keys.remove("searxng");
}

/// A selected profile supplies its model endpoint and credentials, not the
/// sandbox authority for a shared coding session. In particular Octos home
/// must never be added to the shell's read paths: it contains the copied
/// provider credentials. The host separately confines the entire process.
pub(crate) fn constrain_sandbox(config: &mut octos_agent::SandboxConfig) {
    // Only macOS has the strict-read implementation for this host mode.
    // Other systems must fail closed until they have equivalent isolation.
    #[cfg(target_os = "macos")]
    let read_allow_paths = [
        "/System",
        "/usr",
        "/bin",
        "/sbin",
        "/private/etc",
        "/dev",
        "/private/var/db/timezone",
    ];
    #[cfg(not(target_os = "macos"))]
    let read_allow_paths = ["/usr", "/bin", "/lib", "/lib64", "/etc", "/dev"];
    *config = octos_agent::SandboxConfig {
        fail_closed: true,
        allow_network: false,
        allow_toolchains: false,
        strict_read_paths: true,
        mode: octos_agent::SandboxMode::Macos,
        read_allow_paths: read_allow_paths.into_iter().map(str::to_owned).collect(),
        ..Default::default()
    };
}
