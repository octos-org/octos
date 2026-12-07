use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use super::files::maybe_read;
use super::repository::{Repository, run};
use super::{Result, UNAVAILABLE};

pub(super) struct GitConfig {
    pub name: String,
    pub email: String,
    pub create_reflogs: bool,
}

impl Repository {
    // Parse data only, with Git's own quoting rules and includes disabled.
    // Unknown includes could change identity, encoding, filters or signing.
    pub(super) fn config(&self) -> Result<GitConfig> {
        let mut config = BTreeMap::new();
        let mut inputs = Vec::new();
        let mut global = Vec::new();
        let xdg = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|p| !p.is_empty())
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|p| p.join(".config")));
        if let Some(xdg) = xdg {
            let attrs = xdg.join("git/attributes");
            if attrs.exists() && fs::metadata(&attrs).map_err(|_| UNAVAILABLE)?.len() != 0 {
                return Err(UNAVAILABLE);
            }
            global.push(xdg.join("git/config"));
        }
        if let Some(home) = dirs::home_dir() {
            global.push(home.join(".gitconfig"));
        }
        let mut system = self.command(&self.index);
        system.env_remove("GIT_CONFIG_NOSYSTEM");
        let system = run(system, &["var", "GIT_CONFIG_SYSTEM"], None, 4096)?;
        let system = Path::new(
            std::str::from_utf8(&system)
                .map_err(|_| UNAVAILABLE)?
                .trim_end(),
        );
        if !system.is_absolute() {
            return Err(UNAVAILABLE);
        }
        global.insert(0, system.to_path_buf());
        for path in global {
            match File::open(path) {
                Ok(file) => {
                    let mut bytes = Vec::new();
                    file.take(1024 * 1024 + 1)
                        .read_to_end(&mut bytes)
                        .map_err(|_| UNAVAILABLE)?;
                    if bytes.len() > 1024 * 1024 {
                        return Err(UNAVAILABLE);
                    }
                    inputs.push(bytes);
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return Err(UNAVAILABLE),
            }
        }
        inputs.push(
            maybe_read(&self.git, Path::new("config"), 1024 * 1024)?
                .ok_or(UNAVAILABLE)?
                .0,
        );
        for bytes in inputs {
            let fields = run(
                self.command(&self.index),
                &["config", "--null", "--no-includes", "--file", "-", "--list"],
                Some(&bytes),
                2 * 1024 * 1024,
            )?;
            for field in std::str::from_utf8(&fields)
                .map_err(|_| UNAVAILABLE)?
                .split_terminator('\0')
            {
                let (k, v) = field.split_once('\n').unwrap_or((field, "true"));
                let k = k.to_ascii_lowercase();
                if k.starts_with("include.") || k.starts_with("includeif.") {
                    return Err(UNAVAILABLE);
                }
                config.insert(k, v.to_owned());
            }
        }
        for k in [
            "commit.gpgsign",
            "core.autocrlf",
            "core.sparsecheckout",
            "core.splitindex",
            "core.bare",
        ] {
            if config.get(k).is_some_and(|v| {
                !matches!(
                    v.to_ascii_lowercase().as_str(),
                    "false" | "off" | "no" | "0"
                )
            }) {
                return Err(UNAVAILABLE);
            }
        }
        if config.get("core.filemode").is_some_and(|v| {
            !matches!(v.to_ascii_lowercase().as_str(), "true" | "yes" | "on" | "1")
        }) || config.contains_key("core.attributesfile")
            || config.contains_key("core.worktree")
            || config
                .keys()
                .any(|k| k.starts_with("extensions.") && k != "extensions.objectformat")
        {
            return Err(UNAVAILABLE);
        }
        let ident = |key: &str| {
            config
                .get(key)
                .filter(|v| {
                    !v.trim().is_empty()
                        && v.len() <= 1024
                        && !v.contains(['<', '>'])
                        && !v.chars().any(char::is_control)
                })
                .cloned()
                .ok_or("turn_commit_identity_missing")
        };
        let create_reflogs = match config
            .get("core.logallrefupdates")
            .map(|v| v.to_ascii_lowercase())
            .as_deref()
        {
            None | Some("true" | "yes" | "on" | "1" | "always") => true,
            Some("" | "false" | "no" | "off" | "0") => false,
            _ => return Err(UNAVAILABLE),
        };
        Ok(GitConfig {
            name: ident("user.name")?,
            email: ident("user.email")?,
            create_reflogs,
        })
    }
}
