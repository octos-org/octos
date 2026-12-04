.DEFAULT_GOAL := help

CARGO ?= cargo
FEATURES ?= api
OCTOS_DIR ?= $(CURDIR)/.octos
HOST ?= 127.0.0.1
PORT ?= 50080
SERVE_FLAGS ?= --solo

.PHONY: help init serve dev test

help: ## Show available local-development commands.
	@awk 'BEGIN {FS = ":.*##"}; /^[a-zA-Z][a-zA-Z0-9_-]*:.*##/ {printf "  %-18s %s\n", $$1, $$2}' $(MAKEFILE_LIST)

init: ## Interactively create project-local .octos/config.json.
	$(CARGO) run -p octos-cli -- init --cwd "$(CURDIR)"

serve: ## Start the local API server (default: password-free local login).
	$(CARGO) run -p octos-cli --features "$(FEATURES)" -- serve --cwd "$(CURDIR)" --data-dir "$(OCTOS_DIR)" --host "$(HOST)" --port "$(PORT)" $(SERVE_FLAGS)

dev: serve ## Start the local API server.

test: ## Run the Rust workspace test suite.
	$(CARGO) test --workspace
