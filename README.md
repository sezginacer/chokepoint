<div align="center">

# 🚧 chokepoint

### Find out what your app does when a dependency becomes the bottleneck.

A stand-in for your external service that answers like the real one,<br>
but with **capacity, queueing, latency and failures you control**, even mid-test.

[![CI](https://github.com/sezginacer/chokepoint/actions/workflows/ci.yml/badge.svg)](https://github.com/sezginacer/chokepoint/actions/workflows/ci.yml)
![Rust](https://img.shields.io/badge/Rust-1.85%2B-b7410e?logo=rust&logoColor=white)
![Tokio](https://img.shields.io/badge/async-tokio%20%2B%20axum-2b6cb0)
![k6](https://img.shields.io/badge/load%20test-k6-7d64ff?logo=k6&logoColor=white)
![Prometheus](https://img.shields.io/badge/metrics-Prometheus-e6522c?logo=prometheus&logoColor=white)
[![License: MIT](https://img.shields.io/badge/license-MIT-green)](LICENSE)

[Why](#-why) · [Compared](#-compared-to-other-tools) · [Quick start](#-quick-start) · [OpenAPI import](#-start-from-an-openapi-spec) · [How it works](#%EF%B8%8F-how-it-works) · [Configuration](#%EF%B8%8F-configuration) · [Templates](#-response-templates) · [Variants](#-response-variants) · [Per-route limits](#-per-route-limits) · [Pods](#-several-pods-behind-a-load-balancer) · [Network faults](#-network-faults) · [Live changes](#-change-it-while-the-test-runs) · [Timeline](#%EF%B8%8F-timeline) · [Measuring impact](#-measuring-the-impact-on-your-app) · [Request log](#-request-log) · [Metrics](#-metrics) · [Performance](#-performance)

</div>

---

## 🤔 Why

Your service calls an external API. In production, that API is sometimes the slowest part of the chain: it has a fixed number of workers, a queue, a rate limit and a long latency tail.

Most mocks answer instantly or after a fixed delay. A load test against them only tells you how your app behaves when the dependency is **never** the problem.

chokepoint keeps the real API's paths and response bodies, and lets you decide how it behaves under load:

<table>
<tr>
<td width="50%" valign="top">

**🎛️ Capacity**<br>
Slots processed at once, a bounded queue and a queue timeout, for the service, per route, or per pod behind a load balancer. Past capacity, latency rises on its own because requests start to queue.

</td>
<td width="50%" valign="top">

**🚦 Rate limit**<br>
A token bucket with burst. Excess requests get `429` and `Retry-After`.

</td>
</tr>
<tr>
<td valign="top">

**🐢 Realistic latency**<br>
`fixed`, `uniform`, `normal` or long-tailed `lognormal`, plus a **load curve** that slows the service down as it fills up.

</td>
<td valign="top">

**💥 Fault injection**<br>
Error responses, hangs, one stuck pod among healthy ones, work that goes on after the client gave up, and network faults: dropped connections, cut-off bodies, slow transfers.

</td>
</tr>
<tr>
<td valign="top">

**🔁 Live reconfiguration**<br>
`PATCH` any setting while the test runs, or schedule changes in a **timeline**. Requests already waiting in the queue pick up the new limits.

</td>
<td valign="top">

**📈 Observable**<br>
Prometheus metrics for outcomes, slots, queues, latency, pods and the current limits, plus an optional log line for every request.

</td>
</tr>
<tr>
<td valign="top">

**🧩 Realistic responses**<br>
Templates that echo the request, generators for ids, numbers and dates, and variants chosen by conditions on the request or by weight.

</td>
<td valign="top">

**📥 OpenAPI import**<br>
`chokepoint import api.yaml` turns an OpenAPI 3 or Swagger 2.0 spec into a ready config, with schema-based bodies and every documented error on call.

</td>
</tr>
</table>

## 🆚 Compared to other tools

chokepoint is narrow on purpose: it models a dependency **that runs out of capacity**. Other tools are broader, and they combine well with it.

| | chokepoint | [WireMock](https://wiremock.org) | [Toxiproxy](https://github.com/Shopify/toxiproxy) | [Mountebank](https://www.mbtest.org) |
|---|---|---|---|---|
| What it is | Simulated HTTP service | HTTP stub server | TCP proxy in front of a real service | Multi-protocol stub server |
| Answers on its own | Yes, templated | Yes, templated | No, needs the real service | Yes |
| Latency | Distributions, load curve, per route, per pod | Fixed and random delays | Latency with jitter, bandwidth | Fixed waits |
| **Slots, queue, queue timeout, rejections** | **Yes** | No | No | No |
| **Latency that grows with load** | **Yes** | No | No | No |
| Rate limit (429) | Yes, service and route | No | No | No |
| Several pods behind a balancer | Yes | No | No | No |
| Network faults | Reset, truncate, slow body | Reset, empty or malformed response, slow body | Richest: reset, timeout, slicer, slow close, bandwidth, … | Some |
| Changes during a test | Admin API and scripted timeline | Admin API | Admin API | Admin API |
| Record and playback, stateful scenarios | No | Yes | — | Proxy recording |
| Protocols | HTTP | HTTP(S) | Any TCP | HTTP(S), TCP, SMTP |
| Runs as | One small binary | JVM | Go binary | Node.js |

**When to use which.** Use **chokepoint** when the question is "what does my app do when this dependency saturates, queues and recovers?". Use **WireMock** or **Mountebank** for detailed functional stubbing: rich request matching, stateful scenarios, recording real traffic. Use **Toxiproxy** for connection-level faults against a real service or database. Toxiproxy in front of chokepoint gives you both: capacity behaviour and low-level network faults.

## 🚀 Quick start

**With Homebrew** (macOS and Linux):

```bash
brew install sezginacer/tap/chokepoint
chokepoint config.yaml
```

To try it with the example config:

```bash
chokepoint "$(brew --prefix)/share/chokepoint/config.yaml"
```

The sample OpenAPI specs and the k6 scenario are in the same folder.

**Or download a binary** from the [latest release](https://github.com/sezginacer/chokepoint/releases/latest). Each archive holds the `chokepoint` binary, this README, the example config, sample OpenAPI specs, the k6 scenario, and `THIRD_PARTY_LICENSES.txt` with the licenses of the open source crates built into the binary.

| System | Archive |
|---|---|
| Linux x86_64 (static, any distribution) | `chokepoint-v<version>-x86_64-unknown-linux-musl.tar.gz` |
| Linux ARM64 (static) | `chokepoint-v<version>-aarch64-unknown-linux-musl.tar.gz` |
| macOS Apple Silicon | `chokepoint-v<version>-aarch64-apple-darwin.tar.gz` |
| macOS Intel | `chokepoint-v<version>-x86_64-apple-darwin.tar.gz` |

```bash
gh release download --repo sezginacer/chokepoint --pattern '*x86_64-unknown-linux-musl.tar.gz*'
shasum -a 256 -c chokepoint-*.sha256
tar -xzf chokepoint-*.tar.gz && cd chokepoint-*/
./chokepoint config.yaml
```

> [!NOTE]
> The macOS binaries are not signed. If macOS blocks a binary you downloaded with a browser, run `xattr -d com.apple.quarantine chokepoint` once.

**With Cargo** (Rust 1.85 or newer):

```bash
git clone https://github.com/sezginacer/chokepoint && cd chokepoint
cargo run --release -- config.yaml
```

**With Docker:**

```bash
docker build -t chokepoint .
docker run --rm -p 8080:8080 -v "$PWD/config.yaml:/etc/chokepoint/config.yaml:ro" chokepoint
```

**With Docker Compose**, which also starts Prometheus scraping chokepoint every second on [localhost:9090](http://localhost:9090):

```bash
docker compose up --build
```

Then:

```console
$ curl -s 127.0.0.1:8080/v1/customers/42
{"id":"42","name":"Test Customer","status":"ACTIVE","include":"","fetchedAt":1795989127376}
```

Point your app's dependency URL at `http://<chokepoint-host>:8080`.

**To see everything at once**, take the [tour](examples/tour): a server config that uses every feature, and a script that tries each one while the server logs every request.

```bash
./target/release/chokepoint examples/tour/config.yaml     # one terminal
python3 examples/tour/tour.py                              # another
```

**To check a config without starting the server** (including `body_file` paths, `timeline` steps, and warnings for routes shadowed by an earlier route without `when`):

```bash
chokepoint check config.yaml
```

<details>
<summary><b>🧰 Make targets</b></summary>

<br>

| Target | What it does |
|---|---|
| `make run` | Build and run with `CONFIG` (default `config.yaml`) |
| `make check` | Format check, clippy and tests, the same as CI |
| `make coverage` | Line coverage report (needs [`cargo-llvm-cov`](https://github.com/taiki-e/cargo-llvm-cov)) |
| `make licenses` | Write `THIRD_PARTY_LICENSES.txt` for the dependencies (needs [`cargo-about`](https://github.com/EmbarkStudios/cargo-about)) |
| `make audit` | Check dependencies for known vulnerabilities (needs [`cargo-audit`](https://github.com/rustsec/rustsec/tree/main/cargo-audit)) |
| `make load` | Run the k6 scenario. Takes `APP_URL`, `MOCK_URL`, `RATE`, `PHASE_S`, `MODE` |
| `make import SPEC=api.yaml` | Write `config.generated.yaml` from an OpenAPI spec (`OUT=` to choose the file) |
| `make docker` | Build the Docker image |
| `make up` / `make down` | Start or stop chokepoint and Prometheus with Docker Compose |

</details>

## 📥 Start from an OpenAPI spec

If the dependency has an OpenAPI 3 (3.0, 3.1) or Swagger 2.0 document, generate a config from it instead of writing the routes by hand:

```bash
chokepoint import api.yaml -o config.yaml
# or with Docker (--user lets the container write into your folder)
docker run --rm --user "$(id -u):$(id -g)" -v "$PWD:/w" chokepoint import /w/api.yaml -o /w/config.yaml
```

`-o` does not overwrite an existing file unless you add `--force`. The result is an ordinary config, a starting point to edit. Templates, variants, limits and faults all work on it. Try it with [`examples/orders-api.yaml`](examples/orders-api.yaml), or its Swagger 2.0 twin [`examples/orders-api-swagger2.yaml`](examples/orders-api-swagger2.yaml), which gives the same config.

**Swagger 2.0** is read by rewriting it as OpenAPI 3 first: `host`, `basePath` and `schemes` become the server, `definitions`, shared `parameters` and shared `responses` are followed, `produces` and `consumes` pick the media types, `examples` keyed by media type are used, `in: body` and `in: formData` parameters become the request body, and response `headers` keep their types.

**Routes.** There is one route per path and method. `{id}` becomes `:id`, and the path of the first server URL is kept as a prefix (`/v1`). Literal paths come before parameters, so `/orders/latest` is not read as an order id.

**The main response.** The route's response is the lowest documented `2xx`, or `default`. Its body is taken from the spec's `example` or `examples` when there is one. Otherwise it is built from the schema:

| Schema | Becomes |
|---|---|
| `format: uuid` · `date-time` · `date` | `{{uuid}}` · `{{now.iso}}` · `{{now.date}}` |
| `format: email` · `uri` · `hostname` · `ipv4` | plausible generated values |
| `enum: [A, B]` | `{{random.pick('A', 'B') \| json}}` |
| `integer` / `number` with `minimum`, `maximum`, `exclusiveMinimum`, `exclusiveMaximum` | `{{random.int(…)}}` / `{{random.float(…)}}` within the range. Both the flag form (2.0, 3.0) and the number form (3.1) of the exclusive bounds work |
| `multipleOf` | one of the multiples in range |
| `format: int32` | kept within 32 bits |
| `boolean` | `{{random.bool}}` |
| `string` with `minLength`, `maxLength` | `{{random.string(n)}}` of a fitting length, or `""` for `maxLength: 0` |
| `format: byte` · `binary` · `password` · `ipv6` | base64 text · random text · random text · an IPv6 address |
| `const`, or a property `example` | that value |
| a property named like a path parameter | `{{path.<name>}}`: the value from the request |
| a top-level property **required** in the request body | `{{body.<name> \| json}}`: echoed back |
| `$ref`, `allOf`, `oneOf`, `anyOf`, arrays, nested objects | followed, merged, or the first option |
| arrays with `minItems`, `maxItems` | 2 items by default, within the limits, at most 10 |
| `additionalProperties` (maps) | an object with `key1` and `key2` of that value type |
| response `headers` | route headers of the right type, for the main response and each variant |

**Other responses.** Every other documented status becomes a [variant](#-response-variants) that is sent when the request asks for it:

```bash
curl -H 'X-Chokepoint-Response: 404' 127.0.0.1:8080/v1/orders/1
```

This way a test can trigger a specific error on purpose: "what does my app do on a 404 from this service?". To return an error at random instead, replace its `when` with a `weight`.

The generated config is validated before it is written. Recursive schemas stop after a few levels, and literal text from the spec is never read as a template.

## ⚙️ How it works

```mermaid
flowchart TD
    A([request]) --> R{route matches?<br>method, path, when}
    R -- no --> N404[404]
    R -- yes --> L{within<br>rate limits?}
    L -- no --> N429[429 + Retry-After]
    L -- yes --> S

    subgraph P [slot: route pool, then service pool]
        S{free<br>slot?} -- no --> Q{room in<br>queue?}
        Q -- yes --> W[wait]
    end

    Q -- no --> N503a[503 queue full]
    W -- timed out --> N503b[503 queue timeout]
    S -- yes --> V[pick response<br>or variant]
    W -- got a slot --> V
    V --> F{fault<br>roll}
    F -- hang --> H[hold slot for hang_ms,<br>then 504]
    F -- error / ok --> D[latency +<br>load curve]
    D --> OUT[response,<br>or error_status]
    OUT --> NF{network<br>fault?}
    NF -- reset --> X1[close,<br>nothing sent]
    NF -- truncate --> X2[half the body,<br>then close]
    NF -- none --> X3[send, throttled<br>if bytes_per_sec]
```

Rate limits and slots are checked twice when a route sets its own: first the route's, then the service's. The response is [picked](#-response-variants) before the wait, since a variant can have its own latency. A hang replaces the latency rather than adding to it.

> [!NOTE]
> Limited slots are what make chokepoint behave like a real bottleneck. Once the load exceeds capacity, requests queue and latency grows without any extra configuration. `load_curve` adds the slowdown a real service shows **before** it saturates, such as CPU contention or lock waits.

## 🛠️ Configuration

[`config.yaml`](config.yaml) is a commented example. Every field is optional.

```yaml
capacity:   { max_concurrency: 50, queue_size: 200, queue_timeout_ms: 2000 }
rate_limit: { rps: 0 }                      # 0 = off
latency:    { dist: lognormal, median_ms: 40, p99_ms: 250 }
load_curve:                                 # slower as it fills up
  - { above_inflight: 30, extra_ms: 20 }
  - { above_inflight: 45, extra_ms: 60 }
errors:     { error_rate: 0.01, error_status: 500 }

routes:
  - method: POST
    path: /v1/payments
    status: 201
    headers: { X-Request-Id: "{{header.x-request-id | default:'generated'}}" }
    body: '{"paymentId":"{{uuid}}","orderId":"{{body.orderId}}","amount":{{body.amount | json}}}'
    latency: { dist: lognormal, median_ms: 120, p99_ms: 900 }   # per-route override
    errors:  { error_rate: 0.03, error_status: 502 }
```

<details>
<summary><b>📖 Full reference</b></summary>

<br>

| Section | Field | Default | Meaning |
|---|---|---|---|
| `capacity` | `max_concurrency` | `100` | Requests processed at once. `0` = unlimited |
| | `queue_size` | `1000` | Requests allowed to wait for a slot |
| | `queue_timeout_ms` | `1000` | Longest wait in the queue. `0` = forever |
| | `reject_status` | `503` | Status when the queue is full or the wait times out |
| `rate_limit` | `rps` | `0` | Accepted requests per second. `0` = off |
| | `burst` | `0` | Bucket size. `0` = same as `rps` |
| | `status` | `429` | Status when over the limit |
| `load_curve[]` | `above_inflight`, `extra_ms` | empty | Extra latency once in-flight requests pass the threshold. The highest threshold passed wins |
| `latency` | `dist` | `fixed` 20 ms | `none` · `fixed {ms}` · `uniform {min_ms, max_ms}` · `normal {mean_ms, stddev_ms}` · `lognormal {median_ms, p99_ms}` |
| `errors` | `error_rate` | `0` | Share answered with `error_status` |
| | `error_status`, `error_body` | `500`, JSON | The injected error |
| | `hang_rate`, `hang_ms` | `0`, `60000` | Share that holds a slot for `hang_ms`, then gets `504` |
| `network` | `reset_rate`, `truncate_rate`, `bytes_per_sec` | `0`, `0`, `0` | [Network faults](#-network-faults) |
| `pods` | `count`, `balancer`, `overrides[]` | `1`, `round_robin`, none | [Several pods](#-several-pods-behind-a-load-balancer). With more than one pod, `capacity` is per pod |
| `log_requests` | `true` or `false` | `false` | One line per request on stdout; see [Request log](#-request-log) |
| `log_format` | `text` or `json` | `text` | How each log line is written |
| `seed` | integer | none | Makes random draws repeatable; see [Repeatable randomness](#repeatable-randomness) |
| `abandoned_requests` | `cancel` or `finish` | `cancel` | What a worker does when its client disconnects: free the slot at once, or [finish the work](#what-a-worker-does-when-the-client-gives-up) |
| `timeline` | `autostart`, `steps[]` (`at`, `patch` or `reset`) | `true`, empty | [Scheduled config changes](#%EF%B8%8F-timeline) |
| `routes[]` | `name` | none | A short name for the route in metrics, stats and the request log, such as `register`. Must be unique |
| | `method` | any | HTTP method, or `*` |
| | `path` | `/*` | `:name` captures a segment; a trailing `*` matches the rest. `/metrics` and `/__admin/...` belong to the admin API and are refused; `chokepoint import` skips them |
| | `when` | none | Conditions the request must also meet, as in [variants](#-response-variants). Routes are tried in order, so several can share a path; see [One address, many operations](#one-address-many-operations) |
| | `random_key` | none | A template such as `'{{body.orderId}}'`: requests with the same value get the same random draws; see [Repeatable randomness](#repeatable-randomness) |
| | `status`, `content_type` | `200`, `application/json` | The response status and type. A `json` content type turns on JSON escaping in templates |
| | `headers`, `body` | none, `{}` | [Templates](#-response-templates) |
| | `body_file` | none | A file whose content is the body, also a template. The path is relative to the config file. Read at startup and on reload; `PUT` and `PATCH` refuse it, so the unauthenticated admin API cannot read files |
| | `echo_headers` | none | Request headers copied to the response when present |
| | `responses[]` | none | [Variants](#-response-variants): `when` or `weight`, plus any of `status`, `content_type`, `headers`, `body`, `body_file`, `latency` |
| | `latency`, `errors`, `network` | global | Per-route overrides |
| | `capacity`, `rate_limit` | none | The route's own limits, checked before the service-wide ones. See [Per-route limits](#-per-route-limits) |

Response bodies and header values are templates; see [Response templates](#-response-templates).

`listen` (default `0.0.0.0:8080`) is only read at startup. Options given when starting chokepoint take precedence over the config file: `--host 127.0.0.1` replaces the host of `listen` and `--port 9000` (`-p`) its port, as in `chokepoint config.yaml --port 9000`. The address stays the same after a reload or a config change. `chokepoint --version` (`-v`) prints the version. A config changed at runtime keeps the address chokepoint is listening on, so a whole config file can be sent to `PUT /__admin/config` as it is.

</details>

> [!TIP]
> `lognormal` is usually the most realistic choice. Give it the median and p99 you see from the real service.

## 🧩 Response templates

Responses can echo anything from the request: path segments, query parameters, headers, and fields of a JSON or form body.

```yaml
- method: POST
  path: /v1/orders/:orderId
  headers:
    X-Request-Id: "{{header.x-request-id | default:'generated'}}"
  body: >-
    {"orderId":"{{path.orderId}}",
     "customer":"{{body.customer.name}}",
     "firstSku":{{body.items[0].sku | json}},
     "qty":{{body.items[0].qty | default:1 | json}},
     "currency":"{{query.currency | default:'TRY' | upper}}",
     "tenant":"{{header.x-tenant}}",
     "id":"{{uuid}}"}
```

```console
$ curl -X POST '127.0.0.1:8080/v1/orders/A-42?currency=eur' -H 'X-Tenant: acme' \
       -d '{"customer":{"name":"Ali"},"items":[{"sku":"S1","qty":3}]}'
{"orderId":"A-42","customer":"Ali","firstSku":"S1","qty":3,"currency":"EUR","tenant":"acme","id":"d93a278c-…"}
```

An expression is `{{ source | filter | filter }}`.

| Source | Value |
|---|---|
| `path.<name>` | A `:name` segment of the route path, URL-decoded. `{{name}}` works as a short form |
| `query.<name>` | A query parameter, URL-decoded. The first one wins if it repeats |
| `header.<name>` | A request header, case-insensitive |
| `body.<field>…` | A field of the request body. Walk with `.field`, `.0` or `[0]`, and `["key.with.dots"]`. JSON bodies work with any content type; `application/x-www-form-urlencoded` bodies are read as flat fields |
| `body` | The raw request body |
| `method`, `path`, `query` | The request method, path and raw query string |
| Generators | Random values, sequences and timestamps; see below |

| Filter | Effect |
|---|---|
| `json` | Writes a complete JSON value: strings quoted, objects and arrays as JSON, a missing value as `null`. **Use it outside quotes** |
| `default:<value>` | Used when the value is missing, `null` or empty. The value is `'text'`, `"text"`, a number, `true`, `false` or `null`. Quoted strings support `\'` / `\"` and `\\` (other escapes such as `\d` are kept as written) |
| `upper`, `lower` | Changes the case of a string |
| `capture:'<regex>'` | The regex's first group, or the whole match if it has none; missing if it does not match. Reads values out of XML or text bodies: `{{body \| capture:'<OrderId>(.*?)</OrderId>'}}`. Quote the regex; it cannot contain `}}`, and escaped quotes/backslashes follow the same rule as `default:` |
| `raw` | Turns off JSON escaping for this value |

A missing value renders as an empty string, or as `null` with `json`. Numbers, booleans, objects and arrays render as JSON in any case.

### 🎲 Generators

Generators produce a new value on every response. Arguments are literals, checked when the config loads.

```yaml
body: >-
  {"accountNo":"{{random.digits(10)}}","seq":{{seq(1000)}},"score":{{random.int(300, 850)}},
   "balance":{{random.float(0, 5000, 2)}},"vip":{{random.bool(0.1)}},
   "tier":{{random.pick('gold', 'silver', 'bronze') | json}},
   "createdAt":"{{now.iso}}","expiresAt":"{{now.iso(86400)}}"}
```

| Generator | Produces | Example output |
|---|---|---|
| `random.int(min, max)` | Whole number, both ends included | `653` |
| `random.float(min, max[, decimals])` | Number rounded to `decimals` (default 2, up to 10) | `216.93` |
| `random.bool[(p)]` | `true` with probability `p` (default 0.5) | `false` |
| `random.string(len[, charset])` | String of `len` characters. Charsets: `alnum` (default), `alpha`, `lower`, `upper`, `digits`, `hex` | `cI1qEC8iis4B` |
| `random.hex(len)`, `random.digits(len)` | Shorthands for those charsets | `46c185d4`, `5543010684` |
| `random.uuid` or `uuid` | UUID v4 | `d93a278c-cd01-4786-a0cb-e2000d70de79` |
| `random.pick(a, b, …)` | One of the given values, as given: strings stay strings, numbers stay numbers | `"gold"` |
| `seq[(start)]` | A counter shared by the whole process, increasing by 1 per use. Default start is 1 | `1000`, `1001` |
| `now.ms[(offset)]`, `now.s[(offset)]`, `now.iso[(offset)]`, `now.date[(offset)]` | Current time in Unix milliseconds, Unix seconds, ISO 8601 UTC or a UTC date. `offset` is in seconds and may be negative | `2026-11-30T22:12:00.531Z`, `2026-11-30` |
| `rand`, `now_ms` | Older forms of `random.hex(16)` and `now.ms` | |

Numbers and booleans render bare, so put them outside quotes. Strings render escaped, so put them inside quotes or add `| json`. Length is capped at 4096 and `random.pick` at 256 values.

#### Repeatable randomness

Each request draws its random values in a fixed order: the weighted variant, the latency, the injected error or hang, the network fault, then the generators in the response. Two settings make those draws repeatable:

```yaml
seed: 42                                  # optional; the same seed gives the same draws in every run
routes:
  - method: POST
    path: /v1/payments
    random_key: '{{body.orderId}}'        # the same order always gets the same answer
    body: '{"paymentId":"{{uuid}}"}'
    responses:
      - { weight: 95 }
      - { weight: 5, status: 503 }
```

- With `random_key`, requests whose key renders the same get the same variant, latency, faults and generated values, such as the `paymentId` above. A client that retries an order sees the same outcome, which is what idempotency tests need. Without `seed`, the mapping from key to outcome is fixed for the run; with `seed`, for every run.
- With only `seed`, requests are numbered as they arrive and each number gets fixed draws. A run that sends one request at a time repeats exactly; with concurrent requests, the arrival order, and so the draws each request gets, can differ.
- `seq` and `now.*` are counters and clocks, not random, so they are not affected. Neither is the `random` pod balancer.

> [!IMPORTANT]
> **Templates are safe by design.**
> - Templates are checked when the config is loaded. An unknown source or filter, a `path.<name>` that the route does not capture, or a syntax error is a config error, returned as `400` for `PATCH`.
> - Request values are never evaluated as templates. A client sending `{{uuid}}` gets the text `{{uuid}}` back.
> - With a JSON `content_type`, strings are JSON-escaped, so `"` or `\` in the request cannot break out of the string they are placed in. Outside quotes, use `| json`.
> - A header value that would contain a newline or other control character is dropped, so request data cannot add response headers.
> - Nothing is executed: there is a fixed list of sources and filters, and body paths are plain lookups with a depth limit.

## 🎭 Response variants

A route can answer differently depending on the request, or vary at random:

```yaml
- method: POST
  path: /v1/payments
  status: 201
  echo_headers: [x-correlation-id]             # copied back when the request has it
  body: '{"status":"APPROVED","amount":{{body.amount | json}}}'
  responses:
    - when: { body.amount: { gt: 10000 } }
      status: 402
      body: '{"error":"LIMIT_EXCEEDED"}'
    - when: { header.x-test-scenario: decline, method: POST }
      status: 422
      headers: { X-Decline-Reason: insufficient_funds }
    - { weight: 95 }                             # the route's own response, as is
    - { weight: 5, status: 503, latency: { dist: fixed, ms: 2000 } }
```

How one is picked:

1. Variants with `when` are tried in order. The first whose conditions **all** hold wins.
2. Otherwise one of the variants with `weight` is picked, in proportion to the weights. To keep the route's own response in the mix, add a variant with only a weight, as above.
3. Otherwise the route's own response is used.

A variant takes any field it does not set from the route. Its `headers` are added to the route's headers, replacing those with the same name. It can also set its own `latency`.

`when` maps a request value, written as in [templates](#-response-templates) (`body.amount`, `query.mode`, `header.x-tenant`, `path.id`, `method`), to a matcher:

| Matcher | Holds when the value… |
|---|---|
| `value` or `{ eq: value }` | equals it. Loose: `"5"` equals `5`, `"true"` equals `true` |
| `{ ne: value }` | differs from it, or is missing |
| `{ gt: n }`, `{ gte: n }`, `{ lt: n }`, `{ lte: n }` | is a number (or a numeric string) in range |
| `{ in: [a, b] }`, `{ not_in: [a, b] }` | is one of the list, or none of it (missing counts as none) |
| `{ contains: x }` | is a string containing `x`, or an array with an element equal to `x` |
| `{ matches: 'regex' }` | matches the regular expression |
| `{ exists: true }`, `{ exists: false }` | is present and not `null`, or not |

Several matchers in one object must all hold: `{ gte: 100, lt: 500 }`. For "this or that" on one value, use `in` or a regex alternation (`matches: 'a|b'`). There is no OR across different values: write two variants with the same response; the first that matches wins.

> [!TIP]
> Regular expressions use Rust's `regex` crate, which runs in linear time, so a pattern cannot be made slow by the input. Matchers are checked when the config loads, like templates.

## 🚥 Per-route limits

A real service often has one slow endpoint with its own small pool, such as a payments call backed by a slower database, inside a larger shared pool. Give that route its own `capacity` and `rate_limit`:

```yaml
capacity: { max_concurrency: 50 }            # the whole service
routes:
  - method: POST
    path: /v1/payments
    capacity: { max_concurrency: 10, queue_size: 50, queue_timeout_ms: 1000 }
    rate_limit: { rps: 100 }
  - method: GET
    path: /v1/customers/:id                  # only the service-wide limits
```

A request to a limited route passes the route's rate limit, then the service-wide one; then it takes a route slot, then a service slot. So `/v1/payments` never has more than 10 requests in progress, and those 10 still count toward the service's 50. While payments are saturated, other routes keep working as long as the service has room.

Route rejections use the route's own `reject_status` and `status`, and are counted separately (`rejected_route_*`), so you can tell which limit was hit.

Route counters survive config changes: a `PATCH` keeps the in-flight count, queue and rate-limit tokens of every route with the same `name`, or for a route without one, the same method, path and `when`. Raising a route's `max_concurrency` lets its waiting requests in at once.

### One address, many operations

Some services take every call at one address: a SOAP endpoint tells operations apart by the `SOAPAction` header or the body, and a JSON-RPC one by the method in the body. Give each operation its own route with a `when`. Routes are tried in order, and the first whose method, path and `when` all fit takes the request, so each operation gets its own limits, faults and variants:

```yaml
routes:
  - name: register                                 # the route's label in metrics and stats
    path: /soap
    when: { header.soapaction: Register }
    rate_limit: { rps: 1, burst: 1, status: 500 }  # the provider's quota: one call per second
    responses:
      - { weight: 98 }
      - { weight: 2, status: 500, body: '<Fault>busy</Fault>' }
  - path: /soap
    when: { body: { matches: '<SendStart' } }      # the raw body, for XML
    errors: { hang_rate: 1, hang_ms: 30000 }       # only this operation hangs
  - path: /soap                                    # everything else
```

A request that no route fits gets `404`, and the error says when a route had its method and path but its `when` did not hold. To answer everything else, put a route without `when` last, as above.

A route's `when` uses the same matchers as a variant's, except `path.<name>`: path parameters belong to the route that matched, so use them in a variant's `when`.

To serve the WSDL that SOAP clients fetch with `?wsdl`, put it in a file next to the config. The file is a template, so the service address in it can follow the host the client used:

```yaml
  - method: GET
    path: /soap
    when: { query.wsdl: { exists: true } }  # query names are case-sensitive: use the client's ?wsdl or ?WSDL
    content_type: text/xml
    body_file: wsdl/service.wsdl        # <soap:address location="http://{{header.host}}/soap"/>
```

## 🧱 Several pods behind a load balancer

A real service is often several pods behind a load balancer, each with its own workers and queue. One stuck pod is a common outage: the balancer keeps sending it a share of the traffic.

```yaml
capacity: { max_concurrency: 10, queue_size: 50 }   # per pod
pods:
  count: 4
  balancer: round_robin          # random | least_connections
  overrides:
    - { pod: 2, latency: { dist: fixed, ms: 3000 } }   # pod 2 is stuck
```

- Pods are numbered from 0. An override can set a pod's `latency`, `errors`, `network` and `capacity`; it wins over the route and service settings, since a sick pod is sick for every route.
- `round_robin` keeps sending a quarter of the traffic to the stuck pod. `least_connections` sends new requests to the pod with the fewest in progress or waiting, so it steers around a stuck one.
- Rate limits and per-route limits stay service-wide.
- Change the pod count or overrides with `PATCH` or a [timeline](#%EF%B8%8F-timeline) step: "pod 2 gets stuck at 60 s". Pods that remain keep their state.
- Per-pod metrics: `chokepoint_pod_in_flight`, `chokepoint_pod_queued`, `chokepoint_pod_requests_total`, with a `pod` label.

With one pod, the default, everything behaves as before.

## 🔌 Network faults

Real outages are often not clean error responses. `network` changes how a response is delivered, globally or per route:

```yaml
network:
  reset_rate: 0.01      # close the connection before sending anything
  truncate_rate: 0.01   # send the headers and half the body, then close
  bytes_per_sec: 2048   # send the body at this speed (0 = unlimited)
```

| Fault | What the client sees | curl reports |
|---|---|---|
| `reset_rate` | No response at all | `(52) Empty reply from server` |
| `truncate_rate` | Status, headers and the full `Content-Length`, but only half the body | `(18) transfer closed with outstanding read data remaining` |
| `bytes_per_sec` | Headers at once, then a slow body | a long transfer time |

These test what latency and error codes cannot: read timeouts as opposed to connect timeouts, retries of requests that may or may not have been processed, and parsers fed incomplete bodies. Faults apply to normal and injected-error responses, after the latency. They are counted in `chokepoint_network_faults_total{kind}`.

## 🔁 Change it while the test runs

```bash
# the dependency loses most of its capacity...
curl -X PATCH 127.0.0.1:8080/__admin/config -d '{"capacity":{"max_concurrency":10}}'

# ...and gets slow
curl -X PATCH 127.0.0.1:8080/__admin/config -d '{"latency":{"dist":"lognormal","median_ms":300,"p99_ms":2000}}'

# back to what the file says
curl -X POST 127.0.0.1:8080/__admin/reload
```

| Endpoint | What it does |
|---|---|
| `PATCH /__admin/config` | Changes only the fields you send (JSON merge patch) |
| `PUT /__admin/config` | Replaces the whole config |
| `POST /__admin/reload` | Reloads the config file |
| `GET /__admin/config` | Returns the current config |
| `GET /__admin/stats` | Returns in-flight and queued requests, counters, network faults, and for each route its requests by outcome, the responses chosen, and its slots and queue if it has its own limits |
| `GET /__admin/timeline` | Shows the timeline: running, elapsed time, and each step as pending, applied or skipped (with the reason) |
| `POST /__admin/timeline/start` | Starts the timeline from zero, replacing a running one |
| `POST /__admin/timeline/stop` | Stops the timeline; the config stays as it is |
| `GET /metrics` | Prometheus metrics |

`PATCH` and `PUT` accept JSON or YAML. Invalid values, including misspelled field names, return `400` and leave the config unchanged. Changes are applied one at a time, so a `PATCH` and a timeline step that arrive together cannot overwrite each other.

The admin endpoints refuse requests sent by web pages (any request with an `Origin` header, or a `Sec-Fetch-Site` other than `none`), so a page open in your browser cannot change the config. curl, scripts and Prometheus are not affected, and you can still open `/__admin/stats` by typing it into the address bar.

## ⏱️ Timeline

For a test you want to repeat exactly, put the changes in the config instead of sending them by hand:

```yaml
timeline:
  autostart: false        # true: starts with chokepoint
  steps:
    - at: 60s
      patch:
        capacity: { max_concurrency: 10 }
        latency: { dist: lognormal, median_ms: 300, p99_ms: 2000 }
    - at: 90s
      patch: { network: { truncate_rate: 0.05 } }
    - at: 120s
      reset: true         # back to the config the timeline started with
```

- `at` is the time since the timeline started: `1500ms`, `90s`, `2m`, `1h`, or a number of seconds.
- `patch` is applied like `PATCH /__admin/config`, so route counters carry over.
- `reset` goes back to the config as it was when the timeline started.
- Each step is tried when the config loads, and again on every later change: a step that would produce an invalid config is rejected at once, not halfway through your test. A `PATCH` that would make a configured step invalid is refused for the same reason.
- If a running timeline's step no longer applies (say, a `PUT` replaced the config and its timeline), the step is skipped and `GET /__admin/timeline` shows why.

Start the timeline from your load test so both clocks line up. `k6/degrade.js` does this with `MODE=timeline`, in k6's `setup()`.

## 🎯 Measuring the impact on your app

[`k6/degrade.js`](k6/degrade.js) keeps a **constant arrival rate** on your app and degrades chokepoint along the way:

```mermaid
sequenceDiagram
    participant k6
    participant App as your app
    participant CP as chokepoint
    Note over k6,CP: phase 1 · normal
    k6->>App: 300 req/s, constant
    App->>CP: calls the dependency
    k6->>CP: PATCH: 10 slots, median 300 ms
    Note over k6,CP: phase 2 · degraded
    k6->>App: still 300 req/s
    k6->>CP: PATCH: 50 slots, median 40 ms
    Note over k6,CP: phase 3 · recovery
```

```bash
k6 run -e APP_URL=http://127.0.0.1:9000/api/orders -e MOCK_URL=http://127.0.0.1:8080 k6/degrade.js
```

With `-e MODE=timeline`, the script starts the [timeline](#%EF%B8%8F-timeline) in chokepoint's config instead of sending the changes itself. The example config's timeline matches the default 60 s phases.

`RATE` sets requests per second (default `300`) and `PHASE_S` sets seconds per phase (default `60`). The k6 summary reports each phase separately. Here is a 300 req/s run with 20 s phases, aimed at chokepoint itself:

| Phase | p50 | p99 | Failed | |
|---|---:|---:|---:|---|
| 🟢 normal | 42 ms | 265 ms | 0.96 % | the configured 1 % error rate |
| 🔴 degraded | 0.35 ms | 2.71 s | 89.6 % | most requests rejected at once: the queue is full |
| 🟡 recovery | 49 ms | 979 ms | 1.81 % | the backlog drains within seconds |

> [!IMPORTANT]
> Use a constant arrival rate, not a fixed number of looping users. With looping users, a slow dependency makes every user wait, so the offered load drops just when it matters. Your graphs then look calmer than production would be.

### What a worker does when the client gives up

By default, when a client disconnects (its timeout fired), chokepoint frees the slot at once. Most real servers do not notice: they finish the work, and the worker stays busy for nothing. Set `abandoned_requests: finish` to simulate that. It is what makes timeouts and retries expensive, and it is needed to see a retry storm as it happens in production. Requests whose client left are counted as `client_gone`.

[`examples/retry-storm`](examples/retry-storm/README.md) shows this end to end: a 10-second slowdown, and an app that retries three times at once keeps the dependency overloaded for almost 20 seconds after it recovered, while one jittered retry recovers in 1.5 seconds.

[![Retry storm: naive vs tuned retries](examples/retry-storm/retry-storm.svg)](examples/retry-storm/README.md)

**While chokepoint struggles, watch your app for:**

- 📊 p50 and p99 latency, throughput and error rate
- 🧵 HTTP client connection pool and thread pool usage
- 🔂 timeouts and retries, which can multiply load on a struggling dependency
- 🔌 whether the circuit breaker opens and closes when it should

> [!TIP]
> If your connection pool is smaller than chokepoint's `max_concurrency`, the bottleneck is your pool, not the dependency. chokepoint is a quick way to find that out.

### 🕳️ When the service does not recover

With all slots busy, chokepoint can carry about

```
throughput ≈ max_concurrency / (mean latency + extra_ms)
```

If that is below the incoming rate, the queue built up during an outage never drains, and the service stays slow after capacity comes back. Real systems do this too; it is called a **metastable failure**.

> [!WARNING]
> In our test, a last `load_curve` step of `extra_ms: 200` left the recovery phase stuck at p50 1.22 s and 37 % failures, even though capacity had been restored. Use it on purpose to test your app against that state. Otherwise, keep the formula above your test rate.

## 🧾 Request log

With `log_requests: true`, chokepoint prints one line per request when it ends:

```
2026-11-30T19:35:32.813Z POST /v1/payments route="POST /v1/payments" pod=- response=- outcome=rejected_route_queue_timeout status=503 queue_ms=- total_ms=301.4 fault=-
2026-11-30T19:35:36.290Z GET /v1/legacy route="GET /v1/legacy" pod=1 response=default outcome=ok status=- queue_ms=0.0 total_ms=47.6 fault=reset
```

`route` is the matched route, `pod` the pod that served it (with more than one), `response` the route's own response or the variant used (`responses[0]`, …), `outcome` the same names as the metrics, `queue_ms` the wait for a slot, `fault` a network fault. The time is when the request arrived. `-` means it did not apply: a reset sends no status, a rejected request got no pod. It costs some throughput, so keep it for debugging and demos.

With `log_format: json`, each line is a JSON object with the same fields, `null` where the text shows `-`, ready for `jq` or a log pipeline. Only the request log goes to stdout (other messages, such as the list of routes and admin endpoints printed at startup, go to stderr), so to keep it in a file, redirect stdout: `chokepoint config.yaml > requests.log`.

```json
{"time":"2026-11-30T19:35:36.290Z","method":"GET","target":"/v1/legacy","route":"GET /v1/legacy","pod":1,"response":"default","outcome":"ok","status":null,"queue_ms":0.0,"total_ms":47.6,"fault":"reset"}
```

**A guided tour.** [`examples/tour`](examples/tour) has a server config that uses every feature and a Python script (standard library only) that tries each one and prints every request and response:

```bash
./target/release/chokepoint examples/tour/config.yaml     # one terminal: the request log
python3 examples/tour/tour.py                              # another: the requests and responses
```

## 📈 Metrics

| Metric | Type | Meaning |
|---|---|---|
| `chokepoint_requests_total{outcome}` | counter | `ok` · `error_injected` · `hang_injected` · `rejected_queue_full` · `rejected_queue_timeout` · `rejected_rate_limit` · `rejected_route_queue_full` · `rejected_route_queue_timeout` · `rejected_route_rate_limit` · `not_found` · `client_gone` |
| `chokepoint_in_flight` | gauge | Requests holding a slot, over all pods |
| `chokepoint_queued` | gauge | Requests waiting for a slot, over all pods |
| `chokepoint_pod_in_flight{pod}`, `chokepoint_pod_queued{pod}`, `chokepoint_pod_requests_total{pod}`, `chokepoint_config_pods` | gauge, counter | Per pod, when there is more than one |
| `chokepoint_response_seconds` | histogram | Arrival to response, for requests that got a slot |
| `chokepoint_queue_wait_seconds` | histogram | Time spent waiting for a slot |
| `chokepoint_config_*` | gauge | Current limits, so config changes show up on your graphs |
| `chokepoint_route_requests_total{route,outcome}` | counter | Requests per route and outcome. `route` is the route's `name`, else `METHOD /path`, plus `when {...}` for a route with its own `when` |
| `chokepoint_route_responses_total{route,response}` | counter | Which response answered: `default` or `responses[<i>]`, the variant's position |
| `chokepoint_route_response_seconds{route}` | histogram | Arrival to response per route, for requests that got a slot |
| `chokepoint_route_queue_wait_seconds{route}` | histogram | Time spent waiting for a slot, per route |
| `chokepoint_route_in_flight{route}`, `chokepoint_route_queued{route}`, `chokepoint_route_config_max_concurrency{route}` | gauge | Slots and queue of each route with its own limits |
| `chokepoint_network_faults_total{kind}` | counter | `reset` · `truncated` · `throttled` |
| `chokepoint_timeline_running`, `chokepoint_timeline_applied_steps`, `chokepoint_timeline_skipped_steps` | gauge | Timeline progress, to mark steps on your graphs |

Per-route series appear once the route has had a request, and keep counting across config changes that keep the route. For requests per second, use `rate(chokepoint_route_requests_total[1m])`. To see short peaks, scrape often and use a short window, such as `[5s]` with the 1-second scrape in [`deploy/prometheus.yml`](deploy/prometheus.yml).

Put these next to your app's own metrics on one dashboard. That is where cause and effect become visible. [`deploy/prometheus.yml`](deploy/prometheus.yml) has a commented-out job for adding your app.

## ⚡ Performance

One process on an Apple M1 Pro, with the load generator on the same machine (so these are lower bounds):

| | |
|---|---|
| Throughput, simple route | 89,400 requests/s |
| With templates and variant conditions | 67,300 requests/s |
| Added latency, at 2,000 requests/s | 1 to 1.5 ms over the configured 50 ms (p50 51.1 ms, p99 51.4 ms) |
| Slow requests held at once | about 9,500 with a 1 s latency, about 45 KB each |

The dependencies chokepoint stands in for usually handle tens to hundreds of requests at once, so a single process is rarely the bottleneck. Method, caveats and commands: [`bench/`](bench/README.md).

## 💡 Tips

- Run chokepoint and the load generator on different machines from your app, so they do not compete for CPU.
- Use `127.0.0.1` rather than `localhost` with tools such as `ab`, which may resolve `localhost` to IPv6.
- `hang_rate` holds a slot for the whole `hang_ms`, so a few hangs can use up capacity quickly.

## 🧭 Limitations

- Network faults work at the HTTP level. Lower-level faults, such as packet loss or a slow TCP handshake, need a tool like [Toxiproxy](https://github.com/Shopify/toxiproxy) in front of chokepoint.
- State lives in memory, in one process. Several instances behind a load balancer each have their own capacity and config; to simulate several pods, use [`pods`](#-several-pods-behind-a-load-balancer) in one process instead.
- `chokepoint import` follows only local `$ref`s (`#/components/...`, `#/definitions/...`). A string `pattern` is not used to generate matching text; the value is a random string. `uniqueItems` is not enforced.
- The admin API has no authentication; it only refuses requests from web pages. Run chokepoint on a private network only; see [SECURITY.md](SECURITY.md).

## 🤝 Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md). Changes are listed in [CHANGELOG.md](CHANGELOG.md).

## 📄 License

[MIT](LICENSE)

<div align="center">
<br>
<sub>Built with 🦀 Rust, <a href="https://tokio.rs">Tokio</a> and <a href="https://github.com/tokio-rs/axum">axum</a>.</sub>
</div>
