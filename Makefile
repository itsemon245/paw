.PHONY: fmt clippy test self-check verify build

fmt:
	cargo fmt --all -- --check

clippy:
	cargo clippy --workspace --all-targets -- -D warnings

test:
	cargo test --workspace

self-check:
	cargo run --quiet --bin pawd -- --config config.example.toml --self-check

verify: fmt clippy test self-check

build:
	cargo build --workspace
