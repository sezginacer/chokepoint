# chokepoint

**A fake external service whose capacity you control, for finding out what your app does when a dependency becomes the bottleneck.**

Your service calls an external API. In production, that API is sometimes the slowest part of the chain: it has a fixed number of workers, a queue, a rate limit and a long latency tail. Most mocks answer instantly or with a fixed delay, so a load test against them tells you how your app behaves when the dependency is *never* the problem.

chokepoint answers like the real API, with the same paths and response bodies, but you choose how it behaves under load:

- how many requests it processes at once, how many wait in its queue and for how long
- how many requests per second it accepts
- how its latency is distributed, and how much slower it gets as it fills up
- how often it fails or hangs

You can change all of this **while the test is running** and watch your app react.

```
            constant load                    ┌──────────── chokepoint ─────────────┐
  k6  ───────────────────────▶  your app  ──▶│ rate limit → slots + queue → latency │
   │                                         │            → faults → response       │
   └── PATCH /__admin/config mid-test ──────▶└──────────────────────────────────────┘
```

## Quick start

Requires Rust 1.85 or newer.

```bash
cargo build --release
./target/release/chokepoint config.yaml
```

```bash
curl -i http://127.0.0.1:8080/v1/customers/42
```

Then point your app's dependency URL at `http://<chokepoint-host>:8080`.

## How a request is handled

1. **Route match.** The first route whose method and path match is used. No match returns `404`.
2. **Rate limit.** Over the limit returns `429` with `Retry-After: 1`.
3. **Capacity.** The request takes a free slot. If all slots are busy, it waits in the queue. A full queue, or a wait longer than `queue_timeout_ms`, returns `503`.
4. **Latency.** The delay is a sample from the latency distribution, plus the `load_curve` penalty for the current number of in-flight requests.
5. **Faults.** A `hang_rate` share of requests holds its slot for `hang_ms`, then gets `504`. An `error_rate` share gets `error_status` after the delay.
6. **Response.** Everything else gets the route's status, headers and templated body.

Because slots are limited, latency rises on its own once the load exceeds capacity: requests start queueing, as they would in front of a real bottleneck. `load_curve` adds the slowdown a real service shows *before* it saturates, such as CPU contention or lock waits.

## Configuration

[`config.yaml`](config.yaml) is a commented example. Every field is optional.

| Section | Fields | Default |
|---|---|---|
| `capacity` | `max_concurrency` (0 = unlimited), `queue_size`, `queue_timeout_ms` (0 = forever), `reject_status` | 100, 1000, 1000, 503 |
| `rate_limit` | `rps` (0 = off), `burst` (0 = rps), `status` | off, 429 |
| `load_curve` | list of `{ above_inflight, extra_ms }` | empty |
| `latency` | `dist`: `none`, `fixed {ms}`, `uniform {min_ms, max_ms}`, `normal {mean_ms, stddev_ms}`, `lognormal {median_ms, p99_ms}` | fixed 20 ms |
| `errors` | `error_rate`, `error_status`, `error_body`, `hang_rate`, `hang_ms` | no faults |
| `routes[]` | `method`, `path`, `status`, `content_type`, `headers`, `body`, plus optional `latency` and `errors` overrides | none |

`lognormal` is usually the most realistic choice: give it the median and p99 you see from the real service.

**Paths** support `:name` segments, which are captured, and a trailing `*`. **Bodies** support placeholders: `{{name}}` for captured segments, `{{method}}`, `{{path}}`, `{{query}}`, `{{req_body}}`, `{{now_ms}}` and `{{rand}}` (random hex id).

```yaml
routes:
  - method: POST
    path: /v1/payments
    status: 201
    headers: { X-Request-Id: "{{rand}}" }
    body: '{"paymentId":"{{rand}}","status":"APPROVED","request":{{req_body}}}'
    latency: { dist: lognormal, median_ms: 120, p99_ms: 900 }
    errors: { error_rate: 0.03, error_status: 502 }
```

## Changing behaviour during a test

| Endpoint | What it does |
|---|---|
| `PATCH /__admin/config` | Changes only the fields you send (JSON merge patch) |
| `PUT /__admin/config` | Replaces the whole config |
| `POST /__admin/reload` | Reloads the config file |
| `GET /__admin/config` | Returns the current config |
| `GET /__admin/stats` | Returns in-flight and queued requests, plus counters |
| `GET /metrics` | Prometheus metrics |

