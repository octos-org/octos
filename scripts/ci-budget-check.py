#!/usr/bin/env python3
"""Checks the CI budget and the PR rules in docs/CI_POLICY.md.

Run by `CI required`; locally: scripts/ci-budget-check.py [--pr N]
"""
import json, os, re, subprocess, sys

REPO = os.environ.get("GITHUB_REPOSITORY", "octos-org/octos")
PR_JOBS = ["check", "check-features", "kept-tests"]
TRUSTED = {"BH3GEI", "anantheparty", "ymote"}
REVIEWERS = TRUSTED | {"alan0x"}
NOT_SOURCE = (".lock", ".md", ".json", ".svg", ".png", ".jpg", ".pdf")
HASH_WORDS = r"sha256|fingerprint|checksum|digest"
HASH_OK_PATHS = r"auth|crypto|oauth|secret|signature|signing|updater|download|webhook|release|install|ci-budget-check"
CEREMONY = {"gate", "latch", "receipt", "evidence", "attestation", "provenance", "contract", "enforcer", "preflight", "ratchet",
            "sentinel", "proof", "invariant"}
# Self-checks: inode comparisons and confirm/authorized/marker files written and read back.
SELF_CHECK = r"\.ino\(\)|\binode\b|\.(confirm|confirmed|authorized|approved|marker)[\"'`]|\b(marker|confirm)_file\b"
errors = []


def gh(path):
    out = subprocess.run(["gh", "api", "--paginate", path], check=True, capture_output=True, text=True).stdout
    return json.loads(out.replace("][", ","))


# Workflows: which jobs run for PRs, their timeouts, the kept-test count.
for name in os.listdir(".github/workflows"):
    text = open(f".github/workflows/{name}").read()
    if not re.search(r"^  (pull_request|merge_group):", text, re.M):
        continue
    jobs = dict(re.findall(r"^  ([\w-]+):\n(.*?)(?=^  [\w-]+:\n|\Z)", text.split("\njobs:\n", 1)[1], re.M | re.S))
    pr_jobs = [j for j, body in jobs.items() if not re.search(r"^    if: .*github.event_name == 'push'", body, re.M)]
    for job in pr_jobs:
        t = re.search(r"^    timeout-minutes: (\d+)", jobs[job], re.M)
        if not t or int(t.group(1)) > 10:
            errors.append(f"{name}: job {job} runs for PRs and needs timeout-minutes <= 10")
    if name == "ci.yml":
        if sorted(pr_jobs) != sorted(PR_JOBS + ["ci-required"]):
            errors.append(f"ci.yml: only {PR_JOBS} may run for PRs; found {pr_jobs}")
        if f"needs: [{', '.join(PR_JOBS)}]" not in jobs.get("ci-required", ""):
            errors.append(f"ci.yml: ci-required must need exactly {PR_JOBS}")
        kept = sum(int(n) for n in re.findall(r"^\s+run (\d+) ", jobs.get("kept-tests", ""), re.M))
        if kept > 30:
            errors.append(f"ci.yml: {kept} kept tests; at most 30")

# The kernel stays small, depends on nothing above it and knows no product feature.
KERNEL = "crates/octos-kernel"
if os.path.isdir(KERNEL):
    manifest = open(f"{KERNEL}/Cargo.toml").read()
    deps = dict(re.findall(r"^(?:\[[\w-]*dependencies\.)?(octos-[\w-]+)\]?\s*(=.*|$)", manifest, re.M))
    required = {name for name, spec in deps.items() if "optional = true" not in spec}
    if set(deps) - {"octos-core", "octos-llm"} or required - {"octos-core"}:
        errors.append(f"{KERNEL} needs octos-core only and may make octos-llm optional; found {sorted(deps)}, required {sorted(required)}")
    if re.search(r"^default\s*=\s*\[\s*[^\]\s]", manifest, re.M):
        errors.append(f"{KERNEL} must have no default features")
    for below in ("octos-core", "octos-llm"):
        if "octos-kernel" in open(f"crates/{below}/Cargo.toml").read():
            errors.append(f"crates/{below} is below the kernel and may not depend on it")
    code = [(os.path.join(d, n), line) for d, _, names in os.walk(f"{KERNEL}/src") for n in sorted(names)
            if n.endswith(".rs") for line in open(os.path.join(d, n)) if line.strip()]
    if len(code) > 3500:
        errors.append(f"{KERNEL} has {len(code)} non-blank lines; at most 3500")
    for path, line in code:
        if re.search(r"team|pptx|browser|voice|autonom|telegram|discord|feishu|wecom|wechat|\boup\b", line, re.I):
            errors.append(f"{path}: product concept in the kernel: {line.strip()[:100]}")

