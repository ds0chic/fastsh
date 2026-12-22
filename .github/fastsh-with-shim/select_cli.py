"""Bind the engine to one approved Actions run and its unique successful upload."""
import json, os, re, subprocess
from datetime import datetime
from pathlib import Path

REPO = "ds0chic/fastsh"
WORKFLOW = ".github/workflows/combined-v1.5.6.yml"

def require(ok, message):
    if not ok:
        raise ValueError(message)

def api(suffix):
    return json.loads(subprocess.check_output(["gh", "api", f"repos/{REPO}/actions/{suffix}"]))

def select(run, jobs, artifacts, *, run_id, qa, branch, artifact_name, platform):
    require(run["id"] == run_id and run["head_sha"] == qa and run["path"] == WORKFLOW
            and run["event"] == "workflow_dispatch" and run["head_branch"] == branch
            and run["head_repository"]["full_name"] == REPO and run["repository"]["full_name"] == REPO, "wrong source workflow")
    # The run may still wait for its macOS ARM64 runner. Each producing job must have succeeded.
    win = platform.startswith("windows-")
    jobname = "windows-cli / Build Windows "+("ARM64" if platform == "windows-arm64" else "x86_64")+" Standalone" if win else "unix-cli / "+artifact_name
    upload = "Upload release artifacts" if win else "Upload verified package"
    require(len(jobs) < 100 and len(artifacts) < 100, "response may be truncated")
    (artifact,) = [a for a in artifacts if a["name"] == artifact_name]
    wr = artifact["workflow_run"]
    require(not artifact["expired"] and wr["id"] == run_id and wr["head_sha"] == qa and wr["head_branch"] == branch
            and re.fullmatch(r"sha256:[0-9a-f]{64}",artifact["digest"]) and artifact["size_in_bytes"] > 0, "wrong artifact source/digest")
    dt = lambda s: datetime.fromisoformat(s.replace("Z", "+00:00"))
    created = dt(artifact["created_at"])
    # A rerun may keep successful jobs from an earlier attempt. Bind this artifact to
    # the upload interval, not the attempt number of a different job.
    found = [(j,s) for j in jobs if j["name"] == jobname and j["status"] == "completed" and j["conclusion"] == "success"
             and j["run_id"] == run_id and j["head_sha"] == qa and 1 <= j["run_attempt"] <= run["run_attempt"]
             for s in j["steps"] if s["name"] == upload and s["conclusion"] == "success"
             and dt(s["started_at"]) <= created and created.replace(microsecond=0) <= dt(s["completed_at"])]
    # A rerun lists the jobs it kept once more, with the same times. The first one made it.
    require(found and len({(s["started_at"],s["completed_at"]) for _,s in found}) == 1,
            "no unique successful producing job and upload step")
    return min((j for j,_ in found), key=lambda j: j["run_attempt"]),artifact

def frozen(j,a):
    return {"job":j["id"],"attempt":j["run_attempt"],"artifact":a["id"],"digest":a["digest"],"bytes":a["size_in_bytes"]}

def main():
    e = os.environ
    r = int(e["CLI_RUN"])
    lock=json.loads(Path(__file__).with_name("producer-lock.json").read_bytes())
    expected = dict(run=r, workflow=e["CLI_WORKFLOW_SHA"], source=e["SOURCE_SHA"], branch=e["CLI_BRANCH"])
    require(all(lock.get(k)==v for k,v in expected.items()), "producer manifest is not frozen for these exact pins")
    j,a = select(api(f"runs/{r}"), api(f"runs/{r}/jobs?filter=all&per_page=100")["jobs"],
                 api(f"runs/{r}/artifacts?per_page=100")["artifacts"], run_id=r, qa=e["CLI_WORKFLOW_SHA"],
                 branch=e["CLI_BRANCH"],artifact_name=e["CLI_ARTIFACT"], platform=e["PLATFORM"])
    require(lock["artifacts"].get(e["CLI_ARTIFACT"]) == frozen(j,a),"job, attempt, artifact ID, size or digest mismatched independent freeze")
    with open(e["GITHUB_ENV"],"a",encoding="utf8") as f:
        for key, value in {"CLI_JOB":j["id"],"CLI_RUN_ATTEMPT":j["run_attempt"],"CLI_ARTIFACT_ID":a["id"],
                           "CLI_ARTIFACT_SHA":a["digest"]}.items():
            print(f"{key}={value}", file=f)
    print("Selected immutable artifact:",a["name"],a["id"],a["digest"],"from",r,"job",j["id"],"attempt",j["run_attempt"])

if __name__ == "__main__":
    main()
