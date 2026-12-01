#!/usr/bin/env python3
"""Keep Linux routing opt-in and fork PRs on hosted runners."""
from pathlib import Path

import yaml

REPO = Path(__file__).resolve().parents[2]
RUNNER = "${{ vars.OCTOS_CI_SELF_HOSTED == 'true' && (github.event_name == 'merge_group' || github.event_name == 'workflow_dispatch' || (github.event_name == 'push' && github.ref == 'refs/heads/main') || (github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name == github.repository)) && fromJSON('[\"self-hosted\",\"linux\",\"x64\",\"octos-ci\"]') || 'ubuntu-latest' }}"
ROUTED = {
    "dashboard",
    "swarm-app",
    "typos",
    "ux-gate-report",
    "bundle-release-check",
    "scope",
    "check",
    "test-octos-agent",
    "test-octos-cli",
    "test-octos-cli-gate",
    "check-matrix",
    "build-linux-x86",
    "e2e-changes",
    "ci-required",
}
# Fork PRs and an unset OCTOS_CI_WINDOWS stay on hosted Windows.
WIN_RUNNER = "${{ vars.OCTOS_CI_WINDOWS == 'true' && github.event_name == 'pull_request' && github.event.pull_request.head.repo.full_name == github.repository && fromJSON('[\"self-hosted\",\"windows\",\"x64\",\"octos-ci-win\"]') || 'windows-latest' }}"
WIN_ROUTED = {
    "check-windows-suite",
    "windows-deploy-script",
    "web-app-base-url-windows",
}
# Main (#3008) routes non-PR macOS jobs to the octos-mac pool when enabled.
MAC_RUNNER = "${{ github.event_name != 'pull_request' && vars.OCTOS_MAC_POOL == 'on' && fromJSON('[\"self-hosted\",\"macOS\",\"ARM64\",\"octos-mac\"]') || 'macos-15' }}"
UNCHANGED = {
    "check-arm": "ubuntu-24.04-arm",
    "check-riscv": "ubuntu-24.04-riscv",
    "check-windows": "windows-latest",
    "check-darwin": MAC_RUNNER,
    "build-macos-arm": MAC_RUNNER,
    "build-linux-arm": "ubuntu-24.04-arm",
    "build-windows": "windows-latest",
    "e2e-tool-regression": MAC_RUNNER,
    "security": MAC_RUNNER,
}


def route(event, *, enabled=True, head_repo="octos-org/octos", ref="refs/heads/topic"):
    eligible = (
        event in {"merge_group", "workflow_dispatch"}
        or (event == "push" and ref == "refs/heads/main")
        or (event == "pull_request" and head_repo == "octos-org/octos")
    )
    return "octos-ci" if enabled and eligible else "ubuntu-latest"