# The crates next to the kernel stay small and depend on it alone: the session
# interface on the kernel, the bare binary on the kernel and that interface.
for crate, allowed, most in (("octos-drivers", {"octos-kernel"}, 500), ("octos-prime", {"octos-kernel", "octos-drivers"}, 1000)):
    if not os.path.isdir(f"crates/{crate}"):
        continue
    manifest = open(f"crates/{crate}/Cargo.toml").read()
    deps = set(re.findall(r"^(?:\[[\w-]*dependencies\.)?(octos-[\w-]+)\]?\s*(?:=|$)", manifest, re.M))
    if deps - allowed:
        errors.append(f"crates/{crate} may depend on {sorted(allowed)} only; found {sorted(deps - allowed)}")
    size = sum(1 for d, _, names in os.walk(f"crates/{crate}/src") for n in names if n.endswith(".rs")
               for line in open(os.path.join(d, n)) if line.strip())
    if size > most:
        errors.append(f"crates/{crate} has {size} non-blank lines; at most {most}")

# The PR itself.
event = os.environ.get("GITHUB_EVENT_NAME")
number = None
if "--pr" in sys.argv:
    number = sys.argv[sys.argv.index("--pr") + 1]
elif event == "pull_request":
    number = json.load(open(os.environ["GITHUB_EVENT_PATH"]))["pull_request"]["number"]
elif event == "merge_group":
    number = re.search(r"/pr-(\d+)-", os.environ["GITHUB_REF"]).group(1)

