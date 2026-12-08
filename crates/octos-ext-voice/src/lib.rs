//! Voice turn STT/TTS, Volcano streaming, voice registry, and admission helpers
//! extracted from `octos-server`.

pub mod voice_admission;
#[cfg(feature = "api")]
pub mod voice_turn;
pub mod voices;
#[cfg(feature = "api")]
pub mod volcano_ws;

/// Resolve the local OMiniX API base URL (`OMINIX_API_URL` or `<home>/.ominix/api_url`).
pub fn discover_ominix_url() -> Option<String> {
    std::env::var("OMINIX_API_URL")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let home = std::env::var_os("OCTOS_OMINIX_HOME")
                .or_else(|| std::env::var_os("HOME"))
                .map(std::path::PathBuf::from)
                .or_else(dirs::home_dir)?;
            discover_ominix_url_under(&home)
        })
}

fn discover_ominix_url_under(home: &std::path::Path) -> Option<String> {
    for dir in [".ominix", ".OminiX"] {
        let discovery = home.join(dir).join("api_url");
        if let Some(url) = std::fs::read_to_string(discovery)
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
        {
            return Some(url);
        }
    }
    None
}

/// Resolve the ASR endpoint independently from OMiniX (`ASR_API_URL` override,
/// otherwise falls back to OMiniX).
pub fn discover_asr_url() -> Option<String> {
    discover_asr_route().into_url()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AsrRoute {
    External(String),
    Ominix(Option<String>),
}

impl AsrRoute {
    fn into_url(self) -> Option<String> {
        match self {
            Self::External(url) => Some(url),
            Self::Ominix(url) => url,
        }
    }
}

pub fn discover_asr_route() -> AsrRoute {
    resolve_asr_route(std::env::var("ASR_API_URL").ok(), discover_ominix_url)
}

fn resolve_asr_route<F>(explicit: Option<String>, discover_ominix: F) -> AsrRoute
where
    F: FnOnce() -> Option<String>,
{
    let explicit = explicit
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty());
    match explicit {
        Some(url) => AsrRoute::External(url),
        None => AsrRoute::Ominix(discover_ominix()),
    }
}
