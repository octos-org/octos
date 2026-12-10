//! The optional parts of octos-agent as the runtime holds them. In a build
//! without the feature the type has no value, so a field that holds one is
//! always empty and the code around it stays the same.

#[cfg(feature = "browser")]
pub use octos_agent::tools::browser::managed::{SessionBrowser, SessionBrowsers};
#[cfg(not(feature = "browser"))]
pub enum SessionBrowser {}
#[cfg(not(feature = "browser"))]
pub enum SessionBrowsers {}

#[cfg(feature = "mcp")]
pub use octos_agent::McpClient;
#[cfg(not(feature = "mcp"))]
pub enum McpClient {}
