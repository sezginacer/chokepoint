#!/usr/bin/env python3
"""A tour of chokepoint: one request (or a few) per feature, with every request and
response printed in full. Only the standard library.

    ./target/release/chokepoint examples/tour/config.yaml     # one terminal
    python3 examples/tour/tour.py                              # another

The server prints one log line per request (log_requests: true), so the two outputs
can be read side by side.
"""
import http.client
import json
import os
import sys
import threading
import time
import urllib.parse

HOST, PORT = "127.0.0.1", int(os.environ.get("PORT", "18080"))
COLOR = sys.stdout.isatty() and not os.environ.get("NO_COLOR")
PRINT_LOCK = threading.Lock()


def c(code, text):
    return f"\033[{code}m{text}\033[0m" if COLOR else text


def title(n, text, note):
    print()
    print(c("1;36", f"━━ {n}. {text} " + "━" * max(0, 70 - len(text))))
    print(c("2", f"   {note}"))


def short(text, limit=400):
    text = text if isinstance(text, str) else text.decode("utf-8", "replace")
    return text if len(text) <= limit else f"{text[:limit]}… ({len(text)} chars)"


def pretty(body, content_type):
    if "json" in (content_type or ""):
        try:
            return json.dumps(json.loads(body), ensure_ascii=False)
        except ValueError:
            pass
    return short(body)


def request(method, path, body=None, headers=None, timeout=10.0, label=None, quiet=False):
    """Sends one request and prints it and its response. Returns (status, body, ms)."""
    headers = dict(headers or {})
    if isinstance(body, (dict, list)):
        body = json.dumps(body)
        headers.setdefault("Content-Type", "application/json")
    lines = [c("1;33", f"→ {method} {path}") + (c("2", f"   [{label}]") if label else "")]
    lines += [c("33", f"  {k}: {v}") for k, v in headers.items()]
    if body:
        lines.append(c("33", f"  {short(body)}"))
    conn = http.client.HTTPConnection(HOST, PORT, timeout=timeout)
    started = time.perf_counter()
    status, data = None, b""
    try:
        conn.request(method, path, body=body, headers=headers)
        resp = conn.getresponse()
        status = resp.status
        head = [(k.lower(), v) for k, v in resp.getheaders() if k.lower() not in ("date",)]
        try:
            data = resp.read()
            outcome = None
        except http.client.IncompleteRead as e:
            data = e.partial
            outcome = f"body cut off after {len(e.partial)} of {resp.getheader('content-length')} bytes"
        ms = (time.perf_counter() - started) * 1000
        color = "32" if status < 300 else "31" if status >= 500 else "35"
        lines.append(c(f"1;{color}", f"← {status} {resp.reason}") + c("2", f"   ({ms:.0f} ms)"))
        lines += [c("2", f"  {k}: {v}") for k, v in head]
        if data:
            lines.append(f"  {pretty(data, resp.getheader('content-type'))}")
        if outcome:
            lines.append(c("1;31", f"  ✗ {outcome}"))
    except (TimeoutError, OSError, http.client.HTTPException) as e:
        ms = (time.perf_counter() - started) * 1000
        lines.append(c("1;31", f"✗ {type(e).__name__}: {e}") + c("2", f"   ({ms:.0f} ms)"))
    finally:
        conn.close()
    if not quiet:
        with PRINT_LOCK:
            print("\n".join(lines))
    return status, data, ms


def parallel(calls):
    """Runs request(...) calls at the same time; returns their results in order."""
    results = [None] * len(calls)

    def run(i, args, kwargs):
        results[i] = request(*args, **kwargs)

    threads = [threading.Thread(target=run, args=(i, a, k)) for i, (a, k) in enumerate(calls)]
    for t in threads:
        t.start()
        time.sleep(0.01)  # keep the order visible in the server log
    for t in threads:
        t.join()
    return results


def stats():
    conn = http.client.HTTPConnection(HOST, PORT, timeout=5)
    conn.request("GET", "/__admin/stats")
    data = json.loads(conn.getresponse().read())
    conn.close()
    return data


def summary(results):
    counts = {}
    for status, _, _ in results:
        counts[status or "error"] = counts.get(status or "error", 0) + 1
    print(c("1", "   result: ") + ", ".join(f"{n}× {s}" for s, n in sorted(counts.items(), key=str)))


