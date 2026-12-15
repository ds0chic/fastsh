"""Validate paired samples and calculate per-host estimates, without pooling platforms."""
import argparse
import json
import math
from pathlib import Path
import random
import statistics


N = {"short": 2000, "batch": 200, "parallel4": 200, "frame32m": 4}
LABELS = ("ack", "lock")
BOOTSTRAPS = 1200


def require(cond, message):
    if not cond:
        raise ValueError(message)


def nearest(values, q):
    return sorted(values)[math.ceil(q * len(values)) - 1]


def percentiles(values):
    return [round(statistics.median(values) / 1e6, 6),
            round(nearest(values, .95) / 1e6, 6),
            round(nearest(values, .99) / 1e6, 6)]


def bootstrap(rounds):
    # Paired, round-stratified, nonoverlapping blocks of 50 adjacent pairs.
    # Confidence is conditional on the runs; it doesn't sample new hosts.
    generator = random.Random(0x68295F4)
    blocks = [[r[i:i+50] for i in range(0, len(r), 50)] for r in rounds]
    results = []
    for _ in range(BOOTSTRAPS):
        sample = [x for group in blocks for chunk in generator.choices(group, k=len(group)) for x in chunk]
        results.append(statistics.median(sample))
    return [nearest(results, .025), nearest(results, .975)]


def validate(rounds, label, case, count):
    chunks = [r["comparisons"][label][case] for r in rounds]
    for chunk in chunks:
        p = chunk["pairs_ns"]
        require(len(p) == count and len(chunk["rss"]) == 2, f"wrong measurements for {label}/{case}")
        require(sum(order == "AB" for _, _, order in p) == len(p) // 2, "unbalanced pair order")
        require(all(type(a) is int and type(b) is int and a > 0 and b > 0 and order in ("AB", "BA")
                    for a,b,order in p), "invalid duration sample")
        require(all(item["peak_bytes"] >= item["current_bytes"] > 0 for item in chunk["rss"]), "invalid RSS")
    return chunks


def summarize(chunks, size):
    raw = [p for r in chunks for p in r["pairs_ns"]]
    base = [a for a,_,_ in raw]
    candidate = [b for _,b,_ in raw]
    result = {"pairs": len(raw), "baseline_p50_p95_p99_ms": percentiles(base),
              "candidate_p50_p95_p99_ms": percentiles(candidate),
              "round_paired_median_us": [
                  round(statistics.median(b-a for a,b,_ in r["pairs_ns"]) / 1000, 3) for r in chunks],
              "order_paired_median_us": {
                  order: round(statistics.median(b-a for a,b,o in raw if o == order) / 1000, 3)
                  for order in ("AB", "BA")},
              "paired_median_us": round(statistics.median(b-a for a,b,_ in raw) / 1000, 3),
              "peak_rss_bytes": [max(r["rss"][side]["peak_bytes"] for r in chunks) for side in (0,1)]}
    if size:
        result["baseline_candidate_median_MiB_per_s"] = [
            round((size / 1024**2) / (statistics.median(times) / 1e9), 3) for times in (base,candidate)]
        result["tail_warning"] = "Only 12 pairs; p95/p99 are descriptive, not tail guarantees."
    return result


def analyze(data):
    rounds = data["rounds"]
    require(data["schema"] == 1 and [r["round"] for r in rounds] == [1,2,3], "need all three complete rounds")
    require(data["frames"]["bytes"] == 33_554_487 and data["frames"]["sha256"] ==
            "b7f5ee2f64fa4ee04a02ff84e014ee7b076f09cfa0b494bfffe8a96f88141112", "wrong frame coverage")
    summary = dict(host=data["host"], source=data["manifest"]["source"], build=data["manifest"]["build"],
                   frame=data["frames"], comparisons={})
    controls = validate(rounds, "aa", "short", 400)
    aa = summarize(controls, 0)
    summary["aa_short_noise_control"] = aa
    for label in LABELS:
        checked = {case: validate(rounds, label, case, n) for case,n in N.items()}
        s = {case: summarize(c, data["frames"]["bytes"] if case=="frame32m" else 0)
             for case,c in checked.items()}
        short = s["short"]
        low, high = bootstrap([[b-a for a,b,_ in r["pairs_ns"]] for r in checked["short"]])
        short["paired_median_block_bootstrap_CI95_us"] = [round(x / 1000, 3) for x in (low,high)]
        base0 = short["baseline_p50_p95_p99_ms"]
        cand0 = short["candidate_p50_p95_p99_ms"]
        floor = max(10., base0[0] * 1000 * .02, max(map(abs, aa["round_paired_median_us"])))
        reasons = []
        if high / 1000 > -floor or not all(delta < 0 for delta in short["round_paired_median_us"]):
            reasons.append("short paired median does not beat noise floor in all rounds")
        if any(b-a > max(.020, a*.05) for a,b in zip(base0[1:], cand0[1:])):
            reasons.append("short p95/p99 regression")
        for name in ("batch", "parallel4"):
            a = s[name]["baseline_p50_p95_p99_ms"]
            b = s[name]["candidate_p50_p95_p99_ms"]
            if any(y-x > max(.050, x*.05) for x,y in zip(a[:2], b[:2])):
                reasons.append(name + " p50/p95 regression")
        big = s["frame32m"]
        a,b = big["baseline_candidate_median_MiB_per_s"]
        if b < a * .95:
            reasons.append("large-frame median throughput down >5% (descriptive guard)")
        a,b = big["peak_rss_bytes"]
        if b-a > 1024**2:
            reasons.append("large-frame native peak RSS grew by >1 MiB")
        s["adoption_gate"] = dict(passed=not reasons, short_noise_floor_us=round(floor, 3),
                                  reasons=reasons, note="Only this machine; both hosts must pass independently.")
        summary["comparisons"][label] = s
    return summary


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("raw", type=Path)
    parser.add_argument("--output", type=Path)
    opt = parser.parse_args()
    result = json.dumps(analyze(json.loads(opt.raw.read_bytes())), ensure_ascii=False, indent=2) + "\n"
    if opt.output:
        opt.output.write_text(result, encoding="utf-8")
    else:
        print(result, end="")
