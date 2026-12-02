#!/usr/bin/env python3
"""CI duration budget and workflow-ownership guard. Runs in `CI required`.

Budget (every workflow that runs on pull_request or merge_group):
  - in ci.yml, the jobs that run for PRs and the merge queue are exactly
    REQUIRED_JOBS plus `ci-required`, and `ci-required` needs exactly
    REQUIRED_JOBS (Windows/macOS compile and any new job stay post-merge);
  - every such job, in any workflow, sets timeout-minutes <= MAX_TIMEOUT;
  - the kept-tests step runs at most MAX_KEPT_TESTS tests.

Ownership (pull_request and merge_group only, needs GH_TOKEN): a PR that
touches GUARDED paths must be authored by OWNER or carry an APPROVED review
from OWNER. After OWNER approves, re-run the failed `CI required` job.

Usage: scripts/ci-budget-check.py [--no-pr | --pr N]
"""
import json
import os
import re
import subprocess
import sys

REQUIRED_JOBS = {"check", "frontend", "kept-tests", "smoke"}
MAX_TIMEOUT = 10
MAX_KEPT_TESTS = 30
OWNER = "BH3GEI"
MAX_NET_LINES = 600
MAX_FILES = 20
MAX_DOC_LINES = 100
LARGE_FILE = 1500
MAX_LARGE_FILE_GROWTH = 30
MAX_NEW_FILE = 800
TRUSTED_AUTHORS = {"BH3GEI", "anantheparty", "ymote"}
MAINTAINERS = {"BH3GEI", "anantheparty", "ymote", "alan0x"}
LINT_DODGES = re.compile(r"^\+.*(\btodo!\s*\(|\bunimplemented!\s*\(|#!?\[allow\([^)]*(dead_code|unused|clippy::))")
NOT_SOURCE = (".lock", "package-lock.json", ".md", ".svg", ".png", ".jpg", ".pdf", ".json")
GENERATED = ("crates/octos-cli/static/",)
BODY_SECTIONS = (
    ("what/why", r"^([-*]\s*)?(#+\s*|\*\*)?(what|why|summary|motivation|改什么|为什么|变更|背景)"),
    ("verification", r"^([-*]\s*)?(#+\s*|\*\*)?(how (it was |this was )?(verified|tested)|verification|verified|testing|test plan|tests?:|验证|怎么验证|实测)"),
)
GUARDED = (".github/workflows/", ".github/CODEOWNERS", "e2e/smoke/", "scripts/ci-budget-check.py")
WORKFLOWS = ".github/workflows"
PR_EVENTS = ("pull_request", "merge_group")

errors = []


def load(path):
    try:
        import yaml  # noqa: PLC0415
        with open(path) as f:
            return yaml.load(f, Loader=yaml.BaseLoader)
    except ImportError:
        pass
    for cmd in (["yq", "-o=json", path],
                ["ruby", "-ryaml", "-rjson", "-e", "puts JSON.dump(YAML.load_file(ARGV[0]))", path]):
        try:
            return json.loads(subprocess.run(cmd, check=True, capture_output=True, text=True).stdout)
        except FileNotFoundError:
            continue
    sys.exit("no YAML parser: install PyYAML, yq or ruby")


def triggers(doc):
    on = doc.get("on", doc.get(True, doc.get("true", {})))
    if isinstance(on, str):
        return {on}
    if isinstance(on, list):
        return set(on)
    return set(on or {})


def runs_for_prs(job):
    cond = str(job.get("if", ""))
    if "github.event_name" not in cond:
        return True
    return any(e in cond for e in PR_EVENTS)