def main():
    try:
        stats()
    except OSError:
        sys.exit(f"chokepoint is not running on {HOST}:{PORT}; start it with examples/tour/config.yaml")

    title(1, "Health check", "A plain route. Watch the server log: requests alternate between pod 0 and pod 1.")
    request("GET", "/v1/health")
    request("GET", "/v1/health")

    title(2, "Templates and generators", "Path, query and headers in the body; X-Request-Id echoed back; a random tier.")
    request("GET", "/v1/customers/42?include=orders", headers={"X-Request-Id": "tour-1", "X-Tenant": "acme"})
    request("GET", "/v1/customers/7", headers={"X-Request-Id": "tour-2"})

    title(3, "Body echo and conditional variants", "Same route, four answers depending on the request.")
    order = {"customer": {"id": "C-1", "name": "Ali"}, "amount": 250, "items": [{"sku": "SKU-1", "qty": 2}]}
    request("POST", "/v1/orders", order, label="normal order → 201")
    request("POST", "/v1/orders", {**order, "amount": 25000}, label="amount > 10000 → 402")
    request("POST", "/v1/orders", order, headers={"X-Scenario": "decline"}, label="X-Scenario: decline → 422")
    request("POST", "/v1/orders", {"customer": {"id": "C-2"}, "amount": 10}, label="no items → 400")

    title(4, "Weighted variants", "60 % three items, 25 % none, 15 % a slow 503. Ten calls:")
    results = [request("GET", "/v1/recommendations", quiet=True) for _ in range(10)]
    for status, data, ms in results:
        print(f"   {status}  {ms:5.0f} ms  {data.decode()}")

    title(5, "Route rate limit", "/v1/search allows a burst of 2, then about 2 per second.")
    summary([request("GET", f"/v1/search?q=shoes{i}") for i in range(4)])

    title(6, "Route capacity, queue and queue timeout",
          "/v1/payments: 2 at a time, 2 may wait up to 300 ms, each takes 400 ms. Six at once: "
          "2 served, 2 time out in the queue, 2 refused because the queue is full.")
    summary(parallel([(("POST", "/v1/payments", {"amount": 10 + i}), {"label": f"payment {i}"}) for i in range(6)]))

    title(7, "A client that gives up", "100 ms client timeout on a 400 ms payment. With abandoned_requests: finish "
          "the worker stays busy after the client left (outcome client_gone in the log).")
    request("POST", "/v1/payments", {"amount": 1}, timeout=0.1)
    s = stats()
    print(c("1", f"   right after: in_flight={s['in_flight']}, client_gone={s['requests']['client_gone']}"))
    time.sleep(0.5)
    print(c("1", f"   0.5 s later: in_flight={stats()['in_flight']}"))

    title(8, "Injected errors", "/v1/flaky fails half the time.")
    summary([request("GET", "/v1/flaky", quiet=True) for _ in range(10)])

    title(9, "A hang", "/v1/stuck holds its slot for 2 s, then answers 504.")
    request("GET", "/v1/stuck")

    title(10, "Network faults", "A truncated body, a reset connection, and a body sent at 2 KB/s.")
    request("GET", "/v1/reports/r-9", label="truncate_rate: 1")
    request("GET", "/v1/legacy", label="reset_rate: 1")
    request("GET", "/v1/export", label="bytes_per_sec: 2000, 6000 bytes → about 3 s")

    title(11, "Form body", "application/x-www-form-urlencoded fields are read like JSON ones.")
    request("POST", "/v1/login", urllib.parse.urlencode({"username": "ayse", "password": "x"}),
            headers={"Content-Type": "application/x-www-form-urlencoded"})

    title(12, "Not found", "No route matches.")
    request("GET", "/v2/unknown")

    title(13, "A change while running", "PATCH a service-wide rate limit of 3 per second, hit it, then remove it.")
    request("PATCH", "/__admin/config", {"rate_limit": {"rps": 3, "burst": 3}}, quiet=True)
    print("   PATCH /__admin/config {\"rate_limit\":{\"rps\":3,\"burst\":3}}")
    summary([request("GET", "/v1/health", quiet=True) for _ in range(6)])
    request("PATCH", "/__admin/config", {"rate_limit": {"rps": 0}}, quiet=True)
    print("   PATCH /__admin/config {\"rate_limit\":{\"rps\":0}}  (limit removed)")

    title(14, "A stuck pod: round robin vs least connections",
          "PATCH pod 1 to 1.5 s per request, then send 8 requests 50 ms apart with each balancer.")
    request("PATCH", "/__admin/config", {"pods": {"overrides": [{"pod": 1, "latency": {"dist": "fixed", "ms": 1500}}]}},
            quiet=True)
    for balancer in ("round_robin", "least_connections"):
        request("PATCH", "/__admin/config", {"pods": {"balancer": balancer}}, quiet=True)
        before = [p["requests"] for p in stats()["pods"]]
        results = [None] * 8

        def call(i):
            results[i] = request("GET", "/v1/health", quiet=True)

        threads = []
        for i in range(8):
            threads.append(threading.Thread(target=call, args=(i,)))
            threads[-1].start()
            time.sleep(0.05)
        for t in threads:
            t.join()
        after = [p["requests"] for p in stats()["pods"]]
        slow = sum(1 for _, _, ms in results if ms > 1000)
        sent = [a - b for a, b in zip(after, before)]
        print(f"   {balancer:18} pod 0: {sent[0]}, pod 1 (stuck): {sent[1]}  →  {slow} of 8 callers waited 1.5 s")
    request("PATCH", "/__admin/config", {"pods": {"balancer": "round_robin", "overrides": []}}, quiet=True)
    print("   (pod 1 healthy again, balancer back to round_robin)")

    title(15, "Timeline", "Start the scripted slowdown: 300 ms from 1.5 s to 3.5 s, then back. One call every 0.5 s:")
    request("POST", "/__admin/timeline/start", quiet=True)
    start = time.perf_counter()
    while time.perf_counter() - start < 4.5:
        t = time.perf_counter() - start
        status, _, ms = request("GET", "/v1/customers/1", quiet=True)
        print(f"   t={t:4.1f}s  {status}  {ms:5.0f} ms  " + c("2", "█" * int(ms / 10)))
        time.sleep(0.5)

    title(16, "What the dependency saw", "/__admin/stats after the tour.")
    s = stats()
    print("   outcomes: " + ", ".join(f"{k}={v}" for k, v in s["requests"].items() if v))
    print("   network faults: " + ", ".join(f"{k}={v}" for k, v in s["network_faults"].items()))
    print("   pods: " + ", ".join(f"pod {p['pod']}: {p['requests']} requests" for p in s["pods"]))
    print()


if __name__ == "__main__":
    main()
