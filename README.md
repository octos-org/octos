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

## The kernel alone: `octos-minimal`

The kernel also ships by itself, as one executable of about 3 MB: the loop,
one model endpoint, and a shell tool with three file tools. It contains no
server, dashboard, MCP, browser, memory or skills, and installing it puts one
file on the machine: no service, no configuration directory, nothing in
`~/.octos`. It is a separate executable built from the same kernel crates, so
it leaves an existing `octos` installation as it is, and the full `octos`
keeps every command and feature it has.

Build it without the rest of this repository's dependencies:

```bash
python3 scripts/export-minimal.py /tmp/octos-minimal-src     # four crates, no git dependency
cd /tmp/octos-minimal-src && cargo build --release -p octos-drivers --features minimal
mkdir -p ~/.local/bin && install target/release/octos-kernel ~/.local/bin/octos-minimal
```

From the next tagged release on, prebuilt archives
(`octos-minimal-<target>.tar.gz`, for Linux x86-64/ARM64 as static files,
macOS ARM64/x86-64 and Windows x86-64) are attached to the GitHub release.

Run it against any OpenAI-compatible or Anthropic endpoint. It is configured
by flags and environment variables only:

```bash
export OPENAI_API_KEY=... OPENAI_BASE_URL=https://your-endpoint/v1 OPENAI_MODEL=your-model
octos-minimal --tools bash,read,write,edit                   # a conversation: one message per line
octos-minimal --tools bash,read,write,edit -m "fix the failing test"   # one message, then exit
```

For an Anthropic endpoint, add `--api-type anthropic`; the variables are then
`ANTHROPIC_API_KEY`, `ANTHROPIC_BASE_URL` and `ANTHROPIC_MODEL`.

The shell tool runs commands in the current directory without approval or
sandbox; add `--ext approve` to confirm each tool call. `octos-minimal --help`
lists the rest. The same entry is available in the full binary as
`octos --minimal`.

## Documentation

- [Documentation site](https://octos-org.github.io/octos/) (sources in [book/](book) and [book-zh/](book-zh))
- [Runtime architecture](docs/ARCHITECTURE.md)
- [OUP specification](api/OCTOS_UI_PROTOCOL_V1_SPEC_2026-04-24.md)
- [Upgrading to v2.1](docs/UPGRADE-v2.1.0.md)
- [Contributing](CONTRIBUTING.md) and [guidance for coding agents](AGENTS.md)

## License

Apache-2.0. See [LICENSE](LICENSE).
