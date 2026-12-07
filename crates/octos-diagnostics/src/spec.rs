//! [`ProductSpec`] — the product-agnostic seam.
//!
//! Shared diagnostics code must never hardcode `octoscode` vs `octos`. Callers
//! describe their product once via a `ProductSpec`; everything else
//! (install-method labels/upgrade hints, PATH/shadow locating, asset selection)
//! reads from it.
//!
//! The single most important rule (ADR "Traps"): **`current_version` is passed
//! IN by the caller** (its own `env!("CARGO_PKG_VERSION")`). This crate must
//! never read its *own* `CARGO_PKG_VERSION` to describe the product — that would
//! report the diagnostics-crate version instead of the binary's.

/// Product description threaded into every shared diagnostic. Constructed by the
/// binary (octos-cli / octoscode), never inferred from this crate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductSpec {
    /// Bare binary name as run on PATH (no extension; `.exe` is appended on
    /// Windows by the locator), e.g. `octos` or `octoscode`.
    pub binary_name: String,
    /// Package / display name, e.g. `octos`.
    pub package_name: String,
    /// The caller's own version — passed IN (its `env!("CARGO_PKG_VERSION")`).
    /// NEVER this crate's `CARGO_PKG_VERSION`.
    pub current_version: String,
    /// `owner/repo` on GitHub, e.g. `octos-org/octos`.
    pub github_repo: String,
    /// Env var holding an optional GitHub token to dodge the unauthenticated
    /// rate limit, e.g. `OCTOS_GITHUB_TOKEN`. Optional auth — the GitHub client
    /// (`github` feature) reads it only when this is `Some` and the var is set
    /// & non-blank; a public repo never requires it.
    pub github_token_env: Option<String>,
    /// Homebrew formula (tap-qualified), e.g. `octos-org/octos/octos`.
    pub brew_formula: Option<String>,
    /// `cargo install` crate name (registry), e.g. `octos-cli`.
    pub cargo_install: Option<String>,
    /// cargo-dist app name used by the shell/PowerShell installer + receipt.
    pub cargo_dist_app: Option<String>,
}

impl ProductSpec {
    /// Minimal constructor; optional package-manager fields default to `None`
    /// and can be filled with the builder-style setters below.
    pub fn new(
        binary_name: impl Into<String>,
        package_name: impl Into<String>,
        current_version: impl Into<String>,
        github_repo: impl Into<String>,
        _asset_prefix: impl Into<String>,
    ) -> Self {
        Self {
            binary_name: binary_name.into(),
            package_name: package_name.into(),
            current_version: current_version.into(),
            github_repo: github_repo.into(),
            github_token_env: None,
            brew_formula: None,
            cargo_install: None,
            cargo_dist_app: None,
        }
    }

    /// Set the env var name holding an optional GitHub token (rate-limit auth).
    pub fn with_github_token_env(mut self, env_var: impl Into<String>) -> Self {
        self.github_token_env = Some(env_var.into());
        self
    }

    pub fn with_brew_formula(mut self, formula: impl Into<String>) -> Self {
        self.brew_formula = Some(formula.into());
        self
    }

    pub fn with_cargo_install(mut self, crate_name: impl Into<String>) -> Self {
        self.cargo_install = Some(crate_name.into());
        self
    }

    pub fn with_cargo_dist_app(mut self, app: impl Into<String>) -> Self {
        self.cargo_dist_app = Some(app.into());
        self
    }

    /// Platform-aware binary file name (appends `.exe` on Windows).
    pub fn binary_file_name(&self) -> String {
        if cfg!(windows) {
            format!("{}.exe", self.binary_name)
        } else {
            self.binary_name.clone()
        }
    }

    /// `https://github.com/<owner/repo>`.
    pub(crate) fn github_url(&self) -> String {
        format!("https://github.com/{}", self.github_repo)
    }
}
