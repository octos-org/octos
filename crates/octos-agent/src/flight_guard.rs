// Not compiled: negative case for scripts/ci-budget-check.py rules 8 and 9.
use std::os::unix::fs::MetadataExt;

pub struct ReplyGuard;

pub fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    a.ino() == b.ino()
}

pub fn approve(dir: &std::path::Path) -> std::io::Result<()> {
    std::fs::write(dir.join("turn.confirm"), b"ok")
}
