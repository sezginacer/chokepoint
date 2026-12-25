# Changelog

All notable changes to this project are documented here.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the project uses [Semantic Versioning](https://semver.org/). Before 1.0, a minor
version may change the config format; such changes are listed here.

## [Unreleased]

### Added
- `chokepoint check <config.yaml>` validates a config file (including `body_file` and
  `timeline` steps) without starting the server.
- Per-route queue wait histogram: `chokepoint_route_queue_wait_seconds{route}`.
- Startup and `check` warn when an earlier route without `when` shadows a later route so it
  can never match.

### Changed
- Requests without `seed` or `random_key` no longer initialize a per-request `StdRng` behind
  a mutex; they draw straight from `rand::rng()`.
- Template quoted literals (`default:`, `random.pick`, `capture:`) now support escaped
  quotes (`\'` / `\"`) and `\\`, while leaving other backslash escapes such as `\d` intact.

## [0.4.7] - 2026-12-23

### Changed
- tokio 1.54.2 (from 1.54.1) and rand 0.10.5 (from 0.10.4), both bug-fix releases. Values
  drawn with `seed` and `random_key` stay the same.

## [0.4.6] - 2026-12-11

### Changed
- Rate limits no longer take a lock. The service-wide and per-route limits were a token
  bucket behind a mutex that every request locked, rejected ones included. They are now
  GCRA on one atomic value, with the same rps and burst behaviour.

## [0.4.5] - 2026-12-11

### Changed
- A 404 for a request that matched a route's method and path but not its `when` now says
  so, instead of "no route configured for this path".
- README: benchmark numbers measured again with 0.4.4; how to OR across different values,
  and how unmatched requests are answered.

## [0.4.4] - 2026-12-11

### Changed
- Faster under load. Counting which response answered used a per-route lock and allocated
  a string on every request; it now uses one atomic counter per response. Requests with no
  delay no longer register a zero-length timer. Accepted connections set `TCP_NODELAY`, so
  small responses are not held back by Nagle's algorithm (this mattered most for pipelined
  clients).
- The startup route list shows a route's `when` in parentheses:
  `/soap  (header.soapaction = Register)`.

### Fixed
- A route on `/metrics` or under `/__admin/` is refused. The admin API answers those paths
  first, so such a route was accepted but never matched. `chokepoint import` skips them.

## [0.4.3] - 2026-12-11

### Changed
- The route list printed at startup shows each route's `when` again, in a short readable form
  (`when header.soapaction = Register`), so routes that share a path can be told apart.

## [0.4.2] - 2026-12-09

### Added
- At startup, chokepoint lists on stderr its routes (method, path and `name`, in the order
  they are matched) and, under a separate heading, the admin endpoints.

### Changed
- serde 1.0.230 replaces the yanked 1.0.229.

## [0.4.1] - 2026-12-08

### Added
- `-v`/`--version` prints the version. `--host` and `-p`/`--port` replace the host and the port
  of the config's `listen`. Before, `--version` was read as a config file name. Unknown options
  are now an error.
- A route can have a `name`. Metrics, stats and the request log show it instead of
  `METHOD /path when {...}`, which is long and escaped in Prometheus labels.
- Homebrew: `brew install sezginacer/tap/chokepoint` (macOS and Linux), starting with 0.4.0.
  The release workflow updates the formula in the tap for each new version.

## [0.4.0] - 2026-12-08

### Added
- A route can have its own `when`, so several routes can share a path, for example one per
  SOAP action or JSON-RPC method. Each gets its own rate limit, capacity, errors, network
  faults and weighted variants. A route's identity (for carried-over counters, the request
  log and metrics) now includes its `when`.
- Per-route metrics: `chokepoint_route_requests_total{route,outcome}`,
  `chokepoint_route_responses_total{route,response}` (which variant answered) and the
  `chokepoint_route_response_seconds{route}` histogram. `/__admin/stats` lists every route
  with the same counts; before, it listed only routes with their own limits.
- `body_file` on a route or variant: the body comes from a file, relative to the config
  file, and is a template like `body`. Useful for WSDLs and other large or static bodies.
  Only config files may use it; the admin API refuses it, so it cannot be used to read
  files on the host.
- `log_format: json` writes the request log as one JSON object per line.
- Template filter `capture:'<regex>'` takes the first group of a regex match, so values can
  be read from XML and other non-JSON bodies, e.g. a SOAP request's id.
- Repeatable randomness. A route's `random_key` (a template such as `'{{body.orderId}}'`)
  gives requests with the same key the same variant, latency, faults and generated values,
  for idempotency tests. A global `seed` fixes those draws across runs, and without a
  `random_key` repeats a run sent one request at a time.

### Changed
- Startup, config-change and timeline messages go to stderr, so stdout carries only the
  request log and can be redirected to a file as it is.

### Fixed
- A config changed at runtime (`PUT`, `PATCH`, reload, timeline) keeps the address
  chokepoint is listening on. Before, `PUT` with a different `listen` was accepted and shown
  by `GET /__admin/config`, although the port never changed.

## [0.3.3] - 2026-12-07

### Security
- serde_json 1.0.157 (from 1.0.154) fixes RUSTSEC-2026-0649 and RUSTSEC-2026-0650. The
  second can overflow the stack when parsing untrusted JSON, and chokepoint parses request
  bodies with it.
- pin-project-lite 0.2.19 replaces the yanked 0.2.18.

## [0.3.2] - 2026-12-01

