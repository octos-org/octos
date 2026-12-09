<div align="center">

<img src="docs/images/octos-logo.svg" alt="Octos logo" width="128" height="128">

</div>

# Octos

**An AI agent harness framework, written in Rust.** [中文](README-zh.md)

At the center is the kernel ([`octos-kernel`](crates/octos-kernel)): one loop
that streams the model, runs the tools it asks for, and keeps one linear,
compacted session. Everything else is a layer around it: model providers,
tools, sandboxing, memory, skills, sessions, and the server that hosts the
runtime behind **OUP** (the Octos UI Protocol, JSON-RPC 2.0). Product features
live in the clients, such as [Octoscode Web](https://github.com/octos-org/octoscode-web)
and [Octoscode](https://github.com/octos-org/octoscode), not in this repository.

## Install

Install the prebuilt runtime (Linux x86-64/ARM64, macOS ARM64, Windows x86-64):

```bash
curl -fsSL https://github.com/octos-org/octos/releases/download/v2.1.0-rc.1/install.sh | bash -s -- --version v2.1.0-rc.1
```

The script checks the bundle against its `.sha256` file and installs under `~/.octos/bin`.
Run `install.sh --help` for `--prefix`, `--port`, `--uninstall` and `--doctor`.
Registering the background service needs sudo; without it, run the binary
directly.

Or build from source:

```bash
cargo install --path crates/octos-cli --features "api,telegram,discord,feishu,wecom,wecom-bot,audio_mp3"
```

The default `embed-llama` feature needs cmake and a C++ toolchain. Use
`--no-default-features --features api` to skip it.

## Run

```bash
octos init                      # create a profile and pick a model provider
octos serve --port 8080         # host the runtime; dashboard at http://127.0.0.1:8080
octos serve --stdio             # speak OUP on stdin/stdout to an embedding host
octos chat                      # interactive terminal session
```

To embed Octos instead of hosting it, depend on the crates (pin them all to one
revision) and start from `octos-kernel` or `octos-agent`.

## Documentation

- [Documentation site](https://octos-org.github.io/octos/) (sources in [book/](book) and [book-zh/](book-zh))
- [Runtime architecture](docs/ARCHITECTURE.md)
- [OUP specification](api/OCTOS_UI_PROTOCOL_V1_SPEC_2026-04-24.md)
- [Upgrading to v2.1](docs/UPGRADE-v2.1.0.md)
- [Contributing](CONTRIBUTING.md) and [guidance for coding agents](AGENTS.md)

## License

Apache-2.0. See [LICENSE](LICENSE).
