# lagoon-slack: build, test and install (needs Rust and cmake).
PREFIX ?= $(HOME)/.local
# Where cargo puts what it builds: ./target, unless CARGO_TARGET_DIR says otherwise.
BIN := $(or $(CARGO_TARGET_DIR),target)/release/lagoon-slack

.PHONY: build test check install clean

build:
	cargo build --release --locked

test:
	cargo test --locked

check:
	cargo fmt --check
	cargo clippy --all-targets --locked -- -D warnings
	cargo test --locked

install: build
	mkdir -p $(PREFIX)/bin
	cp $(BIN) $(PREFIX)/bin/lagoon-slack.new
	mv $(PREFIX)/bin/lagoon-slack.new $(PREFIX)/bin/lagoon-slack
	@echo "Installed $(PREFIX)/bin/lagoon-slack"

clean:
	cargo clean
