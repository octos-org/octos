<div align="center">

<img src="docs/images/octos-logo.svg" alt="Octos logo" width="128" height="128">

</div>

# Octos

**用 Rust 编写的 AI Agent Harness 框架。** [English](README.md)

中心是内核（[`octos-kernel`](crates/octos-kernel)）：一个循环，向模型发请求并流式读取回复，执行模型要求的工具调用，
维护一条线性、会做压缩的会话。其余都是围绕内核的外层：模型提供方、工具、沙箱、
记忆、技能、会话，以及通过 **OUP**（Octos UI 协议，JSON-RPC 2.0）对外提供运行时
的服务端。产品功能在客户端里，例如
[Octoscode Web](https://github.com/octos-org/octoscode-web) 和
[Octoscode](https://github.com/octos-org/octoscode)，不在本仓库。

## 安装

安装预编译运行时（Linux x86-64/ARM64、macOS ARM64、Windows x86-64）：

```bash
curl -fsSL https://github.com/octos-org/octos/releases/download/v2.1.0-rc.1/install.sh | bash -s -- --version v2.1.0-rc.1
```

脚本会用 `.sha256` 文件校验安装包，并安装到 `~/.octos/bin`。`install.sh --help` 可查看
`--prefix`、`--port`、`--uninstall` 和 `--doctor`。注册后台服务需要 sudo；没有
sudo 时直接运行二进制即可。

也可以从源码构建：

```bash
cargo install --path crates/octos-cli --features "api,telegram,discord,feishu,wecom,wecom-bot,audio_mp3"
```

默认的 `embed-llama` 特性需要 cmake 和 C++ 工具链，加
`--no-default-features --features api` 可跳过。

## 运行

```bash
octos init                      # 创建 profile，选择模型提供方
octos serve --port 8080         # 托管运行时；控制台在 http://127.0.0.1:8080
octos serve --stdio             # 通过 stdin/stdout 与宿主程序走 OUP
octos chat                      # 终端交互会话
```

若要嵌入而不是托管，直接依赖各 crate（全部固定到同一个修订版本），从
`octos-kernel` 或 `octos-agent` 开始。

## 文档

- [文档站](https://octos-org.github.io/octos/zh/)（源文件在 [book-zh/](book-zh) 和 [book/](book)）
- [运行时架构](docs/ARCHITECTURE.md)
- [OUP 规范](api/OCTOS_UI_PROTOCOL_V1_SPEC_2026-04-24.md)
- [升级到 v2.1](docs/UPGRADE-v2.1.0.md)
- [贡献指南](CONTRIBUTING.md)、[编码 Agent 须知](AGENTS.md)

## 许可

Apache-2.0，见 [LICENSE](LICENSE)。
