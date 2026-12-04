development_data_dir = $$HOME/Library/Application Support/acp-local-ide/
CARGO_TARGET_DIR ?= target
MACOS_CANDIDATE_DIR ?= $(CARGO_TARGET_DIR)/macos-candidate
CARGO_ABOUT ?= cargo-about

.PHONY: help run dev build generate-user export-ca macos-candidate check lint fmt fmt-check test test-rust test-js test-python verify

help:
	@printf '%s\n' \
		'make run            Start the macOS app from source' \
		'make dev            Start the development preview in the terminal' \
		'make build          Build the macOS app in release mode' \
		'make macos-candidate  Build and verify an unsigned macOS candidate ZIP' \
		'make generate-user  Set the development login for admin' \
		'make export-ca      Write the development CA certificate to stdout' \
		'make check          Check Rust, JavaScript and Python' \
		'make lint           Run Clippy, Biome and Ruff' \
		'make fmt            Format Rust, JavaScript and Python' \
		'make fmt-check      Check formatting' \
		'make test           Run Rust, JavaScript and Python tests' \
		'make test-rust      Run only Rust tests' \
		'make test-js        Run only JavaScript tests' \
		'make test-python    Run only Python tests' \
		'make verify         Run checks, lint, formatting checks and tests'

run:
	@cargo run --locked --release --bin acp-local-ide-preview-app -- --data-dir "$(development_data_dir)"

dev:
	@cargo run --locked --bin acp-local-ide-dev -- --experimental --data-dir "$(development_data_dir)"

build:
	cargo build --locked --release --bin acp-local-ide-preview-app

macos-candidate:
	cargo build --locked --release --bin acp-local-ide-app --target-dir "$(CARGO_TARGET_DIR)"
	mkdir -p "$(MACOS_CANDIDATE_DIR)"
	uv run --locked --no-dev python scripts/build_macos_candidate.py \
		--binary "$(CARGO_TARGET_DIR)/release/acp-local-ide-app" \
		--cargo-about "$(CARGO_ABOUT)" \
		--output "$(MACOS_CANDIDATE_DIR)/ACP Local IDE.app"
	uv run --locked --no-dev python scripts/package_macos_candidate.py \
		--bundle "$(MACOS_CANDIDATE_DIR)/ACP Local IDE.app" \
		--cargo-about "$(CARGO_ABOUT)" \
		--output "$(MACOS_CANDIDATE_DIR)/acp-local-ide-macos-unsigned.zip"
	/usr/bin/unzip -tq "$(MACOS_CANDIDATE_DIR)/acp-local-ide-macos-unsigned.zip"

generate-user:
	@cargo run --locked --quiet --bin acp-local-ide -- auth --id admin --data-dir "$(development_data_dir)"

export-ca:
	@cargo run --locked --quiet --bin acp-local-ide -- tls export-ca --data-dir "$(development_data_dir)"

check:
	cargo check --locked --all-targets
	pnpm run check
	uv run --locked ty check

lint:
	cargo clippy --locked --all-targets -- -D warnings
	pnpm run lint
	uv run --locked ruff check scripts test

fmt:
	cargo fmt --all
	pnpm run format
	uv run --locked ruff format scripts test

fmt-check:
	cargo fmt --all --check
	pnpm run format:check
	uv run --locked ruff format --check scripts test

test: test-rust test-js test-python

test-rust:
	cargo test --locked --all-targets

test-js:
	pnpm test

test-python:
	uv run --locked python -m unittest discover -s test -p 'test_*.py'

verify: check lint fmt-check test
