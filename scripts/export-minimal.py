#!/usr/bin/env python3
"""Write the sources of `octos --minimal` as a workspace of their own.

usage: scripts/export-minimal.py OUT_DIR

OUT_DIR gets the four crates the minimal binary is built from and a root
manifest that names only what they use, so `cargo build --release` there
needs none of the other crates of this repository or their dependencies.
Features the minimal binary does not use are taken out of the copied
manifests together with their dependencies, so nothing is fetched for them
and no git dependency is left. The lock file is copied; cargo drops the
entries the small workspace has no use for and keeps the versions of the
rest. That first build rewrites the lock file, so it is refused under
`--locked`. The repository's `[patch.crates-io]` is left out on purpose: it
patches crates these four do not use.
"""
import re
import shutil
import sys
from pathlib import Path

CRATES = ["octos-core", "octos-llm", "octos-kernel", "octos-drivers"]
# Features the minimal binary is built without. The export turns them off
# and removes the dependencies only they bring, so cargo does not resolve or
# download those at all; the sources they guard stay and are compiled out.
LEFT_OUT = {"octos-llm": ["oasp", "responses", "vertex"]}
ROOT = Path(__file__).resolve().parent.parent


def section(text, name):
    """The lines of one table of the root manifest, without its header."""
    body = re.search(rf"^\[{re.escape(name)}\]\n(.*?)(?=^\[|\Z)", text, re.M | re.S)
    return body.group(1).strip("\n")


def without_features(manifest, features):
    """A crate manifest in which these features are off and bring nothing."""
    for feature in features:
        line = re.search(rf"^{feature} = \[(.*)\]\n", manifest, re.M)
        for dependency in re.findall(r'"dep:([\w-]+)"', line.group(1)):
            pattern = rf"^{dependency} = .*optional = true.*\n"
            manifest, removed = re.subn(pattern, "", manifest, flags=re.M)
            assert removed == 1, f"{dependency}: expected one optional dependency line"
        # The name stays, so `cfg(feature = "…")` in the sources is still known.
        manifest = manifest.replace(line.group(0), f"{feature} = []\n")
        default = re.search(r"^default = \[(.*)\]\n", manifest, re.M)
        kept = [name for name in re.findall(r'"([\w-]+)"', default.group(1)) if name != feature]
        manifest = manifest.replace(
            default.group(0), "default = [" + ", ".join(f'"{name}"' for name in kept) + "]\n"
        )
    return manifest


def main():
    out = Path(sys.argv[1])
    root = (ROOT / "Cargo.toml").read_text()
    used = set()
    for crate in CRATES:
        shutil.copytree(ROOT / "crates" / crate, out / "crates" / crate, dirs_exist_ok=True)
        manifest = (ROOT / "crates" / crate / "Cargo.toml").read_text()
        manifest = without_features(manifest, LEFT_OUT.get(crate, []))
        (out / "crates" / crate / "Cargo.toml").write_text(manifest)
        used.update(re.findall(r"^([\w-]+)\s*=\s*\{[^}\n]*workspace\s*=\s*true", manifest, re.M))
        used.update(re.findall(r"^([\w-]+)\.workspace\s*=\s*true", manifest, re.M))
    dependencies = [
        line
        for line in section(root, "workspace.dependencies").split("\n")
        if line.split(" = ")[0] in used
    ]
    members = ", ".join(f'"crates/{crate}"' for crate in CRATES)
    (out / "Cargo.toml").write_text(
        f"""# Written by scripts/export-minimal.py of the octos repository; edit there.
[workspace]
resolver = "2"
members = [{members}]

[workspace.package]
{section(root, "workspace.package")}

[workspace.lints.rust]
{section(root, "workspace.lints.rust")}

[workspace.dependencies]
{chr(10).join(dependencies)}

# One small executable: `cargo build --release -p octos-drivers --features minimal`.
[profile.release]
opt-level = "z"
lto = true
codegen-units = 1
strip = true
"""
    )
    # `model_catalog.json` is compiled into octos-llm from the repository root.
    for name in ["Cargo.lock", "LICENSE", "model_catalog.json"]:
        shutil.copy(ROOT / name, out / name)


if __name__ == "__main__":
    main()
