.PHONY: all bench build build-macos check check-release ci clean clean-over dist-linux dist-macos docs-check docs-cli fmt fmt-check lint lint-md lint-rust test test-linux test-select update-golden

# Default target
all: check

help: ## Show this help
	@grep -E '^[a-zA-Z0-9_-]+:.*?## .*$$' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*?## "}; {printf "  %-20s %s\n", $$1, $$2}'

build:
	cargo build --locked

# Cross-compiles the workspace for macOS from Linux to verify build correctness, without running
# macOS tests. Needs a real macOS SDK (SDKROOT) because zaz-daemon depends on notify-rust, whose
# macOS backend compiles Objective-C against Cocoa/Foundation headers in its build.rs; zig alone
# doesn't bundle those. See the setup comment in cloudbuild.yaml for how to vendor one.
build-macos:
	@test -n "$(SDKROOT)" || (echo "SDKROOT must point to a macOS SDK; see the setup comment in cloudbuild.yaml" >&2 && exit 1)
	rustup target add aarch64-apple-darwin
	cargo install --locked cargo-zigbuild@0.23.0
	CARGO_ZIGBUILD_ZIG_PATH=$(CURDIR)/bin/zig cargo zigbuild --target aarch64-apple-darwin --locked

# Directory where release binaries are staged for upload. Cloud Build checks the
# repo out at /workspace, so the release step overrides this to /workspace/dist.
DIST_DIR ?= dist

# Builds the optimized Linux binary and stages it under DIST_DIR with a triple-suffixed name.
dist-linux:
	cargo build --release --locked --bin zaz
	mkdir -p $(DIST_DIR)
	cp target/release/zaz $(DIST_DIR)/zaz-x86_64-unknown-linux-gnu

# Cross-compiles the optimized macOS binary via zigbuild and stages it. Needs SDKROOT, like
# build-macos; see that target and the setup comment in cloudbuild.yaml.
dist-macos:
	@test -n "$(SDKROOT)" || (echo "SDKROOT must point to a macOS SDK; see the setup comment in cloudbuild.yaml" >&2 && exit 1)
	rustup target add aarch64-apple-darwin
	cargo install --locked cargo-zigbuild@0.23.0
	CARGO_ZIGBUILD_ZIG_PATH=$(CURDIR)/bin/zig cargo zigbuild --release --target aarch64-apple-darwin --locked --bin zaz
	mkdir -p $(DIST_DIR)
	cp target/aarch64-apple-darwin/release/zaz $(DIST_DIR)/zaz-aarch64-apple-darwin

release:
	cargo build --release

# The release tag to check, and the commit it will go on.
TAG ?=
COMMIT ?= HEAD

check-release: ## Check a commit's version before tagging it, e.g. make check-release TAG=v2026.12.3 COMMIT=upstream/main
	bin/check-release.sh "$(TAG)" "$(COMMIT)"

install:
	cargo install --locked --path .

test:
	cargo test --workspace --locked

lint: lint-rust lint-md

lint-rust:
	cargo clippy --workspace --all-targets --all-features --locked -- -D warnings

lint-md:
	bin/rumdl check .

fmt:
	cargo fmt
	bin/rumdl check --fix .

fmt-check:
	cargo fmt --check
	bin/rumdl check .

ci: fmt-check lint build test docs-check

# Space-separated test-name filters for test-select. Empty runs every test.
TESTS ?=

test-select: ## Run a subset of tests by name, e.g. make test-select TESTS='host::tests'
	cargo test --workspace --locked -- $(TESTS)

# Needs Docker. The build output is deleted with the container; see bin/test-linux.sh.
test-linux: ## Run the tests on Linux in a container, e.g. make test-linux TESTS='watcher::tests'
	bin/test-linux.sh "$(TESTS)"

# Rewrites the `zaz status` golden files from the renderer. Review the diff before committing it.
# Deliberately kept out of the `ci` gate, which only compares.
update-golden: ## Rewrite the status golden files, then review them
	UPDATE_GOLDEN=1 cargo test --locked -p zaz --bin zaz status_view::

# Runs the Criterion benchmark harness. Deliberately kept out of the `ci` gate:
# benchmarks are non-gating and run on a manual or scheduled trigger only. See
# cloudbuild.bench.yaml for the policy and how results are tracked over time.
bench:
	cargo bench --workspace --locked

docs-cli:
	cargo run --quiet -p xtask -- docs-cli --write

docs-check:
	cargo run --quiet --locked -p xtask -- docs-cli

clean:
	cargo clean

# Cargo's output directory. Point it at a worktree's target/ to check that one instead.
CARGO_TARGET_DIR ?= target

# Limits for clean-over: files in the target directory, and whole GB on disk.
MAX_FILES ?= 200000
MAX_GB ?= 15

clean-over: ## Run cargo clean if the build cache is over its limits, e.g. make clean-over MAX_GB=10
	bin/clean-over.sh "$(CARGO_TARGET_DIR)" "$(MAX_FILES)" "$(MAX_GB)"

watch:
	cargo watch -x check -x test

deps:
	rustup component add clippy rustfmt

run-debug-daemon: build
	./target/debug/zaz --debug run-daemon

run-debug-tui: build
	./target/debug/zaz
