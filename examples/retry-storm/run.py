#!/usr/bin/env python3
"""Runs the retry-storm example once per retry policy and records the dependency.

Starts chokepoint with config.yaml, polls /__admin/stats four times a second while
the k6 client (client.js) runs, and writes results/<policy>.csv. Then plot.py turns
the CSV files into charts. Needs a release build and k6:

    cargo build --release
    python3 examples/retry-storm/run.py           # both policies, ~2.5 minutes
    python3 examples/retry-storm/plot.py
"""
import csv
import json
import os
import subprocess
import sys
import threading
import time
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.abspath(os.path.join(HERE, "..", ".."))
BIN = os.path.join(ROOT, "target", "release", "chokepoint")
DEP = "http://127.0.0.1:18200"
POLICIES = sys.argv[1:] or ["naive", "tuned"]


def get(path):
    with urllib.request.urlopen(DEP + path, timeout=2) as r:
        return json.load(r)


def wait_ready():
    for _ in range(100):
        try:
            get("/__admin/stats")
            return
        except OSError:
            time.sleep(0.05)
    raise SystemExit("chokepoint did not start")


def poll(rows, stop):
    while not stop.is_set():
        try:
            s, t = get("/__admin/stats"), get("/__admin/timeline")
        except OSError:
            time.sleep(0.25)
            continue
        if t["elapsed_s"] is not None:
            req = s["requests"]
            rows.append({
                "t": round(t["elapsed_s"], 3),
                "in_flight": s["in_flight"],
                "queued": s["queued"],
                "arrived": sum(req.values()) + s["in_flight"] + s["queued"],
                "ok": req["ok"],
                "rejected": req["rejected_queue_full"] + req["rejected_queue_timeout"],
                "client_gone": req["client_gone"],
            })
        time.sleep(0.25)


def run(policy):
    print(f"== {policy}", flush=True)
    dep = subprocess.Popen([BIN, os.path.join(HERE, "config.yaml")], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        wait_ready()
        rows, stop = [], threading.Event()
        poller = threading.Thread(target=poll, args=(rows, stop))
        poller.start()
        k6 = subprocess.run(
            ["k6", "run", "--quiet", "-e", f"POLICY={policy}", "-e", f"DEP={DEP}", os.path.join(HERE, "client.js")],
            capture_output=True, text=True,
        )
        stop.set()
        poller.join()
        summary = [line.strip() for line in k6.stdout.splitlines() if "logical_success" in line]
        print("  ", *summary or ["(no k6 summary)", k6.stderr[-500:]], flush=True)
    finally:
        dep.terminate()
        dep.wait()
    os.makedirs(os.path.join(HERE, "results"), exist_ok=True)
    with open(os.path.join(HERE, "results", f"{policy}.csv"), "w", newline="") as f:
        w = csv.DictWriter(f, fieldnames=list(rows[0].keys()), lineterminator="\n")
        w.writeheader()
        w.writerows(rows)
    print(f"   {len(rows)} samples -> results/{policy}.csv", flush=True)


if __name__ == "__main__":
    if not os.path.exists(BIN):
        raise SystemExit("build first: cargo build --release")
    for p in POLICIES:
        run(p)
