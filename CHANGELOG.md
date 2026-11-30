# Changelog

All notable changes to this project are documented here.
The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and the project uses [Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added
- Response templates: path, query, header and JSON or form body fields with
  `{{ source | filter }}`, compiled at config load and escaped by default.
- Templated response header values.
- Response variants: conditional (`when` with eq, ne, gt, gte, lt, lte, in, not_in,
  contains, matches, exists) and weighted, inheriting from the route; `echo_headers`.
- Timeline: scheduled patches and resets, started with chokepoint or via
  `POST /__admin/timeline/start`; `k6/degrade.js` gains `MODE=timeline`.
- Network faults: connection reset, truncated bodies and throttled bodies.
- `chokepoint import spec.yaml`: generates a config from an OpenAPI 3 spec, with
  templates built from schemas, request echoing, and documented error responses as
  variants triggered by `X-Chokepoint-Response`. `make import`, `now.date` generator.
- `chokepoint import` reads Swagger 2.0 too, giving the same config as the equivalent
  OpenAPI 3 document; response `headers` become route headers; `exclusiveMinimum` and
  `exclusiveMaximum` in both forms, `multipleOf`, `maxItems`, `additionalProperties`,
  `int32`, `ipv6`, `binary` and `password` are handled.

### Fixed (import)
- A string schema with `maxLength: 0` crashed the importer.
- Per-route `capacity` and `rate_limit`, checked before the service-wide limits, with
  separate rejection counters, per-route gauges and state that survives config changes.
- Template generators with arguments: `random.int`, `random.float`, `random.bool`,
  `random.string`, `random.hex`, `random.digits`, `random.uuid`, `random.pick`, `seq`,
  `now.ms`, `now.s` and `now.iso` with an offset.
- Dockerfile, Docker Compose setup with Prometheus, Makefile and CI.
- Tests for the capacity model, rate limit, latency, metrics, config validation and the
  HTTP API (71 in total, about 96% line coverage), and a CI coverage job that fails under 90%.

### Fixed
- Response header values were never templated.

### Changed
- Code split by job: `service` (the simulated service), `admin` (admin API), `timeline`,
  `response` (compiled responses and variant selection) and `metrics` (enum-based counters).
- A request's template context is built once, so the body is parsed at most once.

### Fixed
- Two config changes at the same time (a timeline step and a PATCH, say) could each start
  from the old config, so one of them was silently lost. Changes are now applied one at a time.
- A timeline step that no longer applied was still reported as applied; it now shows as
  skipped, with the reason, and is counted in `chokepoint_timeline_skipped_steps`.

## [0.1.0] - 2026-11-30

### Added
- Capacity model: concurrency slots, bounded queue and queue timeout.
- Token-bucket rate limit.
- Latency distributions (`fixed`, `uniform`, `normal`, `lognormal`) and a load curve.
- Error and hang injection, globally and per route.
- Admin API for changing the config while a test runs.
- Prometheus metrics.
- k6 scenario that degrades the dependency mid-test and reports each phase.