def check_budget():
    for name in sorted(os.listdir(WORKFLOWS)):
        if not name.endswith((".yml", ".yaml")):
            continue
        path = os.path.join(WORKFLOWS, name)
        doc = load(path) or {}
        if not triggers(doc) & set(PR_EVENTS):
            continue
        jobs = doc.get("jobs", {}) or {}
        pr_jobs = {k for k, v in jobs.items() if runs_for_prs(v or {})}
        for job in sorted(pr_jobs):
            t = str((jobs[job] or {}).get("timeout-minutes", ""))
            if not t.isdigit() or int(t) > MAX_TIMEOUT:
                errors.append(f"{name}: job `{job}` runs for PRs and needs timeout-minutes <= {MAX_TIMEOUT} (has {t or 'none'})")
        if name != "ci.yml":
            continue
        extra = pr_jobs - REQUIRED_JOBS - {"ci-required"}
        if extra:
            errors.append(f"ci.yml: only {sorted(REQUIRED_JOBS)} may run for PRs and the merge queue; also found {sorted(extra)}")
        missing = REQUIRED_JOBS - pr_jobs
        if missing:
            errors.append(f"ci.yml: required jobs missing for PRs: {sorted(missing)}")
        needs = (jobs.get("ci-required") or {}).get("needs", [])
        needs = {needs} if isinstance(needs, str) else set(needs)
        if needs != REQUIRED_JOBS:
            errors.append(f"ci.yml: `ci-required` must need exactly {sorted(REQUIRED_JOBS)}; has {sorted(needs)}")
        steps = (jobs.get("kept-tests") or {}).get("steps", [])
        script = "\n".join(str(s.get("run", "")) for s in steps if isinstance(s, dict))
        kept = sum(int(n) for n in re.findall(r"^\s*run (\d+) ", script, re.M))
        if kept > MAX_KEPT_TESTS:
            errors.append(f"ci.yml: kept-tests runs {kept} tests; the budget is {MAX_KEPT_TESTS}")
        print(f"ci.yml: PR jobs {sorted(pr_jobs)}, kept tests {kept}")


def gh(path, items=False):
    args = ["gh", "api", path] + (["--paginate", "--jq", ".[] | @json"] if items else [])
    out = subprocess.run(args, check=True, capture_output=True, text=True).stdout
    return [json.loads(line) for line in out.splitlines() if line] if items else json.loads(out)


def pr_number():
    event = os.environ.get("GITHUB_EVENT_NAME", "")
    if "--pr" in sys.argv:
        return int(sys.argv[sys.argv.index("--pr") + 1])
    if event == "pull_request":
        with open(os.environ["GITHUB_EVENT_PATH"]) as f:
            return json.load(f)["pull_request"]["number"]
    if event == "merge_group":
        m = re.search(r"/pr-(\d+)-", os.environ.get("GITHUB_REF", ""))
        if not m:
            errors.append(f"merge_group ref without a PR number: {os.environ.get('GITHUB_REF')}")
        return int(m.group(1)) if m else None
    return None


def is_test_file(name):
    return bool(re.search(r"(^|/)tests?/|_tests?\.rs$|(^|/)tests\.rs$|\.test\.[jt]sx?$|(^|/)__tests__/", name))


def is_source(name):
    return not name.endswith(NOT_SOURCE) and not name.startswith(GENERATED)


def test_net(f):
    """Net test lines: whole test files, or lines after a #[cfg(test)] in a .rs patch."""
    if is_test_file(f["filename"]):
        return f["additions"] - f["deletions"]
    if not f["filename"].endswith(".rs"):
        return 0
    net, in_test = 0, False
    for line in (f.get("patch") or "").splitlines():
        if line.startswith("@@"):
            in_test = False
            continue
        if "#[cfg(test)]" in line:
            in_test = True
        if in_test and line.startswith("+") and "#[cfg(test)]" not in line:
            net += 1
        elif in_test and line.startswith("-") and "#[cfg(test)]" not in line:
            net -= 1
    return net


def base_lines(repo, path, ref):
    try:
        out = subprocess.run(["gh", "api", f"repos/{repo}/contents/{path}?ref={ref}",
                              "-H", "Accept: application/vnd.github.raw"],
                             check=True, capture_output=True, text=True).stdout
    except subprocess.CalledProcessError:
        return 0
    return out.count("\n")


