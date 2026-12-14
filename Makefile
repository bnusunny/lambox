# Developer entry points. CI runs these same targets (.github/workflows/ci.yml), so a
# target passing here means the matching CI job passes.
#
#   make pr          everything main's required CI checks run
#   make coverage    the 94% line-coverage gate (make -k coverage reports all three)
#   make help        every target

PYTHON ?= python3
# Extra pip requirements for the Python SDK's venv, for example the floor versions CI tests.
PY_PINS ?=
COVERAGE_MIN ?= 94
# Crates that never ship: their tests run, but their lines do not count.
RUST_COVERAGE_IGNORE := (crates/lambox-probe|crates/lambox-testkit|xtask)/

PY_VENV := sdks/python/.venv
PROBE_VENV := tools/probe-driver/.venv

.DEFAULT_GOAL := help
.PHONY: help pr check versions fmt lint test generated lambox-init python node probe \
	coverage coverage-rust coverage-python coverage-node docs

help: ## List the targets
	@awk 'BEGIN {FS = ":.*## "} /^[a-z-]+:.*## / {printf "  %-16s %s\n", $$1, $$2}' $(MAKEFILE_LIST)

pr: check python node probe ## Everything main's required CI checks run

check: fmt lint test generated versions ## Format, lints, workspace tests, generated files and versions

fmt: ## cargo fmt, checking only
	cargo fmt --all --check

lint: ## clippy, with warnings as errors
	cargo clippy --workspace --all-targets -- -D warnings

test: ## The Rust workspace's tests
	cargo test --workspace

generated: ## Fail when a generated file differs from its source
	cargo xtask schema --check
	cargo xtask types --check
	$(PYTHON) docs/book/cli_reference.py --check
	$(PYTHON) docs/book/agent_files.py --check

versions: ## Fail when an SDK version differs from the workspace version (tools/versions.py --write syncs them)
	$(PYTHON) tools/versions.py

# The SDK tests run against a real lambox-init.
lambox-init:
	cargo build -p lambox-init

$(PY_VENV)/.installed: sdks/python/pyproject.toml
	$(PYTHON) -m venv $(PY_VENV)
	$(PY_VENV)/bin/pip install -q -e 'sdks/python[test]' $(PY_PINS)
	@touch $@

python: lambox-init $(PY_VENV)/.installed ## The Python SDK's tests
	cd sdks/python && .venv/bin/python -m pytest -q -W error::DeprecationWarning

node: lambox-init ## The Node.js SDK's tests
	cd sdks/node && npm ci && npm test

$(PROBE_VENV)/.installed: tools/probe-driver/pyproject.toml
	$(PYTHON) -m venv $(PROBE_VENV)
	$(PROBE_VENV)/bin/pip install -q -e 'tools/probe-driver[test]'
	@touch $@

probe: $(PROBE_VENV)/.installed ## The probe driver's tests, against lambox-probe
	cargo build -p lambox-probe
	cd tools/probe-driver && .venv/bin/python -m pytest -q

coverage: coverage-rust coverage-python coverage-node ## Line coverage of each part; fails under COVERAGE_MIN (94%)

coverage-rust: ## Rust workspace coverage (needs cargo-llvm-cov and llvm-tools-preview)
	cargo llvm-cov --workspace --summary-only \
		--ignore-filename-regex '$(RUST_COVERAGE_IGNORE)' --fail-under-lines $(COVERAGE_MIN)

coverage-python: lambox-init $(PY_VENV)/.installed ## Python SDK coverage
	cd sdks/python && .venv/bin/python -m pytest -q --cov=lambox \
		--cov-report=term-missing --cov-fail-under=$(COVERAGE_MIN)

coverage-node: lambox-init ## Node.js SDK coverage
	cd sdks/node && npm ci && npx tsc -p . && node --test --test-concurrency=1 \
		--experimental-test-coverage --test-coverage-include='dist/src/**' \
		--test-coverage-lines=$(COVERAGE_MIN) 'dist/test/*.test.js'

docs: ## Build the documentation site (needs mdbook 0.5.4)
	mdbook build docs/book
