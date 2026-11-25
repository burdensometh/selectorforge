FROM rust:1.89.0-bookworm AS build
WORKDIR /workspace/selectorforge
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN cargo build --locked --offline --release

FROM build AS test
COPY tests tests
COPY fixtures fixtures
COPY scripts scripts
CMD ["sh", "-ec", "cargo test --locked --offline && sh scripts/smoke.sh target/release/selectorforge"]

FROM python:3.12.12-slim-bookworm AS runner
WORKDIR /work
COPY --from=build /workspace/selectorforge/target/release/selectorforge /usr/local/bin/selectorforge
COPY fixtures fixtures
COPY scripts scripts
ENTRYPOINT ["/usr/local/bin/selectorforge"]