def check_pr():
    number = pr_number()
    if number is None:
        return
    repo = os.environ.get("GITHUB_REPOSITORY", "octos-org/octos")
    pr = gh(f"repos/{repo}/pulls/{number}")
    files = gh(f"repos/{repo}/pulls/{number}/files?per_page=100", items=True)
    labels = {lb["name"] for lb in pr.get("labels", [])}
    author = pr["user"]["login"]
    head = pr["head"]["sha"]

    def fail(msg):
        errors.append(f"PR #{number} {msg}")

    reviews = None

    def approvers():
        nonlocal reviews
        if reviews is None:
            reviews = gh(f"repos/{repo}/pulls/{number}/reviews?per_page=100", items=True)
        latest = {}
        for r in reviews:
            latest[r["user"]["login"]] = r
        return {u for u, r in latest.items() if r["state"] == "APPROVED" and r.get("commit_id") == head}

    adds = sum(f["additions"] for f in files)
    dels = sum(f["deletions"] for f in files)
    source = [f for f in files if is_source(f["filename"])]
    src_add = sum(f["additions"] for f in source)
    src_del = sum(f["deletions"] for f in source)
    print(f"PR #{number} by {author}: {len(files)} files, +{adds} -{dels} (source +{src_add} -{src_del}), labels {sorted(labels)}")

    # Ownership of the CI budget itself.
    touched = sorted(f["filename"] for f in files if f["filename"].startswith(GUARDED))
    if touched and author != OWNER and OWNER not in approvers():
        fail(f"changes {touched}; needs an APPROVED review from @{OWNER} on the current head")

    # 1. Tests do not grow.
    tests = sum(test_net(f) for f in files)
    if tests > 0 and "keep-test" not in labels:
        fail(f"adds {tests} net test lines; tests may only shrink (remove as many as you add), or @{OWNER} adds `keep-test`")

    # 2. Size, unless the PR is a net source deletion.
    if src_del < src_add and "large-pr-ok" not in labels:
        if src_add - src_del > MAX_NET_LINES:
            fail(f"grows the source by {src_add - src_del} lines (limit {MAX_NET_LINES}); split it or get `large-pr-ok`")
        if len(files) > MAX_FILES:
            fail(f"changes {len(files)} files (limit {MAX_FILES}); split it or get `large-pr-ok`")

    # 3. Body: what and why, how it was verified, how to revert.
    body = pr.get("body") or ""
    intro = re.split(r"^#", re.sub(r"<!--.*?-->", "", body, flags=re.S), maxsplit=1, flags=re.M)[0].strip()
    for what, pattern in BODY_SECTIONS:
        if what == "what/why" and len(intro) >= 40:
            continue
        if not re.search(pattern, body, re.I | re.M):
            fail(f"body has no {what} section (see .github/pull_request_template.md)")
    if (any(f["status"] == "removed" for f in files) or (dels >= adds and dels > 0)) \
            and not re.search(r"how to revert", body, re.I):
        fail("deletes code but the body has no `## How to Revert / Restore` section")

    # 5. No documentation padding, no silencing the compiler.
    docs = sum(f["additions"] - f["deletions"] for f in files if f["filename"].endswith(".md"))
    if docs > MAX_DOC_LINES:
        fail(f"adds {docs} net lines of Markdown (limit {MAX_DOC_LINES})")
    if "allow-lint-ok" not in labels:
        for f in (f for f in files if f["filename"].endswith(".rs")):
            hits = [ln[1:].strip() for ln in (f.get("patch") or "").splitlines() if LINT_DODGES.match(ln)]
            if hits:
                fail(f"{f['filename']} adds {hits[:3]}; no todo!/unimplemented!/#[allow(dead_code|unused|clippy)] (or @{OWNER} adds `allow-lint-ok`)")

    # 6. Large files only shrink; new files stay small.
    base = pr["base"]["sha"]
    for f in source:
        grow = f["additions"] - f["deletions"]
        if f["status"] == "added":
            if f["additions"] > MAX_NEW_FILE:
                fail(f"new file {f['filename']} has {f['additions']} lines (limit {MAX_NEW_FILE})")
        elif grow > MAX_LARGE_FILE_GROWTH:
            size = base_lines(repo, f.get("previous_filename") or f["filename"], base)
            if size > LARGE_FILE:
                fail(f"{f['filename']} ({size} lines) grows by {grow}; files over {LARGE_FILE} lines may only shrink (limit +{MAX_LARGE_FILE_GROWTH})")

    # 7. Outside authors need a maintainer approval to grow the source.
    if src_add > src_del and author not in TRUSTED_AUTHORS and not (approvers() & MAINTAINERS):
        fail(f"grows the source and {author} is not one of {sorted(TRUSTED_AUTHORS)}; needs an APPROVED review on the current head from one of {sorted(MAINTAINERS)}")



check_budget()
if "--no-pr" not in sys.argv:
    check_pr()
for e in errors:
    print(f"::error::{e}")
sys.exit(1 if errors else 0)
