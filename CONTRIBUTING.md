# Contributing

Thanks for helping improve chokepoint.

## Development

```bash
make check    # format check, clippy and tests, the same as CI
make run      # start chokepoint with config.yaml
make load     # run the k6 degrade scenario against it (needs k6)
```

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
- Add an entry under `Unreleased` in `CHANGELOG.md`.

## Pull requests

Describe the change and how you tested it. For behaviour under load, include the
`ab` or k6 numbers before and after.
