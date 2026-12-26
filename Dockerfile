FROM rust:1.83-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /app

COPY Cargo.toml ./
RUN mkdir src && echo "fn main() {}" > src/main.rs && cargo build --release && rm -rf src

COPY src ./src
RUN touch src/main.rs && cargo build --release

FROM scratch
COPY --from=builder /app/target/release/relay-entry-rs /relay-entry-rs
EXPOSE 3000
ENTRYPOINT ["/relay-entry-rs"]
