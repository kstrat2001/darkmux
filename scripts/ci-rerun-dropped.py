#!/usr/bin/env python3
"""Re-run the jobs GitHub dropped, and nothing else.

    ci-rerun-dropped.py <run-id> [--dry-run]   decide, then re-run the failed jobs
    ci-rerun-dropped.py --self-test

GitHub gives up on a hosted job it finds no runner for after about 15 minutes.
The job ends `cancelled`, with no runner and no steps, and the run ends
`failure`. No code ran, so running the job again hides nothing.

`.github/workflows/rerun-dropped-jobs.yml` calls this when a CI or quality run
completes. A run is re-run only when ALL of this holds; anything unknown is a no:

  - it ended `failure`. A run stopped by hand or by a newer push ends `cancelled`;
  - this was not its third attempt;
  - every job that is not green was dropped, by GitHub's own annotation. One
    job that failed, timed out or lost its runner is a real result, and stays;
  - its commit is still the tip of its branch, and no newer run of the same
    workflow exists for that commit.
"""
import json
import os
import subprocess
import sys
from pathlib import Path
from urllib.parse import quote

MAX_ATTEMPTS = 3
GREEN = {"success", "skipped", "neutral"}
NOT_ACQUIRED = "was not acquired by Runner"
ROOT = Path(__file__).resolve().parent.parent
FIXTURES = ROOT / "scripts/testdata/ci-rerun-dropped.json"
WORKFLOW = ROOT / ".github/workflows/rerun-dropped-jobs.yml"


def was_dropped(job: dict, annotations: list[str]) -> bool:
    """GitHub never gave this job a runner: it says so, and no step ran."""
    return (
        job["conclusion"] == "cancelled"
        and not job["runner_name"]
        and not job["steps"]
        and any(NOT_ACQUIRED in a for a in annotations)
    )


def decide(run: dict, jobs: list[dict], annotations: dict[str, list[str]], tip: str | None,
           newest_run: int) -> tuple[bool, str]:
    """`(re-run it?, why)`. `tip` is the commit its branch points at now, None when the branch is gone."""
    if run["conclusion"] != "failure":
        return False, f"it ended {run['conclusion']}, not failure"
    if run["run_attempt"] >= MAX_ATTEMPTS:
        return False, f"attempt {run['run_attempt']} of {MAX_ATTEMPTS} was the last"
    red = [j for j in jobs if j["conclusion"] not in GREEN]
    if not red:
        return False, "no job to re-run"
    real = [j["name"] for j in red if not was_dropped(j, annotations.get(str(j["id"]), []))]
    if real:
        return False, "not dropped, so a real result: " + "; ".join(real)
    if tip != run["head_sha"]:
        return False, "a newer push replaced its commit"
    if newest_run > run["id"]:
        return False, f"a newer run ({newest_run}) replaced it"
    return True, f"{len(red)} dropped job(s), nothing else red: " + "; ".join(j["name"] for j in red)


def _gh(path: str, *flags: str):
    out = subprocess.run(["gh", "api", *flags, path], capture_output=True, text=True, check=True).stdout
    return json.loads(out) if out.strip() else None


def _pages(path: str, key: str) -> list[dict]:
    return [item for page in _gh(path, "--paginate", "--slurp") for item in page[key]]


def _branch_tip(run: dict) -> str | None:
    """None when the branch is gone, which `decide` reads as replaced."""
    repo = (run["head_repository"] or {}).get("full_name")
    try:
        return _gh(f"repos/{repo}/git/ref/heads/{quote(run['head_branch'])}")["object"]["sha"]
    except subprocess.CalledProcessError as e:
        if "HTTP 404" in e.stderr:
            return None
        raise


def rerun(run_id: int, dry_run: bool) -> None:
    repo = f"repos/{os.environ.get('GITHUB_REPOSITORY', 'kstrat2001/darkmux')}"
    run = _gh(f"{repo}/actions/runs/{run_id}")
    jobs = _pages(f"{repo}/actions/runs/{run_id}/jobs?per_page=100", "jobs")
    annotations = {
        str(j["id"]): [a["message"] for a in _gh(f"{repo}/check-runs/{j['id']}/annotations")]
        for j in jobs if j["conclusion"] not in GREEN
    }
    same_commit = _pages(
        f"{repo}/actions/workflows/{run['workflow_id']}/runs"
        f"?head_sha={run['head_sha']}&event={run['event']}&per_page=100", "workflow_runs")
    # Read last: a push that lands before this line is seen.
    tip = _branch_tip(run)
    yes, why = decide(run, jobs, annotations, tip, max(r["id"] for r in [run, *same_commit]))
    print(f"{run['name']} run {run_id}, attempt {run['run_attempt']}: {'re-run' if yes else 'left alone'}: {why}")
    if yes and not dry_run:
        _gh(f"{repo}/actions/runs/{run_id}/rerun-failed-jobs", "-X", "POST")


