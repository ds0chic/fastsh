"""Select only the successful CLI producer job and exact verified artifact."""
import json, os, re, subprocess, time
def api(path):
    return json.loads(subprocess.check_output(["gh","api","repos/ds0chic/fastsh/actions/"+path]))
e=os.environ
run,job=e["CLI_RUN"],e["CLI_JOB"]
r=api("runs/"+run)
assert r["head_sha"]==e["SOURCE_SHA"] and r["head_repository"]["full_name"]=="ds0chic/fastsh" and r["head_branch"]=="release-source/fastsh-v1.5.7"
assert r["path"]==(".github/workflows/release.yml" if e["RUNNER_OS"]=="Windows" else ".github/workflows/unix-native.yml")
for i in range(37):
    j=api("jobs/"+job)
    assert j["run_id"]==int(run) and j["head_sha"]==e["SOURCE_SHA"] and j["run_attempt"]==int(e.get("CLI_RUN_ATTEMPT","1"))
    if j["status"]=="completed": break
    if i==36: raise RuntimeError("Exact CLI producer still pending; do not substitute another engine")
    time.sleep(50)
assert j["conclusion"]=="success",j["conclusion"]
items=[a for a in api("runs/"+run+"/artifacts?per_page=100")["artifacts"] if a["name"]==e["CLI_ARTIFACT"] and not a["expired"]]
assert len(items)==1
a=items[0]
assert a["workflow_run"]["head_sha"]==e["SOURCE_SHA"] and a["workflow_run"]["id"]==int(run) and re.fullmatch("sha256:[a-f0-9]{64}",a["digest"])
with open(e["GITHUB_ENV"],"a",encoding="utf8") as f:
    print("CLI_ARTIFACT_ID="+str(a["id"]),file=f)
    print("CLI_ARTIFACT_SHA="+a["digest"],file=f)
print(run,job,a["name"],a["id"],a["digest"])
