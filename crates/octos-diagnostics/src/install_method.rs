//! Install-method detection, product-agnostic.
//!
//! Ported from octoscode's `install_method.rs`, but every product-specific
//! string (formula, package, repo, crate) now comes from the [`ProductSpec`]
//! rather than being hardcoded.
//!
//! Live detection uses path heuristics and environment variables.

use std::path::{Path, PathBuf};

use crate::spec::ProductSpec;

/// How a product binary was installed. Drives upgrade advice (self-update vs.
/// print-the-command) and `doctor`'s fix lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallMethod {
    /// Installed by the cargo-dist shell/PowerShell installer — a receipt is
    /// present and (Stage 3) the binary can self-update in place.
    CargoDistInstaller,
    /// Installed via Homebrew.
    Homebrew,
    /// Installed via npm global.
    Npm,
    /// `cargo install <crate>` from the crates.io registry.
    CargoRegistry,
    /// `cargo install --git …` from the GitHub repo.
    CargoGit,
    /// Anything else (distro package, manual copy, dev build, …).
    Unknown,
}

impl InstallMethod {
    /// Short, stable identifier for `--json` output.
    pub fn id(&self) -> &'static str {
        match self {
            InstallMethod::CargoDistInstaller => "cargo-dist-installer",
            InstallMethod::Homebrew => "homebrew",
            InstallMethod::Npm => "npm",
            InstallMethod::CargoRegistry => "cargo-registry",
            InstallMethod::CargoGit => "cargo-git",
            InstallMethod::Unknown => "unknown",
        }
    }

    /// Human-readable label.
    pub fn label(&self) -> &'static str {
        match self {
            InstallMethod::CargoDistInstaller => "cargo-dist installer (self-updating)",
            InstallMethod::Homebrew => "Homebrew",
            InstallMethod::Npm => "npm (global)",
            InstallMethod::CargoRegistry => "cargo install (crates.io)",
            InstallMethod::CargoGit => "cargo install --git",
            InstallMethod::Unknown => "unknown / distro package",
        }
    }

    /// The exact command the user should run to upgrade, built from the
    /// [`ProductSpec`]. `None` for the self-updating installer (the caller
    /// prints a self-update message instead). For package-manager methods whose
    /// spec field is absent, falls back to the one-line installer hint.
    pub fn upgrade_hint(&self, spec: &ProductSpec) -> Option<String> {
        match self {
            InstallMethod::CargoDistInstaller => None,
            InstallMethod::Homebrew => spec
                .brew_formula
                .as_ref()
                .map(|f| format!("brew update && brew upgrade {f}"))
                .or_else(|| Some(self.installer_hint(spec))),
            // Core no longer publishes to npm (#3533): a legacy npm-global
            // install must move to the installer rather than run an update
            // command that targets the frozen package.
            InstallMethod::Npm => Some(self.installer_hint(spec)),
            InstallMethod::CargoRegistry => spec
                .cargo_install
                .as_ref()
                .map(|c| format!("cargo install {c} --force"))
                .or_else(|| Some(self.installer_hint(spec))),
            InstallMethod::CargoGit => Some(format!(
                "cargo install --git {} {} --force",
                spec.github_url(),
                spec.cargo_install.as_deref().unwrap_or(&spec.binary_name)
            )),
            // No package manager owns the binary; suggest the one-line installer.
            InstallMethod::Unknown => Some(self.installer_hint(spec)),
        }
    }

    /// The one-line cargo-dist installer command for this product.
    fn installer_hint(&self, spec: &ProductSpec) -> String {
        let app = spec.cargo_dist_app.as_deref().unwrap_or(&spec.binary_name);
        format!(
            "curl --proto '=https' --tlsv1.2 -LsSf \
{}/releases/latest/download/{app}-installer.sh | sh",
            spec.github_url()
        )
    }

    /// Whether `update` can mutate the binary in place (only the cargo-dist
    /// installer; everything else defers to its package manager).
    pub fn is_self_updating(&self) -> bool {
        matches!(self, InstallMethod::CargoDistInstaller)
    }

    /// Whether this install is owned by a package manager (or cargo) the user
    /// upgrades through — as opposed to a manual install we can't drive.
    /// `Unknown` is NOT package-managed: there's no owning manager to defer to,
    /// even though `upgrade_hint` offers an advisory `curl | sh` reinstall line.
    pub fn is_package_managed(&self) -> bool {
        matches!(
            self,
            InstallMethod::Homebrew
                | InstallMethod::Npm
                | InstallMethod::CargoRegistry
                | InstallMethod::CargoGit
        )
    }
}

/// Detect the running binary's install method. Check npm first, then Homebrew,
/// then Cargo, since package-manager directories can be nested.
pub fn detect(spec: &ProductSpec) -> InstallMethod {
    let Ok(exe) = std::env::current_exe() else {
        return InstallMethod::Unknown;
    };
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);

    if exe.ancestors().any(|p| p.ends_with("node_modules"))
        || command_path("npm", &["root", "-g"]).is_some_and(|root| exe.starts_with(root))
    {
        return InstallMethod::Npm;
    }
    if exe.starts_with("/opt/homebrew")
        || exe.ancestors().any(|p| p.ends_with("Cellar"))
        || command_path("brew", &["--prefix"]).is_some_and(|prefix| exe.starts_with(prefix))
    {
        return InstallMethod::Homebrew;
    }

    let home = cargo_home();
    if exe.ancestors().any(|p| p.ends_with(".cargo/bin"))
        || home
            .as_ref()
            .is_some_and(|p| exe.starts_with(p.join("bin")))
    {
        return match home.as_deref().and_then(|p| cargo_source_is_git(p, spec)) {
            Some(true) => InstallMethod::CargoGit,
            Some(false) | None => InstallMethod::CargoRegistry,
        };
    }
    InstallMethod::Unknown
}

/// Read a package manager's install path, ignoring failed probes and blank output.
fn command_path(command: &str, args: &[&str]) -> Option<PathBuf> {
    let output = std::process::Command::new(command)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let path = stdout.trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}

fn cargo_home() -> Option<PathBuf> {
    if let Ok(home) = std::env::var("CARGO_HOME") {
        if !home.is_empty() {
            return Some(PathBuf::from(home));
        }
    }
    home_dir().map(|h| h.join(".cargo"))
}

/// Inspect `~/.cargo/.crates2.json` for the recorded source of the crate.
/// Returns `Some(true)` for a git source, `Some(false)` for a registry source,
/// `None` if not found / unparseable. Keys look like
/// `<crate> <version> (registry+https://…)` or `(git+https://…)`.
fn cargo_source_is_git(home: &Path, spec: &ProductSpec) -> Option<bool> {
    let crate_name = spec.cargo_install.as_deref().unwrap_or(&spec.binary_name);
    let path = home.join(".crates2.json");
    let contents = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&contents).ok()?;
    let installs = value.get("installs")?.as_object()?;
    let prefix = format!("{crate_name} ");
    for key in installs.keys() {
        if key.starts_with(&prefix) {
            return Some(key.contains("(git+"));
        }
    }
    None
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}
