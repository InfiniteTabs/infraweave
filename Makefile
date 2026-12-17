.PHONY: install uninstall integration-tests wasm-check wasm-ui wasm-smoke vscode vscode-install build-images python-sdk-integration-test telemetry-integration-test # Always run, disregard if files have been updated or not

# Where `make install` puts the CLI; PREFIX=/usr/local/bin installs machine-wide.
PREFIX ?= $(HOME)/.local/bin

# The cargo binary is `cli`; it is installed as `infraweave`, the command the VS Code
# extension looks for.
install:
	@echo "Building the CLI (release)..."
	cargo build --release -p cli
	@mkdir -p "$(PREFIX)"
	@if [ -e "$(PREFIX)/infraweave" ]; then \
		echo "Replacing the existing $$("$(PREFIX)/infraweave" --version 2>/dev/null || echo 'binary') at $(PREFIX)/infraweave"; \
	fi
	@install -m 0755 target/release/cli "$(PREFIX)/infraweave"
	@echo ""
	@echo "Installed $$("$(PREFIX)/infraweave" --version) to $(PREFIX)/infraweave"
	@if [ -f "$(FRONTEND)/vscode/infraweave.vsix" ]; then \
		echo "The VS Code extension is embedded: run 'infraweave vscode install'."; \
	else \
		echo "No VS Code extension is embedded; run 'make vscode' first if you want one."; \
	fi
	@found=$$(command -v infraweave 2>/dev/null || true); \
	if [ -z "$$found" ]; then \
		echo ""; \
		echo "$(PREFIX) is not on your PATH yet. Add it, then start a new shell:"; \
		echo "  echo 'export PATH=\"$(PREFIX):\$$PATH\"' >> ~/.zshrc"; \
	elif [ "$$found" != "$(PREFIX)/infraweave" ]; then \
		echo ""; \
		echo "Careful: the infraweave on your PATH is $$found, which is not the one"; \
		echo "just installed. Either remove it, or put $(PREFIX) earlier on PATH."; \
	else \
		echo "'infraweave' now runs what you just built."; \
	fi

uninstall:
	@rm -f "$(PREFIX)/infraweave"
	@echo "Removed $(PREFIX)/infraweave"

generate-cli-docs:
	@echo "Generating CLI documentation..."
	@PROVIDER=none cargo run --bin cli --quiet -- generate-docs > docs/cli-reference.md
	@echo "CLI documentation generated at docs/cli-reference.md"

build-operator:
	./build_image.sh operator linux/arm64

build-check:
	@echo "Building with warnings as errors..."
	RUSTFLAGS="-D warnings" cargo build --all-targets

deny:
	cargo deny check

unit-tests: build-check
	cargo test --workspace --exclude integration-tests

# The web UI runs stack-compose as WebAssembly. This guards that guarantee:
# adding an I/O, async-runtime or cloud-SDK dependency to the crate breaks it,
# and no other check would catch it.
wasm-check:
	@echo "Checking stack-compose still builds for wasm32..."
	rustup target add wasm32-unknown-unknown
	cargo build -p stack-compose --target wasm32-unknown-unknown

# Browser bundle for the web UI. Output lands in stack-compose-wasm/pkg/ as an
# ES module; import it with `import init, { parseStack, composeStack } from ...`.
wasm-ui:
	@echo "Building stack-compose-wasm for the browser..."
	wasm-pack build stack-compose-wasm --target web --out-dir pkg --release --scope infraweave

# Proves the bindings work from a real JS runtime, end to end: parse a stack,
# feed in an API-shaped catalog response, get OpenTofu back.
wasm-smoke:
	@echo "Running stack-compose-wasm smoke test..."
	wasm-pack build stack-compose-wasm --target nodejs --out-dir pkg-node --dev
	node stack-compose-wasm/tests/smoke.cjs
	node stack-compose-wasm/tests/claims.cjs

# The VS Code extension, built from the frontend repository and embedded in the CLI.
FRONTEND ?= ../infraweave-frontend

vscode: wasm-ui
	@echo "Packaging the VS Code extension..."
	cd $(FRONTEND) && npm run package:vscode
	@echo "Building the CLI with the extension embedded..."
	INFRAWEAVE_VSIX=$(abspath $(FRONTEND))/vscode/infraweave.vsix cargo build -p cli --release
	@echo "Done. Put it on PATH with 'make install', then: infraweave vscode install"

