FROM rust:1.88-alpine AS builder
RUN apk add --no-cache musl-dev
WORKDIR /app

COPY Cargo.toml Cargo.lock ./
COPY gui/Cargo.toml ./gui/Cargo.toml
RUN mkdir -p src gui/src \
    && echo "fn main() {}" > src/main.rs \
    && echo "fn main() {}" > gui/src/main.rs \
    && cargo build --release --locked -p relay-entry-rs \
    && rm -rf src gui/src

COPY src ./src
RUN mkdir -p gui/src && echo "fn main() {}" > gui/src/main.rs \
    && touch src/main.rs \
    && cargo build --release --locked -p relay-entry-rs

FROM scratch
COPY --from=builder /app/target/release/relay-entry-rs /relay-entry-rs
EXPOSE 3000 10808 10809
ENTRYPOINT ["/relay-entry-rs"]