```bash
# the dependency loses most of its capacity
curl -X PATCH 127.0.0.1:8080/__admin/config -d '{"capacity":{"max_concurrency":10}}'

# and gets slow
curl -X PATCH 127.0.0.1:8080/__admin/config -d '{"latency":{"dist":"lognormal","median_ms":300,"p99_ms":2000}}'

# back to the file
curl -X POST 127.0.0.1:8080/__admin/reload
```

`PATCH` and `PUT` accept JSON or YAML. Invalid values, including misspelled field names, return `400` and leave the config unchanged. Requests already waiting in the queue pick up new limits immediately. `listen` is only read at startup.

## Metrics

| Metric | Meaning |
|---|---|
| `chokepoint_requests_total{outcome}` | `ok`, `error_injected`, `hang_injected`, `rejected_queue_full`, `rejected_queue_timeout`, `rejected_rate_limit`, `not_found` |
| `chokepoint_in_flight`, `chokepoint_queued` | requests holding a slot, and requests waiting for one |
| `chokepoint_response_seconds` | histogram of arrival-to-response time, for requests that got a slot |
| `chokepoint_queue_wait_seconds` | histogram of time spent waiting for a slot |
| `chokepoint_config_*` | current limits, so config changes show up on your graphs |

Put these next to your app's own metrics on one dashboard. That is where cause and effect become visible.

## Measuring the impact on your app

[`k6/degrade.js`](k6/degrade.js) keeps a **constant arrival rate** against your app and degrades chokepoint halfway through. The run has three phases:

1. **normal:** the dependency behaves normally.
2. **degraded:** the dependency drops to 10 slots and gets slow.
3. **recovery:** the dependency's normal settings are restored.

```bash
k6 run -e APP_URL=http://127.0.0.1:9000/api/orders -e MOCK_URL=http://127.0.0.1:8080 k6/degrade.js
```

Optional settings: `RATE` (requests per second, default 300) and `PHASE_S` (seconds per phase, default 60). The summary reports each phase separately. Here is a 300 rps run with 20 s phases, aimed at chokepoint directly:

| Phase | p50 | p99 | Failed |
|---|---|---|---|
| normal | 42 ms | 265 ms | 0.96 % (the configured 1 % error rate) |
| degraded | 0.35 ms | 2.71 s | 89.6 % (most requests rejected at once: the queue is full) |
| recovery | 49 ms | 979 ms | 1.81 % |

Use a constant arrival rate, not a fixed number of looping users. With looping users, a slow dependency makes every user wait, so the offered load drops just when it matters. Your graphs then look calmer than production would be.

When chokepoint is slow, watch your app for:

- p50 and p99 latency, throughput and error rate
- HTTP client connection pool and thread pool usage
- timeouts and retries, which can multiply load on a struggling dependency
- whether your circuit breaker opens and closes when it should

If your connection pool is smaller than chokepoint's `max_concurrency`, the bottleneck is your pool, not the dependency. chokepoint is a quick way to find that out.

### When the service does not recover

With all slots busy, chokepoint can carry roughly `max_concurrency / (mean latency + extra_ms)` requests per second. If that is below the incoming rate, the queue built up during an outage never drains, and the service stays slow after capacity comes back. Real systems do this too; it is called a metastable failure.

To test your app against that state, raise the last `load_curve` step: in the example config, `extra_ms: 200` does it at 300 rps. Otherwise, keep that formula above your test rate.

## Tips

- Run chokepoint and the load generator on different machines from your app, so they do not compete for CPU.
- Use `127.0.0.1` rather than `localhost` with tools such as `ab`, which may resolve `localhost` to IPv6.
- `hang_rate` holds a slot for the whole `hang_ms`, like a stuck worker. A few hangs can therefore use up capacity quickly.

## Limitations

- Capacity and rate limit apply to the whole service, not per route. Latency and faults can be set per route.
- There are no network-level faults (connection resets, slow response bodies). For those, put [Toxiproxy](https://github.com/Shopify/toxiproxy) in front of chokepoint.
