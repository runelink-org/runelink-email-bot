.PHONY: fmt lint build test verify

# Ensure commands work even when rustup has no default toolchain set.
TOOLCHAIN ?= stable
CARGO ?= cargo

fmt:
	$(CARGO) +$(TOOLCHAIN) fmt

lint:
	$(CARGO) +$(TOOLCHAIN) clippy --all-targets -- -D warnings

build:
	$(CARGO) +$(TOOLCHAIN) build

test:
	$(CARGO) +$(TOOLCHAIN) test $(TEST_ARGS)

verify: fmt lint build test