def self_test() -> int:
    data = json.loads(FIXTURES.read_text())
    failures = []

    def case(want: bool, needle: str, key: str, why: str, *, run=None, jobs=None, annotations=None,
             tip="own", newest=None):
        d = data[key]
        r = {**d["run"], **(run or {})}
        got, reason = decide(
            r,
            d["jobs"] if jobs is None else jobs(json.loads(json.dumps(d["jobs"]))),
            d["annotations"] if annotations is None else annotations(json.loads(json.dumps(d["annotations"]))),
            r["head_sha"] if tip == "own" else tip,
            newest or r["id"],
        )
        if got != want or needle not in reason:
            failures.append(f"  {why}\n    want {want} ({needle!r}), got {got} ({reason!r})")

    def first_drop(change):
        def apply(jobs):
            next(j for j in jobs if j["conclusion"] == "cancelled").update(change)
            return jobs
        return apply

    drop = "dropped_only"
    case(True, "2 dropped", drop, "a main push whose only non-green jobs were dropped is re-run")
    case(True, "2 dropped", drop, "the second attempt may be re-run", run={"run_attempt": 2})
    case(False, "attempt 3", drop, "the third attempt is the last", run={"run_attempt": 3})
    case(False, "attempt 3", "third_attempt_dropped", "a real third attempt, dropped again, stays")
    case(False, "isolation leak check", "real_failure_and_drops", "one real failure keeps the run red, and is named")
    case(False, "ended cancelled", "superseded_with_drops",
         "a pull request run that a newer push cancelled stays, though it lost three Macs first")
    case(False, "ended cancelled", "superseded_before_start", "a run cancelled before it started stays")
    failed = {"conclusion": "failure"}
    case(False, "Linux check", "superseded_with_drops", "a job cancelled on its runner was not dropped", run=failed)
    case(False, "what changed", "superseded_before_start",
         "a job with no runner that a newer push cancelled was not dropped", run=failed,
         jobs=lambda js: [j for j in js if j["name"].startswith("what changed")])
    case(False, "not dropped", "nightly_timeouts", "shards that timed out or lost their runner are real results")
    case(False, "not dropped", drop, "a job that reached a runner is not dropped",
         jobs=first_drop({"runner_name": "GitHub Actions 1"}))
    case(False, "not dropped", drop, "a job that ran a step is not dropped", jobs=first_drop({"steps": 1}))
    case(False, "not dropped", drop, "a job that failed is not dropped", jobs=first_drop({"conclusion": "failure"}))
    case(False, "not dropped", drop, "a job with no annotations is unknown, so not dropped", annotations=lambda a: {})
    case(False, "newer push", drop, "a commit that is no longer its branch's tip stays", tip="f" * 40)
    case(False, "newer push", drop, "a deleted branch has no tip", tip=None)
    case(False, "newer run", drop, "a newer run of the same workflow and commit replaces this one",
         newest=data[drop]["run"]["id"] + 1)
    case(False, "no job", drop, "a failed run with every job green has nothing to re-run",
         jobs=lambda js: [j for j in js if j["conclusion"] == "success"])
    case(False, "no job", drop, "an empty job list is not evidence", jobs=lambda js: [])

    workflow_faults = check_workflow(WORKFLOW.read_text())
    failures += [f"  {WORKFLOW.name}: {f}" for f in workflow_faults]
    if failures:
        print("rerun-dropped self-test FAILED:\n" + "\n".join(failures))
        return 1
    print("rerun-dropped self-test passed")
    return 0


def check_workflow(text: str) -> list[str]:
    """`workflow_run` holds a write token, so this file must run the default branch's code only."""
    code = "\n".join(line.split(" #")[0] for line in text.splitlines() if not line.lstrip().startswith("#"))
    faults = [f"must contain {want!r}" for want in (
        'workflows: ["CI", "quality"]',
        "permissions:\n  actions: write\n  checks: read\n  contents: read\n\n",
        "ref: ${{ github.event.repository.default_branch }}",
        "persist-credentials: false",
        "github.event.workflow_run.conclusion == 'failure'",
    ) if want not in code]
    faults += [f"must not mention {bad!r}" for bad in (
        "head_sha", "head_branch", "head_repository", "head_commit", "pull_request", "download-artifact", "secrets.",
    ) if bad in code]
    if code.count("uses:") != 1 or code.count("permissions:") != 1:
        faults.append("must have one action (the checkout) and one permissions block")
    for name, file in (("CI", "ci.yml"), ("quality", "quality.yml")):
        if f"name: {name}\n" not in (WORKFLOW.parent / file).read_text():
            faults.append(f"{file} is no longer named {name!r}, so its runs are not watched")
    return faults


if __name__ == "__main__":
    if "--self-test" in sys.argv:
        sys.exit(self_test())
    if len(sys.argv) < 2 or not sys.argv[1].isdigit():
        sys.exit("usage: ci-rerun-dropped.py <run-id> [--dry-run] | --self-test")
    rerun(int(sys.argv[1]), "--dry-run" in sys.argv)
