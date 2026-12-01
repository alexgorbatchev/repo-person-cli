set dotenv-load := false

# Default recipe: list available recipes
default:
    @just --list

# Prepare development dependencies
setup:
    rustup component add clippy rustfmt llvm-tools-preview
    command -v cargo-llvm-cov >/dev/null || cargo install --locked cargo-llvm-cov
    cargo fetch --locked

# Run CLI in human mode (default)
run *args:
    cargo run --locked -- {{ args }}

# Run CLI in agent-facing mode
run-ai *args:
    AGENT=1 cargo run --locked -- {{ args }}

# Run test suite
test *args:
    cargo test --locked --all-targets {{ args }}

# Build binary into bin/
build:
    cargo build --release --locked
    mkdir -p bin
    cp "${CARGO_TARGET_DIR:-target}/release/repo-person" bin/

# Install binary to Cargo's bin directory
install:
    cargo install --locked --path .

# Run strict Clippy
lint:
    cargo clippy --locked --all-targets -- -D warnings

# Alias for lint
vet: lint

# Format source code
fmt:
    cargo fmt

# Fail on unformatted files without rewriting them
fmt-check:
    cargo fmt -- --check

# Run tests and enforce line and function coverage
coverage:
    cargo llvm-cov --locked --all-targets --fail-under-lines 90 --fail-under-functions 90

# Run formatting, lints, tests and the coverage gate
check: fmt-check lint coverage

# Clean build outputs
clean:
    rm -rf bin dist
    cargo clean
