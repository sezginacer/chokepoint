# Benchmarks

How much load one chokepoint process carries, and how exactly it keeps the latency you
configure. Measured on 2026-11-30 with chokepoint 0.1.1 (release build) on an Apple M1 Pro
(8 cores, 16 GB), with **k6 on the same machine**. k6 itself uses a large share of the CPU,
so these are lower bounds for chokepoint.

| Test | What it does | Result |
|---|---|---|
| Throughput | `GET /plain`, no latency, 200 connections, 15 s | **83,400 requests/s**, p99 8 ms |
| Templates and variants | `POST` with a templated body, header, generators and two `when` variants | **67,900 requests/s**, p99 10 ms |
| Latency accuracy | 2,000 requests/s to a route with a fixed 50 ms latency | p50 **51.1 ms**, p99 **52.4 ms** |
| Many requests in flight | 10,000 requests/s to a route with a fixed 1 s latency, 20 s | **10,009 requests in flight** at once, p99 1.00 s, 393 MB |

**What this means for a test.** A single process is very unlikely to be the bottleneck:
the dependencies it stands in for typically handle tens to hundreds of requests at once,
and chokepoint adds about 1 to 2.5 ms on top of the latency you set, client and loopback
included. One process holds ten thousand slow requests at a time, at about 40 KB each.
Idle, it uses 3.5 MB.

**The 0.16 % failed requests in the last test** were connection resets while k6 opened
about 10,000 connections within the first second. macOS caps the queue of not yet accepted
connections at 128 (`kern.ipc.somaxconn`). Linux allows 4096 by default. On macOS, raise it
with `sudo sysctl kern.ipc.somaxconn=1024` for tests like this. Requests on established
connections did not fail.

## Run them

```bash
cargo build --release
ulimit -n 40000                              # enough file descriptors for 10,000 connections
./target/release/chokepoint bench/config.yaml &
k6 run -e TEST=max bench/bench.js            # or: template, latency, holding
```

[`config.yaml`](config.yaml) has unlimited capacity, so the tests measure chokepoint itself
rather than a configured limit. [`bench.js`](bench.js) describes each test.