### Security
- The admin API (`/__admin/*`, `/metrics`) refuses requests from web pages: a request with
  an `Origin` header, or a `Sec-Fetch-Site` other than `none`, gets `403`. A page open in
  the browser of someone who can reach chokepoint could otherwise reload the config or
  start the timeline with a cross-site form, or read and change the config through DNS
  rebinding. curl, scripts and Prometheus are not affected.

## [0.3.1] - 2026-11-30

### Fixed
- The request log showed `response=default` even when a variant answered; it now names
  the variant (`responses[0]`, …).

### Changed
- macOS release binaries are cross-compiled on Linux with `cargo-zigbuild`, so releases no
  longer wait for a hosted macOS runner.
- README: the table of contents links the request log and performance sections, the
  feature cards mention the request log and per-pod metrics, and the quick start points
  to the tour.

## [0.3.0] - 2026-11-30

### Added
- `log_requests: true`: one line per request with route, pod, response or variant, outcome,
  status, queue wait, total time and network fault.
- `examples/tour`: a server config using every feature and a script that tries each one.

## [0.2.0] - 2026-11-30

### Added
- `pods`: the service as several pods behind a `round_robin`, `random` or
  `least_connections` balancer, each with its own slots and queue (`capacity` then applies
  per pod); per-pod overrides for latency, errors, network faults and capacity; per-pod
  metrics. With one pod, the default, nothing changes.
- `abandoned_requests: finish` keeps a request's work and slot after its client
  disconnects, as most real servers do. Such requests are counted as `client_gone`.
- `examples/retry-storm`: a slowdown with naive and tuned retries, with charts.
- Benchmarks in `bench/` and a Performance section in the README.
- A comparison with WireMock, Toxiproxy and Mountebank in the README.

## [0.1.1] - 2026-11-30

### Changed
- YAML is read and written with `yaml_serde`, the maintained successor of the deprecated
  `serde_yaml`. This also drops `unsafe-libyaml`, flagged as unmaintained (RUSTSEC-2024-0449).

### Added
- Dependency audit against the RustSec advisory database in CI, on dependency changes and
  weekly; `make audit`.
- Release archives include `THIRD_PARTY_LICENSES.txt` with the licenses of every crate in
  the binary. `about.toml` lists the accepted licenses; any other license stops the release.
  `make licenses`.

## [0.1.0] - 2026-11-30

The first release.

### Capacity and limits
- Concurrency slots, a bounded queue and a queue timeout, so latency rises on its own
  once the load passes capacity.
- Token-bucket rate limit with burst and `Retry-After`.
- Per-route `capacity` and `rate_limit`, checked before the service-wide ones, with route
  state that survives config changes.

### Latency and faults
- Latency distributions: `fixed`, `uniform`, `normal` and `lognormal`, plus a load curve
  that adds latency as in-flight requests grow.
- Error and hang injection, globally and per route.
- Network faults: connection reset, truncated bodies and throttled bodies.

### Responses
- Templates in bodies and header values: path, query, header and JSON or form body
  fields with `{{ source | filter }}`, compiled when the config loads and escaped by default.
- Generators with arguments: `random.int`, `random.float`, `random.bool`,
  `random.string`, `random.hex`, `random.digits`, `random.uuid`, `random.pick`, `seq`,
  and `now.ms`, `now.s`, `now.iso`, `now.date` with an offset.
- Response variants, chosen by conditions on the request (`eq`, `ne`, `gt`, `gte`, `lt`,
  `lte`, `in`, `not_in`, `contains`, `matches`, `exists`) or by weight; `echo_headers`.

### Changing behaviour during a test
- Admin API: patch, replace or reload the config while a test runs; changes are applied
  one at a time and checked before they take effect.
- Timeline: scheduled patches and resets, started with chokepoint or with
  `POST /__admin/timeline/start`; skipped steps are reported with the reason.

### OpenAPI import
- `chokepoint import spec.yaml` writes a config from an OpenAPI 3.0, 3.1 or Swagger 2.0
  document: routes, schema-based bodies, response headers, request echoing, and every
  documented error as a variant sent on `X-Chokepoint-Response: <status>`.

### Observability and tooling
- Prometheus metrics for outcomes, network faults, slots, queues, latency, limits,
  per-route state and timeline progress; `/__admin/stats`.
- k6 scenario that degrades the dependency mid-test and reports each phase separately.
- Dockerfile, Docker Compose setup with Prometheus, Makefile, CI with a coverage gate,
  and release binaries for Linux (static) and macOS.

[Unreleased]: https://github.com/sezginacer/chokepoint/compare/v0.4.7...HEAD
[0.4.7]: https://github.com/sezginacer/chokepoint/compare/v0.4.6...v0.4.7
[0.4.6]: https://github.com/sezginacer/chokepoint/compare/v0.4.5...v0.4.6
[0.4.5]: https://github.com/sezginacer/chokepoint/compare/v0.4.4...v0.4.5
[0.4.4]: https://github.com/sezginacer/chokepoint/compare/v0.4.3...v0.4.4
[0.4.3]: https://github.com/sezginacer/chokepoint/compare/v0.4.2...v0.4.3
[0.4.2]: https://github.com/sezginacer/chokepoint/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/sezginacer/chokepoint/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/sezginacer/chokepoint/compare/v0.3.3...v0.4.0
[0.3.3]: https://github.com/sezginacer/chokepoint/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/sezginacer/chokepoint/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/sezginacer/chokepoint/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/sezginacer/chokepoint/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/sezginacer/chokepoint/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/sezginacer/chokepoint/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/sezginacer/chokepoint/releases/tag/v0.1.0
