"""Bind every engine to one approved Actions run and its unique successful upload."""
import json, os, re, subprocess, sys
from datetime import datetime
from pathlib import Path

REPO = "ds0chic/fastsh"
# Artifact: the job that made it and the step that uploaded it.
JOBS = {
    "fastsh-windows-amd64": ("windows-cli / Build Windows x86_64 Standalone", "Upload release artifacts"),
    "fastsh-windows-arm64": ("windows-cli / Build Windows ARM64 Standalone", "Upload release artifacts"),
    "fastsh-linux-x86_64": ("unix-cli / fastsh-linux-x86_64", "Upload verified package"),
    "fastsh-linux-arm64": ("unix-cli / fastsh-linux-arm64", "Upload verified package"),
    "fastsh-desktop-windows-x86_64": ("Desktop Windows x86_64", "Run actions/upload-artifact@v4"),
    "fastsh-macos-x86_64": ("fastsh-macos-x86_64", "Upload verified package"),
    # Cross-compiled on an Intel Mac, in a job of its own.
    "fastsh-macos-arm64-cross": ("fastsh-macos-arm64-cross", "Upload package"),
}
# What the workflow pins once more, in its own words.
PINS = {
    "release": dict(run="CLI_RUN", branch="CLI_BRANCH", head_sha="CLI_WORKFLOW_SHA", built_commit="CLI_WORKFLOW_SHA"),
    "mac": dict(run="MAC_CLI_RUN", branch="MAC_CLI_BRANCH", head_sha="MAC_CLI_HEAD_SHA", built_commit="MAC_CLI_COMMIT"),
}

def require(ok, message):
    if not ok:
        raise ValueError(message)

def api(suffix):
    return json.loads(subprocess.check_output(["gh", "api", f"repos/{REPO}/{suffix}"]))

def check_commit(commit, producer, tree):
    # GitHub builds a pull request from a test merge commit. Its files must be exactly those of the release commit.
    require(commit["sha"] == producer["built_commit"] and commit["tree"]["sha"] == tree, "built commit has another tree")
    require(producer["event"] != "pull_request" or producer["head_sha"] in [p["sha"] for p in commit["parents"]],
            "built commit does not merge the pull request head")

def select(run, jobs, artifacts, producer, artifact_name):
    run_id, head, branch = producer["run"], producer["head_sha"], producer["branch"]
    require(run["id"] == run_id and run["head_sha"] == head and run["path"] == producer["workflow"]
            and run["event"] == producer["event"] and run["head_branch"] == branch
            and run["head_repository"]["full_name"] == REPO and run["repository"]["full_name"] == REPO, "wrong source workflow")
    # Both runs ended without success, because GitHub had no Mac for some of their jobs. The jobs used here succeeded.
    jobname, upload = JOBS[artifact_name]
    require(len(jobs) < 100 and len(artifacts) < 100, "response may be truncated")
    (artifact,) = [a for a in artifacts if a["name"] == artifact_name]
    wr = artifact["workflow_run"]
    require(not artifact["expired"] and wr["id"] == run_id and wr["head_sha"] == head and wr["head_branch"] == branch
            and re.fullmatch(r"sha256:[0-9a-f]{64}",artifact["digest"]) and artifact["size_in_bytes"] > 0, "wrong artifact source/digest")
    dt = lambda s: datetime.fromisoformat(s.replace("Z", "+00:00"))
    created = dt(artifact["created_at"])
    # A rerun may keep successful jobs from an earlier attempt. Bind this artifact to
    # the upload interval, not the attempt number of a different job.
    found = [(j,s) for j in jobs if j["name"] == jobname and j["status"] == "completed" and j["conclusion"] == "success"
             and j["run_id"] == run_id and j["head_sha"] == head and 1 <= j["run_attempt"] <= run["run_attempt"]
             for s in j["steps"] if s["name"] == upload and s["conclusion"] == "success"
             and dt(s["started_at"]) <= created and created.replace(microsecond=0) <= dt(s["completed_at"])]
    # A rerun lists the jobs it kept once more, with the same times. The first one made it.
    require(found and len({(s["started_at"],s["completed_at"]) for _,s in found}) == 1,
            "no unique successful producing job and upload step")
    return min((j for j,_ in found), key=lambda j: j["run_attempt"]),artifact

def frozen(producer,j,a):
    return {"producer":producer,"job":j["id"],"attempt":j["run_attempt"],"artifact":a["id"],"digest":a["digest"],"bytes":a["size_in_bytes"]}

def main(wanted):
    e = os.environ
    lock=json.loads(Path(__file__).with_name("producer-lock.json").read_bytes())
    require((lock["source"], lock["source_tree"]) == (e["SOURCE_SHA"], e["SOURCE_TREE"])
            and lock["producers"].keys() == PINS.keys() and lock["artifacts"].keys() == JOBS.keys()
            and all(str(lock["producers"][name][key]) == e[pin] for name, pins in PINS.items() for key, pin in pins.items()),
            "producer manifest is not frozen for these exact pins")
    replies, chosen = {}, {}
    for artifact_name in sorted(JOBS) if wanted == "all" else [wanted]:
        name = lock["artifacts"][artifact_name]["producer"]
        producer = lock["producers"][name]
        r = producer["run"]
        if name not in replies:
            check_commit(api(f"git/commits/{producer['built_commit']}"), producer, lock["source_tree"])
            replies[name] = (api(f"actions/runs/{r}"), api(f"actions/runs/{r}/jobs?filter=all&per_page=100")["jobs"],
                             api(f"actions/runs/{r}/artifacts?per_page=100")["artifacts"])
        j,a = select(*replies[name], producer, artifact_name)
        require(lock["artifacts"][artifact_name] == frozen(name,j,a),"job, attempt, artifact ID, size or digest mismatched independent freeze")
        chosen.setdefault(name, []).append((j,a))
        print("Selected immutable artifact:",a["name"],a["id"],a["digest"],"from",r,"job",j["id"],"attempt",j["run_attempt"])
    if wanted == "all":
        values = {f"{name.upper()}_ARTIFACT_IDS": ",".join(str(a["id"]) for _,a in pairs) for name, pairs in chosen.items()}
    else:
        values = {"CLI_JOB":j["id"],"CLI_RUN_ATTEMPT":j["run_attempt"],"CLI_ARTIFACT_ID":a["id"],"CLI_ARTIFACT_SHA":a["digest"]}
    with open(e["GITHUB_ENV"],"a",encoding="utf8") as f:
        for key, value in values.items():
            print(f"{key}={value}", file=f)

if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else os.environ["CLI_ARTIFACT"])
