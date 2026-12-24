.PHONY: fmt clippy rules test self-check verify build install-hooks

fmt:
	cargo fmt --all -- --check

clippy:
	cargo clippy --workspace --all-targets -- -D warnings

rules:
	cargo test -p paw-harness

test:
	cargo test --workspace

self-check:
	cargo run --quiet --bin pawd -- --config config.example.toml --self-check

verify: fmt clippy rules test self-check

build:
	cargo build --workspace

install-hooks:
	git config core.hooksPath .githooks
	@echo "Git hooks enabled from .githooks/"
