# Contributing

Thanks for helping improve chokepoint.

## Development

```bash
make check    # format check, clippy and tests, the same as CI
make run      # start chokepoint with config.yaml
make load     # run the k6 degrade scenario against it (needs k6)
```

Coverage (CI fails below 90% of lines):

```bash
cargo install cargo-llvm-cov
rustup component add llvm-tools-preview
make coverage
```

Dependencies are checked against the RustSec advisory database in CI, on every change to
`Cargo.toml` or `Cargo.lock` and every week. To run it locally:

```bash
cargo install cargo-audit   # or: brew install cargo-audit
make audit
```

Adding a dependency: its license must be listed in `about.toml`, or the release stops.
Only permissive licenses are accepted. `make licenses` (needs `cargo-about`) shows the result.

Without `make`, the equivalents are:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## Guidelines

- Keep the request path cheap. chokepoint must never become the real bottleneck in a load test.
- Any new config field needs a default, validation in `Config::validate`, an entry in the
  README's configuration reference and, where it helps, a line in `config.yaml`.
- Anything that reads request data must stay safe: no evaluation, bounded work, and
  escaping by default. Add a test for each new way request data reaches a response.
- Add tests. Unit tests live next to the code; HTTP-level tests are in `src/tests.rs` and
  run on a paused Tokio clock, so simulated latency costs no time and timings are exact.
- Add an entry under `Unreleased` in `CHANGELOG.md`.

## Pull requests

Describe the change and how you tested it. For behaviour under load, include the
`ab` or k6 numbers before and after.
