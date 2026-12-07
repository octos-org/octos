//! Pure update *planner* (no network, no mutation).

#[cfg(feature = "github")]
use crate::install_method::InstallMethod;
#[cfg(feature = "github")]
use crate::spec::ProductSpec;

/// What the caller's update driver should do. Pure planning only — never
/// executed here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdatePlan {
    /// Current is >= latest; nothing to do.
    UpToDate,
    /// A newer release exists; carries the latest version string.
    UpdateAvailable { latest: String },
    /// A newer release exists but a package manager owns the binary; the caller
    /// should print this command rather than mutate a file it doesn't own.
    DeferToPackageManager { cmd: String },
    /// A newer release exists and the install is self-updating (cargo-dist
    /// receipt); the caller's driver may mutate in place.
    SelfUpdateAllowed,
}

/// Parse a version string into `(major, minor, patch)`, tolerating a leading
/// `v` and trailing pre-release/build metadata (`-rc.1`, `+build`).
#[cfg(feature = "github")]
fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let s = s.trim();
    let s = s.strip_prefix('v').unwrap_or(s);
    let core = s.split(['-', '+']).next().unwrap_or(s);
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

/// Decide what to do given the current version, the latest known version, and
/// the install method. Pure: no IO.
#[cfg(feature = "github")]
pub(crate) fn plan(
    current: &str,
    latest: &str,
    method: &InstallMethod,
    spec: &ProductSpec,
) -> UpdatePlan {
    let (Some(cur), Some(lat)) = (parse_version(current), parse_version(latest)) else {
        return UpdatePlan::UpToDate;
    };
    if lat <= cur {
        return UpdatePlan::UpToDate;
    }
    if method.is_self_updating() {
        return UpdatePlan::SelfUpdateAllowed;
    }
    // Only genuinely package-manager/cargo-owned installs defer to a manager.
    // `Unknown` (manual install) has an advisory installer hint but no owning
    // manager, so it's a plain `UpdateAvailable` — not "package-manager owned".
    match (method.is_package_managed(), method.upgrade_hint(spec)) {
        (true, Some(cmd)) => UpdatePlan::DeferToPackageManager { cmd },
        _ => UpdatePlan::UpdateAvailable {
            latest: latest.to_owned(),
        },
    }
}
