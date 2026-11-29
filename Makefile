CONFIG  ?= config.yaml
RATE    ?= 300
PHASE_S ?= 60
APP_URL ?=
MOCK_URL ?= http://127.0.0.1:8080

.PHONY: help build run test fmt lint check coverage load docker up down clean

help: ## Show this help
	@grep -E '^[a-z-]+:.*## ' $(MAKEFILE_LIST) | awk -F ':.*## ' '{printf "  \033[36m%-8s\033[0m %s\n", $$1, $$2}'

build: ## Build the release binary
	cargo build --release

run: build ## Run with CONFIG (default config.yaml)
	./target/release/chokepoint $(CONFIG)

test: ## Run the tests
	cargo test

fmt: ## Format the code
	cargo fmt --all

lint: ## Run clippy with warnings as errors
	cargo clippy --all-targets -- -D warnings

check: ## Everything CI runs
	cargo fmt --all -- --check
	cargo clippy --all-targets -- -D warnings
	cargo test

coverage: ## Line coverage report (needs cargo-llvm-cov)
	cargo llvm-cov --ignore-filename-regex 'src/tests\.rs' --summary-only

load: ## Run the k6 degrade scenario (APP_URL, MOCK_URL, RATE, PHASE_S)
	k6 run -e MOCK_URL=$(MOCK_URL) -e RATE=$(RATE) -e PHASE_S=$(PHASE_S) $(if $(APP_URL),-e APP_URL=$(APP_URL)) k6/degrade.js

docker: ## Build the Docker image
	docker build -t chokepoint:local .

up: ## Start chokepoint and Prometheus with Docker Compose
	docker compose up --build -d

down: ## Stop the Compose stack
	docker compose down

clean: ## Remove build output
	cargo clean