if number:
    pr = gh(f"repos/{REPO}/pulls/{number}")
    files = gh(f"repos/{REPO}/pulls/{number}/files?per_page=100")
    labels = {label["name"] for label in pr["labels"]}
    author, body = pr["user"]["login"], pr["body"] or ""
    reviews = gh(f"repos/{REPO}/pulls/{number}/reviews?per_page=100")
    approved = {r["user"]["login"] for r in reviews if r["state"] == "APPROVED" and r["commit_id"] == pr["head"]["sha"]}
    source = [f for f in files if not f["filename"].endswith(NOT_SOURCE) and "/static/" not in f["filename"]]
    grows = sum(f["additions"] - f["deletions"] for f in source)

    def is_test(path):
        return re.search(r"(^|/)tests?/|_tests?\.rs$|\.test\.[jt]sx?$", path)

    test_growth = sum(f["additions"] - f["deletions"] for f in files if is_test(f["filename"]))
    for f in files:  # lines after #[cfg(test)] inside a Rust file
        if f["filename"].endswith(".rs") and not is_test(f["filename"]):
            after = (f.get("patch") or "").split("#[cfg(test)]", 1)[1:]
            lines = after[0].splitlines() if after else []
            test_growth += sum(x.startswith("+") for x in lines) - sum(x.startswith("-") for x in lines)

    if any(f["filename"].startswith((".github/workflows/", "scripts/ci-budget-check.py")) for f in files) \
            and author != "BH3GEI" and "BH3GEI" not in approved:
        errors.append("changes CI files; needs BH3GEI as author or an approval from BH3GEI")
    if test_growth > 0 and "keep-test" not in labels:
        errors.append(f"adds {test_growth} net test lines; remove as many as you add (or BH3GEI adds keep-test)")
    if grows > 0 and "large-pr-ok" not in labels and (grows > 600 or len(files) > 20):
        errors.append(f"too large: +{grows} source lines, {len(files)} files (limits 600 and 20; label large-pr-ok)")
    if len(body.split("#", 1)[0].strip()) < 40 and not re.search(r"^#+ *(what|why)", body, re.I | re.M):
        errors.append("body needs what and why")
    if not re.search(r"^#+ *(how it was verified|verification|verified|testing|验证)", body, re.I | re.M):
        errors.append("body needs a 'How it was verified' section")
    if any(f["status"] == "removed" for f in files) or grows < 0:
        if "how to revert" not in body.lower():
            errors.append("deletes code; body needs a 'How to Revert / Restore' section")
    # core-review-ok counts only when BH3GEI added it, and only for trusted authors.
    core_ok = author in TRUSTED and "core-review-ok" in labels and any(
        e["event"] == "labeled" and e["label"]["name"] == "core-review-ok" and e["actor"]["login"] == "BH3GEI"
        for e in gh(f"repos/{REPO}/issues/{number}/events?per_page=100"))
    if sum(f["additions"] - f["deletions"] for f in files if f["filename"].endswith(".md")) > 100 and not core_ok:
        errors.append("more than 100 new lines of Markdown")
    if "allow-lint-ok" not in labels:
        for f in files:
            for line in (f.get("patch") or "").splitlines():
                if f["filename"].endswith(".rs") and line.startswith("+") and \
                        re.search(r"\btodo!\(|\bunimplemented!\(|#!?\[allow\([^)]*(dead_code|unused|clippy::)", line):
                    errors.append(f"{f['filename']}: {line[1:].strip()}")
    for f in source:
        if f["status"] == "added" and f["additions"] > 800 and not core_ok:
            errors.append(f"new file {f['filename']} has {f['additions']} lines (max 800)")
        elif f["status"] != "added" and f["additions"] - f["deletions"] > 30:
            old = subprocess.run(["gh", "api", f"repos/{REPO}/contents/{f['filename']}?ref={pr['base']['sha']}",
                                  "-H", "Accept: application/vnd.github.raw"], capture_output=True, text=True).stdout
            if old.count("\n") > 1500 and not core_ok:
                errors.append(f"{f['filename']} is over 1500 lines and grows by {f['additions'] - f['deletions']} (max 30)")
    def words(name):
        return {w.lower().removesuffix("s") for w in re.findall(r"[A-Z]?[a-z]+|[A-Z]+(?![a-z])", name)}

    if sum(f["additions"] for f in files) > sum(f["deletions"] for f in files):  # net-deletion PRs are exempt
        for f in source:
            path = f["filename"]
            for line in (f.get("patch") or "").splitlines():
                if not line.startswith("+"):
                    continue
                if re.search(HASH_WORDS, line, re.I) and not re.search(HASH_OK_PATHS, path, re.I) and "crypto-ok" not in labels:
                    errors.append(f"{path}: adds a hash/fingerprint outside auth or crypto code: {line[1:].strip()[:100]}")
                if re.search(r"\b(fn|struct|enum|trait|mod)\s+\w*smoke|^\+\s*(name:.*smoke|[\w-]*smoke[\w-]*:\s*$)", line, re.I):
                    errors.append(f"{path}: no smoke tests (Yao 12-01): {line[1:].strip()[:100]}")
                if re.search(SELF_CHECK, line, re.I) and not re.search(HASH_OK_PATHS, path, re.I):
                    errors.append(f"{path}: adds an inode or confirm/marker-file self-check: {line[1:].strip()[:100]}")
                m = re.search(r"\b(struct|enum|trait|mod)\s+(\w+)", line)
                if m and words(m.group(2)) & CEREMONY:
                    errors.append(f"{path}: new {m.group(1)} {m.group(2)}; no Gate/Receipt/Evidence/Proof-style wrappers")
            if f["status"] == "added" and "smoke" in path.lower():
                errors.append(f"new file {path}; no smoke tests (Yao 12-01)")
            if f["status"] == "added" and words(os.path.basename(path)) & CEREMONY:
                errors.append(f"new file {path}; no Gate/Receipt/Evidence/Proof-style modules")
            if f["status"] == "added" and path.startswith(("scripts/", ".github/")) and author not in REVIEWERS:
                errors.append(f"new file {path}; only core maintainers add scripts or CI files")
    # Deleting comments to pad the line count (Yao 12-01 21:11).
    removed = [line[1:].strip() for f in source for line in (f.get("patch") or "").splitlines()
               if line.startswith("-") and not line.startswith("---") and line[1:].strip()]
    comments = sum(line.startswith(("//", "/*")) for line in removed)
    if comments > 300 and comments > len(removed) - comments and "comment-cut-ok" not in labels:
        errors.append(f"deletes {comments} comment lines and only {len(removed) - comments} code lines; "
                      "slimming by deleting comments does not count")
    if grows > 0 and author not in TRUSTED and not approved & REVIEWERS:
        errors.append(f"{author} grows the source; needs an approval on this head from one of {sorted(REVIEWERS)}")

for e in errors:
    print(f"::error::{e}")
sys.exit(1 if errors else 0)