# `install` rebuilds the CLI, so it gets the same INFRAWEAVE_VSIX as `vscode`.
vscode-install: vscode
	INFRAWEAVE_VSIX=$(abspath $(FRONTEND))/vscode/infraweave.vsix $(MAKE) install
	"$(PREFIX)/infraweave" vscode install
	@echo "Reload the editor window to load the new extension."

integration-tests: aws-integration-tests azure-integration-tests

# Tests own their emulators (floci/floci-az), so they run in parallel via nextest.
JOBS ?= 8
# Provider binaries downloaded by the tests, kept between runs.
DOWNLOAD_CACHE ?= $(CURDIR)/target/download-cache
# Providers downloaded by terraform in the runner tests, kept between runs.
TF_PLUGIN_CACHE ?= $(CURDIR)/target/tf-plugin-cache
# testcontainers and bollard ignore `docker context`; hand them the active one.
ifndef DOCKER_HOST
DOCKER_HOST := $(shell docker context inspect --format '{{ .Endpoints.docker.Host }}' 2>/dev/null)
endif
ifneq ($(DOCKER_HOST),)
export DOCKER_HOST
endif

# For all tests:     make aws-integration-tests
# For specific test: make aws-integration-tests test=stack::stack_tests::test_stack_multiline_policy_with_reference
aws-integration-tests:
	@echo "Running AWS integration tests..."
	@mkdir -p $(DOWNLOAD_CACHE) $(TF_PLUGIN_CACHE)
	PROVIDER=aws \
	INFRAWEAVE_ENV=dev \
	INFRAWEAVE_API_FUNCTION=function \
	AWS_ACCESS_KEY_ID=dummy \
	AWS_SECRET_ACCESS_KEY=dummy \
 	AWS_REGION=us-west-2 \
	TEST_MODE=true \
	CONCURRENCY_LIMIT=1 \
	INFRAWEAVE_DOWNLOAD_CACHE_DIR=$(DOWNLOAD_CACHE) \
	TF_PLUGIN_CACHE_DIR=$(TF_PLUGIN_CACHE) \
	cargo nextest run -p integration-tests -j $(JOBS) $(test) $(if $(test),--no-capture,)

azure-integration-tests:
	@echo "Running Azure integration tests..."
	@mkdir -p $(DOWNLOAD_CACHE) $(TF_PLUGIN_CACHE)
	PROVIDER=azure \
	INFRAWEAVE_ENV=dev \
	INFRAWEAVE_API_FUNCTION=function \
	AZURE_CLIENT_ID=dummy \
	AZURE_CLIENT_SECRET=dummy \
	AZURE_TENANT_ID=dummy \
	REGION=westus2 \
	TEST_MODE=true \
	CONCURRENCY_LIMIT=1 \
	INFRAWEAVE_DOWNLOAD_CACHE_DIR=$(DOWNLOAD_CACHE) \
	TF_PLUGIN_CACHE_DIR=$(TF_PLUGIN_CACHE) \
	cargo nextest run -p integration-tests -j $(JOBS) $(test) $(if $(test),--no-capture,)

# Self-contained: starts a local backend (floci via testcontainers,
# seeded with a provider + module) and runs pytest against the real compiled
# infraweave Python module, building and testing entirely inside Docker.
# Requires only Docker on the host (no host Python/maturin).
python-sdk-integration-test:
	@echo "Running Python SDK integration test (compiled module against local backend)..."
	INFRAWEAVE_RUN_PY_SDK_TEST=1 \
	cargo test -p integration-tests --test it -- python_sdk:: --nocapture --test-threads=1

# Self-contained: starts Jaeger via testcontainers, exports spans through the
# real env_common::telemetry path, and asserts they arrive on the trace context
# that was propagated in. The second suite covers the exit path the deployed
# services rely on: shutdown alone must export the root span.
# Requires only Docker (no cloud credentials).
telemetry-integration-test:
	@echo "Running telemetry integration test (OTLP spans -> Jaeger)..."
	# Separate runs: each suite installs global OpenTelemetry state.
	cargo test -p integration-tests --test it -- telemetry:: --nocapture --test-threads=1
	cargo test -p integration-tests --test it -- telemetry_shutdown:: --nocapture --test-threads=1

test: unit-tests integration-tests

clear-docker:
	@echo "Clearing Docker images..."
	@docker stop $$(docker ps -q) && docker rm $$(docker ps -aq) || true
