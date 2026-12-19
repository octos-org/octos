use std::process::Command;

use octos_harness::sandbox::SANDBOX_HELPER_ARG;

#[test]
fn octos_binary_dispatches_sandbox_helper_before_clap() {
    let bin = env!("CARGO_BIN_EXE_octos");
    let out = Command::new(bin)
        .args([SANDBOX_HELPER_ARG, "--unknown-flag"])
        .output()
        .expect("spawn octos helper");
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("octos sandbox helper"),
        "expected sandbox helper stderr, got: {stderr}"
    );
}
