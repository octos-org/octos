# Installation & Deployment

> **Octos 2.x** — These instructions apply to [release/v2](https://github.com/octos-org/octos/tree/release/v2). For 3.0, see the [installation and migration instructions](https://github.com/octos-org/octos/blob/main/README.md#upgrading-from-2x).

## Prerequisites

| Requirement | Version | Notes |
|------------|---------|-------|
| Rust | 1.85.0+ | Install via [rustup.rs](https://rustup.rs) |
| macOS | 13+ | Apple Silicon or Intel |
| Linux | glibc 2.31+ | Ubuntu 20.04+, Debian 11+, Fedora 34+ |
| Windows | 10/11 | Native build or WSL2 |

You also need an API key from at least one supported LLM provider.

### Optional Dependencies

| Dependency | Used For | Install |
|-----------|----------|---------|
| Node.js | PPTX creation skill | `brew install node` / `apt install nodejs` |
| ffmpeg | Media/video skills | `brew install ffmpeg` / `apt install ffmpeg` |
| Chrome/Chromium | Browser automation tool | `brew install --cask chromium` |
| LibreOffice | Office document conversion | `brew install --cask libreoffice` |
| Poppler | PDF rendering (`pdftoppm`) | `brew install poppler` / `apt install poppler-utils` |

## Prebuilt Release Assets

The fastest install path is the published bundle — no repo clone, Rust, or
Node.js needed. The release ships `install.sh`, per-platform
`octos-bundle-<target>` archives (Linux x86-64/ARM64, macOS ARM64, Windows
x86-64) and a `.sha256` sidecar for each archive, plus `octos-doctor.sh`.

```bash
# Install the v2.1.0 preview bundle and register the background service
# (the script defaults to releases/latest, so pin the preview tag):
curl -fsSL https://github.com/octos-org/octos/releases/download/v2.1.0-rc.1/install.sh | bash -s -- --version v2.1.0-rc.1

# Pin a specific release instead of the default (latest):
curl -fsSL https://github.com/octos-org/octos/releases/download/v2.1.0-rc.1/install.sh   | bash -s -- --version v2.1.0-rc.1 --prefix ~/.octos/bin --port 8080
```

What the script does, in order: download `octos-bundle-<target>` and its
`.sha256` sidecar, verify the archive against the sidecar
(`sha256sum -c`-compatible line), extract into `~/.octos/bin` (override with
`--prefix`), write the configuration, and register the service.

**sudo boundary:** the binary install lives entirely in your home directory,
but service registration (`octos-serve` systemd unit on Linux,
`io.octos.serve` LaunchDaemon on macOS) uses `sudo systemctl` / `sudo
launchctl`. On machines without sudo, skip the service and run directly —
the checksum sidecar is published next to every bundle:

```bash
set -e   # stop on any failed download or verification
TAG=v2.1.0-rc.1
TARGET=x86_64-unknown-linux-gnu   # see the release page for your platform
curl -fSLO "https://github.com/octos-org/octos/releases/download/${TAG}/octos-bundle-${TARGET}.tar.gz"
curl -fSLO "https://github.com/octos-org/octos/releases/download/${TAG}/octos-bundle-${TARGET}.tar.gz.sha256"
sha256sum -c "octos-bundle-${TARGET}.tar.gz.sha256"
mkdir -p ~/.octos/bin
tar xzf "octos-bundle-${TARGET}.tar.gz" -C ~/.octos/bin
~/.octos/bin/octos serve --port 8080   # dashboard at http://127.0.0.1:8080/admin/
```

`install.sh --uninstall` removes services and binaries;
`install.sh --doctor` checks installation and service health. Upgrading
swaps the binary for a newer bundle — the exact swap/rollback commands and
the v2.1.0 Chat-workspace layout constraints are in
[Upgrading to Octos v2.1.0](https://github.com/octos-org/octos/blob/release/v2/docs/UPGRADE-v2.1.0.md).

## Build from Source

```bash
git clone --branch release/v2 https://github.com/octos-org/octos
cd octos

# Recommended: canonical feature set.
# Includes the REST API + dashboard (`octos serve`) and the common
# messaging channel adapters — this is the set CI builds. (Release
# workflows use a similar set; check .github/workflows for the exact
# release features.) Add any other channel you need (email,
# matrix) from the list below.
cargo install --path crates/octos-cli \
    --features "api,telegram,discord,feishu,wecom,wecom-bot,audio_mp3"

# Minimal: CLI + chat + gateway with CLI channel only.
# This produces a binary that does NOT have `octos serve` (the api
# feature is what registers that subcommand) and that has no
# messaging channel adapters compiled in.
cargo install --path crates/octos-cli

# Trim the feature list to your needs. Available channel features:
#   telegram, discord, feishu, email, wecom, wecom-bot, matrix
# Required for `octos serve`: api
# Other features: git (gitoxide), ast (tree-sitter),
#   audio_mp3 (MP3 decoding for audio workspace-contract validation)
# Note: the browser tool (headless Chrome via CDP) is always compiled
# in — there is no `browser` feature.
cargo install --path crates/octos-cli --features "api,telegram"

# Verify
octos --version
```

## Deploy Script

For a streamlined installation, use the deploy script:

```bash
# Minimal install (CLI + chat only)
./scripts/local-tenant-deploy.sh --minimal

# Full install (all channels + dashboard + app-skills)
./scripts/local-tenant-deploy.sh --full

# Custom channels
./scripts/local-tenant-deploy.sh --channels telegram,discord,api
```

<a id="node-name-guidelines"></a>
### Node Name Guidelines

For cloud signup and managed tenant installs, the node name becomes both the tenant id and the public subdomain, for example `alice.your-cloud.example`.

- Use 1 to 64 characters.
- Allowed characters are lowercase letters, numbers, and hyphens.
- Do not start or end the name with a hyphen.
- Choose something stable and easy to remember, because reinstall, support, and diagnostics may refer to the same node name later.
- Avoid temporary names tied to a one-off machine state if you expect to reuse the same public address.

## Platform-Specific Instructions

### NixOS

If you use Nix, Octos provides a flake with packages, a development shell, and NixOS / nix-darwin modules. See the [Nix](nix.md) page for details.

### macOS

```bash
# 1. Install Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"

# 2. Install optional deps
brew install node ffmpeg poppler
brew install --cask libreoffice

# 3. Clone and deploy
git clone --branch release/v2 https://github.com/octos-org/octos.git
cd octos
./scripts/local-tenant-deploy.sh --full

# 4. Set API key and run
export ANTHROPIC_API_KEY=sk-ant-...
octos chat
```

**Background service (launchd system daemon):**

The deploy script creates `/Library/LaunchDaemons/io.octos.serve.plist`.

```bash
# Start service (requires sudo)
sudo launchctl load /Library/LaunchDaemons/io.octos.serve.plist

# Stop service
sudo launchctl unload /Library/LaunchDaemons/io.octos.serve.plist

# Check status
sudo launchctl print system/io.octos.serve

# View logs
tail -f ~/.octos/serve.log
```

### Linux (Ubuntu/Debian)

```bash
# 1. Install system deps
sudo apt update
sudo apt install -y build-essential pkg-config libssl-dev

# 2. Install Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
source "$HOME/.cargo/env"

# 3. Install optional deps
sudo apt install -y nodejs npm ffmpeg poppler-utils

# 4. Clone and deploy
git clone --branch release/v2 https://github.com/octos-org/octos.git
cd octos
./scripts/local-tenant-deploy.sh --full

# 5. Set API key and run
export ANTHROPIC_API_KEY=sk-ant-...
octos chat
```

**Background service (systemd system unit):**

The deploy script creates `/etc/systemd/system/octos-serve.service`.

```bash
# Start service
sudo systemctl start octos-serve

# Enable on boot
sudo systemctl enable octos-serve

# Check status
sudo systemctl status octos-serve

# View logs
sudo journalctl -u octos-serve -f

# Stop service
sudo systemctl stop octos-serve
```

### Linux (Fedora/RHEL)

```bash
# System deps
sudo dnf install -y gcc pkg-config openssl-devel

# Then follow Ubuntu steps from step 2 onward
```

### Windows (Native)

Octos builds and runs natively on Windows. Shell commands are executed via `cmd /C`.

```powershell
# 1. Install Rust (download rustup-init.exe from https://rustup.rs)
rustup-init.exe

# 2. Clone and build with the canonical feature set
#    (omit features only if you just want `octos chat`; `octos serve`
#    requires the `api` feature).
git clone --branch release/v2 https://github.com/octos-org/octos.git
cd octos
cargo install --path crates/octos-cli `
    --features "api,telegram,discord,feishu,wecom,wecom-bot,audio_mp3"

# 3. Set API key and run
$env:ANTHROPIC_API_KEY = "sk-ant-..."
octos chat
```

**Windows notes:**

- Sandbox is disabled on Windows (no bubblewrap/sandbox-exec equivalent); shell commands run without isolation. Docker sandbox mode still works if Docker Desktop is installed.
- API keys are stored via Windows Credential Manager.
- Process management uses `taskkill` for cleanup.

### Windows (WSL2)

Alternatively, use WSL2 for a Linux environment:

```powershell
# 1. Install WSL2 (PowerShell as admin)
wsl --install -d Ubuntu

# 2. Open Ubuntu terminal, then follow Linux (Ubuntu) steps above
```

When running `octos serve` inside WSL2, the dashboard is accessible from your Windows browser at `http://localhost:50080` (WSL2 auto-forwards ports).

## Docker

```bash
docker compose --profile gateway up -d
```

## Deploy Script Reference

```
./scripts/local-tenant-deploy.sh [OPTIONS]

Options:
  --minimal          CLI + chat only (no channels, no dashboard)
  --full             All channels + dashboard + app-skills
  --channels LIST    Comma-separated: telegram,discord,feishu,email,wecom
  --no-skills        Skip building app-skills
  --no-service       Skip launchd/systemd service setup
  --uninstall        Remove binaries and service files
  --debug            Build in debug mode (faster compile, larger binary)
  --prefix DIR       Install prefix (default: ~/.cargo/bin)
  --no-tunnel        Skip frpc tunnel setup even in --full mode
  --tenant-name NAME Tenant subdomain (e.g. "alice")
  --frps-token TOKEN shared frps auth token
  --frps-server ADDR frps relay server address (required for the tunnel, no default;
                     e.g. a DNS-only host such as frps.example.com. Also FRPS_SERVER.
                     Without it, tunnel setup is skipped)
  --ssh-port PORT    SSH tunnel remote port (default: 6001)
  --domain DOMAIN    Tunnel domain (default: octos-cloud.org)
  --auth-token TOKEN Dashboard auth token (default: auto-generated)
```

For Windows native installs, use `.\scripts\install.ps1` (PowerShell).

**What the script does:**

1. Checks prerequisites (Rust, platform deps)
2. Builds the `octos` binary with selected features
3. Builds app-skill binaries (unless `--no-skills`)
4. Signs binaries on macOS (ad-hoc codesign)
5. Creates the runtime data directory and writes `~/.octos/config.json` with `mode = "local"` or `mode = "tenant"`
6. Creates a background service when dashboard/API features are enabled
7. Optionally configures the `frpc` tunnel for tenant deployments

For hosted deployments behind Cloudflare, keep the public site on the apex/wildcard domain and use a separate DNS-only hostname such as `frps.example.com` for the raw `frps` control port.

**Uninstall / purge:**

```bash
./scripts/local-tenant-deploy.sh --uninstall
./scripts/local-tenant-deploy.sh --purge
./scripts/local-tenant-deploy.sh --uninstall --purge
```

- `--uninstall` removes binaries, `octos serve`, and `frpc` service files.
- `--purge` removes the local data directory only.
- `--uninstall --purge` does both.

## Post-Install Verification

### Set API Keys

Set at least one LLM provider key:

```bash
# Add to ~/.bashrc, ~/.zshrc, or ~/.profile
export ANTHROPIC_API_KEY=sk-ant-...
# Or
export OPENAI_API_KEY=sk-...
# Or use OAuth login
octos auth login --provider openai
```

### Verify

```bash
octos --version              # Check binary
octos status                 # Check config + API keys
octos chat --message "Hello" # Quick test
```

## Upgrading

```bash
cd octos
git pull origin main
./scripts/local-tenant-deploy.sh --full   # Rebuilds and reinstalls

# If running as a service, restart it:
# macOS:
sudo launchctl unload /Library/LaunchDaemons/io.octos.serve.plist
sudo launchctl load /Library/LaunchDaemons/io.octos.serve.plist
# Linux:
sudo systemctl restart octos-serve
```

## Troubleshooting

| Problem | Solution |
|---------|----------|
| `octos: command not found` | Add `~/.cargo/bin` to PATH: `export PATH="$HOME/.cargo/bin:$PATH"` |
| Build fails on Linux | Install `build-essential pkg-config libssl-dev` |
| macOS codesign warning | Run: `codesign -s - ~/.cargo/bin/octos` |
| Dashboard not accessible | Check port: `octos serve --port 50080`, open `http://localhost:50080` |
| WSL2 port not forwarded | Restart WSL: `wsl --shutdown` then reopen terminal |
| Service won't start | Check logs: `tail -f ~/.octos/serve.log` or `journalctl --user -u octos-serve` |
| API key not found | Ensure env var is set in the service environment, not just your shell |