def main() -> None:
    workflow = yaml.safe_load((REPO / ".github/workflows/ci.yml").read_text())
    jobs = workflow["jobs"]
    for name, runner in [(n, RUNNER) for n in ROUTED] + [(n, WIN_RUNNER) for n in WIN_ROUTED]:
        assert jobs[name]["runs-on"] == runner, f"{name} must share the opt-in self-hosted route"
    for name, runner in UNCHANGED.items():
        assert jobs[name]["runs-on"] == runner, f"{name} runner changed unexpectedly"
    # T-0543: reuse the octos-mac rustup instead of re-downloading it per job.
    mac_jobs = [name for name, job in jobs.items() if "octos-mac" in str(job.get("runs-on", ""))]
    assert len(mac_jobs) == 4
    for name in mac_jobs:
        steps = jobs[name]["steps"]
        toolchain = next(i for i, s in enumerate(steps) if "dtolnay/rust-toolchain" in str(s.get("uses", "")))
        step = steps[toolchain - 1]
        assert step.get("run") == "bash scripts/ci-ensure-rustup.sh", name
        assert step["if"] == "runner.environment == 'self-hosted'", name
        assert "checkout" in str(steps[toolchain - 2].get("uses", "")), name
    nightly = yaml.safe_load((REPO / ".github" / "workflows" / "nightly.yml").read_text())
    nightly_mac = [n for n, j in nightly["jobs"].items() if "octos-mac" in str(j.get("runs-on", ""))]
    assert len(nightly_mac) == 2
    for name in nightly_mac:
        steps = nightly["jobs"][name]["steps"]
        toolchain = next(i for i, s in enumerate(steps) if "dtolnay/rust-toolchain" in str(s.get("uses", "")))
        assert steps[toolchain - 1].get("run") == "bash scripts/ci-ensure-rustup.sh", name
    assert "check-arm" in jobs and "test-octos-cli-gate" in jobs
    assert route("pull_request") == "octos-ci"
    assert route("pull_request", head_repo="fork/octos") == "ubuntu-latest"
    assert route("pull_request", enabled=False) == "ubuntu-latest"
    assert route("push") == "ubuntu-latest"
    assert route("push", ref="refs/heads/main") == "octos-ci"
    triggers = workflow[True] if True in workflow else workflow["on"]
    riscv_input = triggers["workflow_dispatch"]["inputs"]["check_riscv"]
    assert riscv_input["type"] == "boolean" and riscv_input["default"] is False
    assert jobs["check-riscv"]["if"] == (
        "github.event_name == 'workflow_dispatch' && inputs.check_riscv"
    )
    # Job-level env cannot reference the `runner` context (evaluated before a
    # runner is assigned). Hosted values stay literal; a first step raises to
    # 16 via $GITHUB_ENV only on self-hosted runners.
    for name, hosted in {
        "check": "1",
        "test-octos-agent": "1",
        "test-octos-cli": "1",
        "check-matrix": "2",
    }.items():
        assert jobs[name]["env"]["CARGO_BUILD_JOBS"] == hosted
        first = jobs[name]["steps"][0]
        assert first["name"] == "Raise build parallelism on self-hosted runner"
        expected_if = "runner.environment == 'self-hosted'"
        if name in {"test-octos-agent", "test-octos-cli", "check-matrix"}:
            # Every compile/test step in these jobs keeps the dedup guard.
            expected_if += " && needs.scope.outputs.main_dedup != 'true'"
        assert first["if"] == expected_if
        assert "CARGO_BUILD_JOBS=16" in first["run"]
    # check-arm and check-riscv keep their literal caps and NO self-hosted
    # parallelism step (16GB ARM-class runners OOM with 16 jobs).
    for name in ("check-arm", "check-riscv"):
        assert jobs[name]["env"]["CARGO_BUILD_JOBS"] == "2"
        assert "Raise build parallelism" not in str(jobs[name]["steps"])

    # The repo-owned macOS pool wraps rustc in sccache; a mid-build server
    # exit must fall back to local compilation (SCCACHE_IGNORE_SERVER_IO_ERROR,
    # jobs 126451389374 and 126539518951).
    for name in ("check-darwin", "build-macos-arm", "e2e-tool-regression"):
        assert jobs[name]["env"]["SCCACHE_IGNORE_SERVER_IO_ERROR"] == "1", (
            f"{name}: sccache server-IO fallback must be enabled"
        )
    for name in ("check-arm", "check-riscv", "check-windows", "check"):
        assert "SCCACHE_IGNORE_SERVER_IO_ERROR" not in str(jobs[name].get("env", {}))

    workflow_text = (REPO / ".github/workflows/ci.yml").read_text()
    assert workflow_text.count("name: Install Linux sandbox prerequisites") == 3
    assert workflow_text.count("name: Verify Linux sandbox prerequisites (self-hosted)") == 3
    # Sandbox setup/verify steps are split by runner class; count per-name.
    install_if = [
        step.get("if", "")
        for name in ("check", "check-arm", "check-riscv")
        for step in jobs[name]["steps"]
        if step.get("name") == "Install Linux sandbox prerequisites"
    ]
    assert len(install_if) == 3
    assert all("runner.environment == 'github-hosted'" in cond for cond in install_if)
    verify_if = [
        step.get("if", "")
        for name in ("check", "check-arm", "check-riscv")
        for step in jobs[name]["steps"]
        if step.get("name") == "Verify Linux sandbox prerequisites (self-hosted)"
    ]
    assert len(verify_if) == 3
    assert all("runner.environment == 'self-hosted'" in cond for cond in verify_if)
    sandbox_check = (REPO / "scripts/check-host-managed-linux-ci.sh").read_text()
    assert "sudo" not in sandbox_check
    assert "apparmor_restrict_unprivileged_userns" not in sandbox_check
    assert "command -v bwrap" in sandbox_check

    bundle = (REPO / "scripts/bundle-release.sh").read_text()
    assert '${CARGO_TARGET_DIR:-target}/release' in bundle
    fixture = (REPO / "scripts/test-bundle-release.sh").read_text()
    assert 'export CARGO_TARGET_DIR="$WORK_DIR/custom-target"' in fixture
    manifests = (REPO / "scripts/validate-skill-manifests.sh").read_text()
    assert 'TARGET_DIR="${CARGO_TARGET_DIR:-$ROOT/target}"' in manifests
    bindings = (REPO / "scripts/check-oup-bindings.py").read_text()
    assert 'os.environ.get("CARGO_TARGET_DIR"' in bindings
    runtime = (REPO / "scripts/tests/test-oup-runtime.py").read_text()
    assert 'os.environ.get("CARGO_TARGET_DIR"' in runtime
    # T-0610 — the e2e serve launch is a dev-profile binary now; the
    # invariant here is honoring CARGO_TARGET_DIR, not the profile (the
    # build/serve profile pairing is pinned by test-ci-e2e-build-profile.py).
    assert '"${CARGO_TARGET_DIR:-target}/debug/octos" serve' in workflow_text
    print(f"self-hosted routing and external-target checks ok ({len(ROUTED)} jobs)")


if __name__ == "__main__":
    main()
