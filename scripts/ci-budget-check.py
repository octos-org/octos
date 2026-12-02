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

Usage: scripts/ci-budget-check.py [--no-owner]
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


def check_owner():
    event = os.environ.get("GITHUB_EVENT_NAME", "")
    repo = os.environ.get("GITHUB_REPOSITORY", "")
    if event == "pull_request":
        with open(os.environ["GITHUB_EVENT_PATH"]) as f:
            number = json.load(f)["pull_request"]["number"]
    elif event == "merge_group":
        m = re.search(r"/pr-(\d+)-", os.environ.get("GITHUB_REF", ""))
        if not m:
            errors.append(f"merge_group ref without a PR number: {os.environ.get('GITHUB_REF')}")
            return
        number = int(m.group(1))
    else:
        return
    files = [f["filename"] for f in gh(f"repos/{repo}/pulls/{number}/files?per_page=100", items=True)]
    touched = sorted(f for f in files if f.startswith(GUARDED))
    if not touched:
        print(f"PR #{number}: no guarded paths touched")
        return
    pr = gh(f"repos/{repo}/pulls/{number}")
    author = pr["user"]["login"]
    approved = any(r["user"]["login"] == OWNER and r["state"] == "APPROVED"
                   for r in gh(f"repos/{repo}/pulls/{number}/reviews?per_page=100", items=True))
    if author == OWNER or approved:
        print(f"PR #{number}: guarded paths touched; author {author}, {OWNER} approval {approved}: ok")
        return
    errors.append(f"PR #{number} by {author} changes {touched}; it needs an APPROVED review from @{OWNER}, then re-run `CI required`")


check_budget()
if "--no-owner" not in sys.argv:
    check_owner()
for e in errors:
    print(f"::error::{e}")
sys.exit(1 if errors else 0)
