#!/usr/bin/env python3
"""Nightly Windows ARM64 (#3432): clang-cl only on the hosted runner.

llama.cpp refuses MSVC on ARM, so the hosted windows-11-arm path builds
C/C++ with clang-cl through Ninja. The self-hosted VM keeps its toolchain,
the setup is pinned and runs before cargo, and embed-llama stays on.
"""
import re
from pathlib import Path

import yaml

REPO = Path(__file__).resolve().parents[2]
HOSTED = "runner.environment == 'github-hosted'"
CLANG_ENV = ("CMAKE_GENERATOR=Ninja", "CC_aarch64_pc_windows_msvc=clang-cl",
             "CXX_aarch64_pc_windows_msvc=clang-cl", "CXXFLAGS_aarch64_pc_windows_msvc=/EHsc")


def main() -> None:
    wf = yaml.safe_load((REPO / ".github/workflows/nightly-windows-arm.yml").read_text())
    job = wf["jobs"]["check-windows-arm"]
    steps = job["steps"]
    for scope in (wf, job):
        assert not any(k.startswith(("CC_", "CXX", "CMAKE_GENERATOR"))
                       for k in scope.get("env", {})), "clang-cl must not be lane-wide"
    setup = [i for i, s in enumerate(steps) if any(v in s.get("run", "") for v in CLANG_ENV)]
    assert len(setup) == 1, "exactly one step selects clang-cl"
    assert all(v in steps[setup[0]]["run"] for v in CLANG_ENV)
    dev = [i for i, s in enumerate(steps) if s.get("uses", "").startswith("ilammy/msvc-dev-cmd@")]
    assert len(dev) == 1, "one MSVC developer environment step"
    assert re.fullmatch(r"ilammy/msvc-dev-cmd@[0-9a-f]{40}", steps[dev[0]]["uses"]), "pin by SHA"
    assert steps[dev[0]]["with"]["arch"] == "arm64"
    for i in setup + dev:
        assert steps[i].get("if") == HOSTED, "hosted runner only; the VM keeps MSVC"
    cargo = [i for i, s in enumerate(steps) if "cargo " in s.get("run", "")]
    assert cargo and max(setup + dev) < min(cargo), "toolchain setup precedes cargo"
    assert not any("--no-default-features" in steps[i]["run"] for i in cargo), "keep embed-llama"
    print("nightly-windows-arm structure ok")


if __name__ == "__main__":
    main()
