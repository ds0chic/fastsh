"""Isolate the original cache assertion, then observe only unrelated invalidations."""
from pathlib import Path
import subprocess, json, os, sys

sha = "2bd1bc9937b11429996e3a643db56c99252682c2"
def git(*a):
    return subprocess.check_output(["git", *a], text=True).strip()
assert git("rev-parse","HEAD") == sha
assert not git("status","--porcelain")
assert git("rev-parse","HEAD:src") == "0edf4d076b4833a305bab00ba15c9c3395035c7d"
assert git("rev-parse","HEAD:src/shell/mod.rs") == "b438eb251b2a64d708a0a066b6248183f4f3e936"
assert git("rev-parse","HEAD:src/workspace_cache_unix/backend.rs") == "ca028b1ea150b1750585e52882f7ecd71341a2ee"
print("PRODUCT SOURCE", sha, git("rev-parse","HEAD:src"), flush=True)

def compile_tests():
    args = ["cargo","test","--locked","--bin","fastsh","--no-run","--message-format=json"]
    report = subprocess.run(args,text=True,stdout=subprocess.PIPE)
    data = [json.loads(line) for line in report.stdout.splitlines()]
    for item in data:
        if item.get("reason") == "compiler-message" and item["message"]["level"] == "error":
            print(item["message"].get("rendered"), flush=True)
    report.check_returncode()
    binaries = {item["executable"] for item in data if item.get("reason")=="compiler-artifact" and item.get("executable") and item["profile"]["test"] and item["target"]["name"]=="fastsh"}
    assert len(binaries)==1, binaries
    return binaries.pop()
def run_one(binary, name):
    proc = subprocess.run([binary,"--exact","shell::tests::"+name,"--nocapture"],text=True,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,timeout=40)
    if proc.returncode or "test result: ok. 1 passed; 0 failed" not in proc.stdout:
        print(proc.stdout, flush=True)
        raise AssertionError(name)
    return proc.stdout

binary = compile_tests()
assert not git("status","--porcelain")
for name in ("external_mutating_command_invalidates_cached_file_for_subsequent_rg","unrooted_cd_redirect_invalidates_cached_file_immediately"):
    for i in range(32):
        run_one(binary, name)
    print("ORIGINAL --exact 32/32",name, flush=True)

# Append one ordinary test before an existing #[tokio::test]; no edits to any
# existing assertion or the backend and no production or release build.
path = Path("src/shell/mod.rs")
src = path.read_text()
before = '    #[tokio::test]\n    async fn external_mutating_command_invalidates_cached_file_for_subsequent_rg()'
extra = r"""
    // Test-only probe added by the ephemeral verifier to this module. No production
    // changes: read a tiny file through real sort and assert post-mutation freshness.
    #[cfg(unix)]
    #[tokio::test]
    async fn unix_unrelated_generation_probe() {
        let parent = std::env::temp_dir().join(format!("fastsh-generation-{}", std::process::id()));
        fs::create_dir(&parent).unwrap();
        let base = parent.join("sort");
        let neighbor = parent.join("neighbor");
        fs::create_dir(&base).unwrap();
        fs::create_dir(&neighbor).unwrap();
        let cwd = canonicalize_clean(&base).unwrap();
        let neighbor = canonicalize_clean(&neighbor).unwrap();
        assert!(!cwd.starts_with(&neighbor) && !neighbor.starts_with(&cwd));
        let cwd_s = cwd.to_string_lossy().into_owned();
        let data = base.join("data.txt");
        fs::write(&data, "ext_old\n").unwrap();
        let key = canonicalize_clean(&data).unwrap();
        let cache = workspace_cache::global();
        assert!(cache.is_enabled());
        let mut observed = 0;
        let mut writes = 0;
        let mut total_windows = 0;
        for i in 0..64 {
            cache.unwatch_root(&cwd); // begin each trial cold
            assert!(cache.get_cached_bytes(&key).is_none());
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let flag = stop.clone();
            let other = neighbor.clone();
            let (ready, go) = std::sync::mpsc::sync_channel(0);
            let worker = std::thread::spawn(move || {
                let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
                let mut n = 0;
                ready.send(()).unwrap();
                while !flag.load(std::sync::atomic::Ordering::Acquire) && n < 20_000 && std::time::Instant::now() < end {
                    workspace_cache::global().invalidate_tree(&other);
                    n += 1;
                }
                n
            });
            go.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
            let prime = run_command("sort data.txt", Some(&cwd_s), None).await.unwrap();
            stop.store(true, std::sync::atomic::Ordering::Release);
            let n = worker.join().unwrap();
            writes += n;
            if n > 0 { total_windows += 1; }
            assert_eq!(prime.exit_code, 0, "trial {}: {}", i, prime.stderr);
            assert_eq!(prime.stdout.trim_end(), "ext_old");
            if cache.get_cached_bytes(&key).is_none() {
                observed += 1;
            }
            let again = run_command("sort data.txt", Some(&cwd_s), None).await.unwrap();
            assert_eq!(again.exit_code, 0);
            assert_eq!(again.stdout, prime.stdout);
            assert_eq!(cache.get_cached_bytes(&key).unwrap().as_slice(), b"ext_old\n");
            cache.invalidate_tree(&neighbor);
            assert_eq!(cache.get_cached_bytes(&key).unwrap().as_slice(), b"ext_old\n");
        }
        println!("DIAG trials=64 overlapping={total_windows} unrelated_invalidations={writes} cache_absent_after_correct_sort={observed} correct_reads=64 quiet_retries_cached=64 warm_survived_unrelated=64");
        let ext = run_command("/bin/sh -c 'echo ext_new > data.txt'", Some(&cwd_s), None).await.unwrap();
        assert_eq!(ext.exit_code, 0, "stderr: {}", ext.stderr);
        assert!(ext.used_external);
        assert!(cache.get_cached_bytes(&key).is_none());
        let after = run_command("rg ext_new .", Some(&cwd_s), None).await.unwrap();
        assert_eq!(after.exit_code, 0);
        assert!(after.stdout.contains("ext_new") && !after.stdout.contains("ext_old"));
        assert_eq!(fs::read(&key).unwrap(), b"ext_new\n");
        println!("DIAG mutation: immediate invalidation and fresh rg result confirmed");
    }
"""
assert src.count(before)==1
path.write_text(src.replace(before,extra+before))
assert path.read_text().replace(extra,"")==src
assert git("diff","--name-only")=="src/shell/mod.rs"
assert git("diff","--numstat").split()[1]=="0"
assert git("diff","--","src/workspace_cache_unix")==""
print("Added ONE diagnostic only",git("diff","--stat"), flush=True)
probe = compile_tests()
print(run_one(probe,"unix_unrelated_generation_probe"), flush=True)
