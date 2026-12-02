# UPCR-2026-R9D1D5B5F — Read untracked diff-preview files beneath the repo root

Status: internal implementation change
PR: #3501 (fixes #1646)

The diff preview for a newly created untracked file used to come from `git diff --no-index /dev/null <path>` after a canonical containment check. That let git reopen the path, so a parent directory swapped for an outside-pointing symlink in between could put outside bytes into the preview. The server now opens the file non-blocking beneath a handle for the canonical git root (cap-primitives; `openat2(RESOLVE_BENEATH)` on Linux), refuses anything that is not a regular file (for example a FIFO), reads at most `MAX_DIFF_PREVIEW_BYTES` from that handle, and builds the all-additions unified diff itself.

Wire shape is unchanged: the same `diff --git` / `new file mode` / `--- /dev/null` / `+++` / `@@ -0,0 +1,N @@` text reaches `parse_unified_diff_preview_files`, so the file is still reported as `added`. Paths are quoted only where git would quote them, and executables report `100755`. The one visible behavior change is that Windows hosts now render untracked-file previews instead of a path-only entry. Binary, non-UTF-8, escaping or unreadable files keep the existing path-only fallback.
