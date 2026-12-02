# 测试

CI 规则见 `docs/CI_POLICY.md`。每个 PR 和合并队列都会运行
`cargo fmt --all -- --check`、Linux 上的全工作区编译、前端类型检查和构建，以及
保留的 Rust 测试（`.github/workflows/ci.yml` 的 `kept-tests` job）。功能靠真实模型的真实使用来验证。Windows 和 macOS 的编译在合入后和每晚运行。

## 本地运行

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
```
