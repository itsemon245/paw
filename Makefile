.PHONY: fmt clippy rules test self-check verify build install install-hooks

PREFIX ?= $(HOME)/.local/bin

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

TARGET_DIR := $(if $(CARGO_TARGET_DIR),$(CARGO_TARGET_DIR),target)

install:
	cargo build --release --bin paw --bin pawd --bin paw-node
	install -d -m 0755 "$(PREFIX)"
	install -m 0755 "$(TARGET_DIR)/release/paw" "$(PREFIX)/paw"
	install -m 0755 "$(TARGET_DIR)/release/pawd" "$(PREFIX)/pawd"
	install -m 0755 "$(TARGET_DIR)/release/paw-node" "$(PREFIX)/paw-node"
	@echo "Installed paw, pawd, and paw-node to $(PREFIX)"
	@case ":$$PATH:" in *":$(PREFIX):"*) ;; *) echo "Note: add $(PREFIX) to your PATH (e.g. export PATH=\"$(PREFIX):\$$PATH\")" ;; esac
	@echo "Next: paw init && paw start && paw doctor"

install-hooks:
	git config core.hooksPath .githooks
	@echo "Git hooks enabled from .githooks/"
