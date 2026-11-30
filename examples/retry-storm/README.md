# Retry storm

What a 10-second slowdown of a dependency does to an app, with two retry policies.

![Requests, queue and successful responses over time for both policies](retry-storm.svg)

**Setup.** The dependency is chokepoint with [`config.yaml`](config.yaml): 20 workers at
about 50 ms per request, so it carries about 340 requests/s. A timeline slows it to 250 ms
per request (about 74 requests/s) from 20 s to 30 s. With `abandoned_requests: finish`, a
request whose client timed out still keeps its worker busy until done, as in most servers.

The app is [`client.js`](client.js): 150 requests/s, a 300 ms timeout, and one of two retry
policies:

| | Naive | Tuned |
|---|---|---|
| Retries | 3, at once | 1, after an exponential backoff with full jitter |
| Load on the dependency during the slowdown | ~590 requests/s (4×) | ~300 requests/s (2×) |
| Back to normal after the dependency recovered at 30 s | **19.8 s later** | 1.5 s later |
| Requests that succeeded in the end | 49.7 % | 83.6 % |

**What happens.** During the slowdown every request times out, and the naive policy turns
each one into four. Each timed-out attempt still holds a worker until its work is done,
so the queue stays full. When the dependency recovers at 30 s, it can again do about
340 requests/s, but the retries keep sending about 590/s: the overload sustains itself
for almost 20 more seconds, although nothing is wrong any more. This is a metastable
failure. With one jittered retry the extra load stays below the recovered capacity, and
the queue drains within two seconds.

The gap in the naive lines around 49-52 s is missing samples: the stats poller itself
was delayed while the backlog cleared.

**Run it yourself** (about 2.5 minutes; needs k6):

```bash
cargo build --release
python3 examples/retry-storm/run.py     # writes results/naive.csv and results/tuned.csv
python3 examples/retry-storm/plot.py    # draws retry-storm.svg
```

Numbers vary a little from run to run and machine to machine; the shape does not. These
come from an Apple M1 Pro, with chokepoint and k6 on the same machine.
