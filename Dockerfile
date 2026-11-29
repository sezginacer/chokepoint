# syntax=docker/dockerfile:1

# ---- build ----
FROM rust:1-slim-bookworm AS build
WORKDIR /src

# Build dependencies first, so source changes do not rebuild them.
COPY Cargo.toml Cargo.lock ./
RUN mkdir src && echo 'fn main() {}' > src/main.rs \
    && cargo build --release --locked \
    && rm -rf src

COPY src ./src
# touch: the copied sources can be older than the placeholder build, and cargo
# would then keep the empty binary.
RUN touch src/main.rs && cargo build --release --locked

# ---- run ----
FROM gcr.io/distroless/cc-debian12:nonroot
COPY --from=build /src/target/release/chokepoint /usr/local/bin/chokepoint
COPY config.yaml /etc/chokepoint/config.yaml
EXPOSE 8080
USER nonroot
ENTRYPOINT ["/usr/local/bin/chokepoint"]
CMD ["/etc/chokepoint/config.yaml"]
