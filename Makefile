# Shortcuts for building, testing and packaging Controller.
#
# Run `make` or `make help` to list the targets.

APP_ID    := io.github.natlec.c1-controller
MANIFEST  := $(APP_ID).yml
BUILD_DIR := build-dir

.DEFAULT_GOAL := help

.PHONY: help
help: ## List targets
	@awk 'BEGIN { FS = ":.*## " } /^##@/ { printf "\n%s\n", substr($$0, 5) } /^[a-z-]+:.*## / { printf "  %-16s %s\n", $$1, $$2 }' $(MAKEFILE_LIST)

##@ Develop

.PHONY: build
build: ## Build optimized binary
	cargo build --release

.PHONY: run
run: ## Run Controller with a plugged-in Opal C1 camera
	cargo run --release

.PHONY: demo
demo: ## Run Controller with a virtual demo camera
	C1_CONTROL_DEMO=1 cargo run --release

.PHONY: fmt
fmt: ## Format source code
	cargo fmt

.PHONY: clean
clean: ## Remove build output
	cargo clean
	rm -rf $(BUILD_DIR) .flatpak-builder

# Cargo.toml, Cargo.lock and the metainfo file all carry the version. CI
# builds with --locked and the release job reads the metainfo file, so they
# have to change together. The metainfo file's screenshot links point at the
# release's tag, which CI creates when the bump reaches main.
.PHONY: bump
bump: ## Set version everywhere: make bump VERSION=1.2.3
	@echo "$(VERSION)" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$$' || { echo "Give a version: make bump VERSION=1.2.3"; exit 1; }
	sed -i '0,/^version = ".*"/s//version = "$(VERSION)"/' Cargo.toml
	cargo update --package c1-controller
	sed -i 's|<release version="[^"]*" date="[^"]*"/>|<release version="$(VERSION)" date="'"$$(date +%F)"'"/>|' data/$(APP_ID).metainfo.xml
	sed -i 's|\(raw\.githubusercontent\.com/[^/]*/[^/]*/\)v[0-9.]*/|\1v$(VERSION)/|g' data/$(APP_ID).metainfo.xml
	@echo "Version is now $(VERSION). Run 'make check', then commit Cargo.toml, Cargo.lock and the metainfo file."

##@ Check

.PHONY: check
check: fmt-check lint test doc ## Run every check below

.PHONY: fmt-check
fmt-check: ## Check formatting
	cargo fmt --check

.PHONY: lint
lint: ## Run clippy and tests
	cargo clippy --locked --all-targets -- -D warnings

.PHONY: test
test: ## Run tests that don't need a camera
	cargo test --locked

.PHONY: doc
doc: ## Build internal documentation, failing on warnings
	RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --document-private-items

.PHONY: audit
audit: ## Check dependencies for known vulnerabilities (needs cargo-audit)
	cargo audit

##@ Test with plugged-in Opal C1

# Hardware tests share one camera, hence only run one at a time
.PHONY: test-camera
test-camera: ## Run one hardware test: make test-camera TEST=through_the_window
	@test -n "$(TEST)" || { echo "Name a test: make test-camera TEST=through_the_window"; echo "Tests are listed in src/opal/tests.rs and src/camera/c1/tests.rs."; exit 1; }
	cargo test -- --ignored --nocapture --test-threads=1 $(TEST)

ROUNDS := 20

.PHONY: soak
soak: ## Load firmware and stream repeatedly: make soak ROUNDS=20
	C1_SOAK_ROUNDS=$(ROUNDS) cargo test -- --ignored --nocapture soak

.PHONY: mend
mend: ## Recover camera when factory firmware keeps restarting
	cargo test -- --ignored --nocapture mend_the_camera

##@ Flatpak (on host, not in DevContainer)

.PHONY: udev
udev: ## Install udev rule that gives access to the Opal C1 (asks for sudo)
	sh udev/install.sh

.PHONY: flatpak-setup
flatpak-setup: ## Add Flathub as remote for this user
	flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo

.PHONY: flatpak
flatpak: flatpak-setup ## Build Flatpak and install for this user
	flatpak-builder --user --install --force-clean --install-deps-from=flathub $(BUILD_DIR) $(MANIFEST)

.PHONY: flatpak-run
flatpak-run: ## Run installed Flatpak
	flatpak run $(APP_ID)
