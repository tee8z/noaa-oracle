# NOAA Oracle - Development & Deployment Commands
# Run 'just' or 'just --list' to see available commands

set dotenv-load := true

# Default recipe - show help
default:
    @just --list

# =============================================================================
# Development
# =============================================================================

# Enter development shell with all dependencies
dev:
    nix develop

# Build all crates
build:
    #!/usr/bin/env bash
    if [ -n "$IN_NIX_SHELL" ]; then
        cargo build --workspace --locked
    else
        nix develop -c cargo build --workspace --locked
    fi

# Build in release mode
build-release:
    #!/usr/bin/env bash
    if [ -n "$IN_NIX_SHELL" ]; then
        cargo build --workspace --release --locked
    else
        nix develop -c cargo build --workspace --release --locked
    fi

# Build oracle only
build-oracle:
    #!/usr/bin/env bash
    if [ -n "$IN_NIX_SHELL" ]; then
        cargo build -p oracle --locked
    else
        nix develop -c cargo build -p oracle --locked
    fi

# Build daemon only
build-daemon:
    #!/usr/bin/env bash
    if [ -n "$IN_NIX_SHELL" ]; then
        cargo build -p daemon --locked
    else
        nix develop -c cargo build -p daemon --locked
    fi

# =============================================================================
# Testing & Linting
# =============================================================================

# Run unit and API tests; each test uses its own temporary SQLite database
test:
    #!/usr/bin/env bash
    if [ -n "$IN_NIX_SHELL" ]; then
        cargo test --workspace --locked
    else
        nix develop -c cargo test --workspace --locked
    fi

# Run only the oracle HTTP API tests
test-api:
    #!/usr/bin/env bash
    if [ -n "$IN_NIX_SHELL" ]; then
        cargo test --package oracle --test api --locked
    else
        nix develop -c cargo test --package oracle --test api --locked
    fi

# Run Playwright UI tests (uses fixtures data)
test-ui:
    #!/usr/bin/env bash
    cd e2e
    if [ ! -d "node_modules" ]; then
        echo "Installing Playwright dependencies..."
        npm install
        npx playwright install firefox
    fi
    npx playwright test

# Run Playwright UI tests in headed mode (for debugging)
test-ui-headed:
    #!/usr/bin/env bash
    cd e2e
    if [ ! -d "node_modules" ]; then
        echo "Installing Playwright dependencies..."
        npm install
        npx playwright install firefox
    fi
    npx playwright test --headed

# Run clippy lints
clippy:
    #!/usr/bin/env bash
    if [ -n "$IN_NIX_SHELL" ]; then
        cargo clippy --workspace --all-targets --locked -- -D warnings
    else
        nix develop -c cargo clippy --workspace --all-targets --locked -- -D warnings
    fi

# Fail on dependencies that are declared but unused
machete:
    #!/usr/bin/env bash
    if [ -n "$IN_NIX_SHELL" ]; then
        cargo machete --with-metadata
    else
        nix develop -c cargo machete --with-metadata
    fi

# Check formatting
fmt-check:
    #!/usr/bin/env bash
    if [ -n "$IN_NIX_SHELL" ]; then
        cargo fmt --all -- --check
    else
        nix develop -c cargo fmt --all -- --check
    fi

# Format code
fmt:
    #!/usr/bin/env bash
    if [ -n "$IN_NIX_SHELL" ]; then
        cargo fmt --all
    else
        nix develop -c cargo fmt --all
    fi

# Local gate: formatting, Clippy, tests, and unused dependencies
check: fmt-check clippy test machete

# Run property-based tests (override case count with `just proptest 1024`)
proptest cases="256":
    #!/usr/bin/env bash
    if [ -n "$IN_NIX_SHELL" ]; then
        PROPTEST_CASES={{cases}} cargo test --workspace --test properties
    else
        nix develop -c env PROPTEST_CASES={{cases}} cargo test --workspace --test properties
    fi

# Type-check all libFuzzer targets under fuzz/ (run inside `nix develop .#fuzz`)
fuzz-check:
    RUSTFLAGS="--cfg fuzzing" cargo check --manifest-path fuzz/Cargo.toml --bins

# Run one libFuzzer target for `seconds` (run inside `nix develop .#fuzz`)
fuzz target="shef_parse" seconds="30":
    cargo fuzz run {{target}} -- -max_total_time={{seconds}}

# Smoke-run every libFuzzer target for `seconds` each (run inside `nix develop .#fuzz`)
fuzz-all seconds="10":
    for target in $(cargo fuzz list); do \
        echo "=== fuzzing $target ({{seconds}}s) ==="; \
        cargo fuzz run "$target" -- -max_total_time={{seconds}}; \
    done

# Run mutation testing with cargo-mutants (uses .cargo/mutants.toml)
[positional-arguments]
mutants *args:
    env -u CARGO_TARGET_DIR cargo mutants --test-tool nextest "$@"

# Run mutation testing scoped only to changes against `base` (default: master)
mutants-diff base="master":
    env -u CARGO_TARGET_DIR cargo mutants --test-tool nextest --in-diff <(git diff {{base}}...HEAD)

# Run Trupe-style LLVM coverage-guided batched mutation testing (pass e.g. `list`, `map`, `all`, `report`)
[positional-arguments]
mutants-batch *args:
    python3 scripts/mutants/mutants.py "$@"

# Run bounded libFuzzer smoke pass across every target (inside `nix develop .#fuzz`)
fuzz-smoke runs="2000":
    bash scripts/fuzz/fuzz.sh smoke --runs {{runs}}

# Run the full local Order Up verification gate
gate *args:
    bash scripts/local-gate.sh {{args}}

# =============================================================================
# Running Services
# =============================================================================

# Run oracle server (development mode)
run-oracle *ARGS:
    #!/usr/bin/env bash
    export RUST_LOG="${RUST_LOG:-info,oracle=debug}"
    if [ -n "$IN_NIX_SHELL" ]; then
        cargo run -p oracle -- {{ARGS}}
    else
        nix develop -c cargo run -p oracle -- {{ARGS}}
    fi

# Run daemon (development mode)
run-daemon *ARGS:
    #!/usr/bin/env bash
    export RUST_LOG="${RUST_LOG:-info,daemon=debug}"
    if [ -n "$IN_NIX_SHELL" ]; then
        cargo run -p daemon -- {{ARGS}}
    else
        nix develop -c cargo run -p daemon -- {{ARGS}}
    fi

# Run oracle with existing weather data (standalone mode)
run-oracle-standalone DATA_DIR *ARGS:
    #!/usr/bin/env bash
    export RUST_LOG="${RUST_LOG:-info,oracle=debug}"
    export NOAA_ORACLE_DATA_DIR="{{DATA_DIR}}"
    if [ -n "$IN_NIX_SHELL" ]; then
        cargo run -p oracle -- {{ARGS}}
    else
        nix develop -c cargo run -p oracle -- {{ARGS}}
    fi

# =============================================================================
# Nix Builds (Production)
# =============================================================================

# Build oracle using Nix
nix-oracle:
    nix build .#oracle

# Build daemon using Nix
nix-daemon:
    nix build .#daemon

# Build all packages
nix-all:
    nix build .#oracle
    nix build .#daemon

# Run Nix flake check
nix-check:
    nix flake check

# Run oracle from Nix build
nix-run-oracle *ARGS:
    nix run .#oracle -- {{ARGS}}

# Run daemon from Nix build
nix-run-daemon *ARGS:
    nix run .#daemon -- {{ARGS}}

# =============================================================================
# Setup & Configuration
# =============================================================================

# Setup local development environment
setup:
    mkdir -p weather_data event_data data logs
    @if [ ! -f "oracle_private_key.pem" ]; then \
        echo "Generating oracle signing key..."; \
        openssl ecparam -genkey -name secp256k1 -out oracle_private_key.pem; \
        chmod 600 oracle_private_key.pem; \
        echo "Key generated: oracle_private_key.pem"; \
    else \
        echo "Key already exists: oracle_private_key.pem"; \
    fi
    @echo ""
    @echo "Setup complete! You can now run:"
    @echo "  just run-oracle    # Start the oracle server"
    @echo "  just run-daemon    # Start the data fetcher"

# Copy example configs to current directory
init-config:
    @if [ ! -f "oracle.toml" ]; then \
        cp config/oracle.example.toml oracle.toml; \
        echo "Created oracle.toml"; \
    else \
        echo "oracle.toml already exists"; \
    fi
    @if [ ! -f "daemon.toml" ]; then \
        cp config/daemon.example.toml daemon.toml; \
        echo "Created daemon.toml"; \
    else \
        echo "daemon.toml already exists"; \
    fi

# =============================================================================
# Process Management
# =============================================================================

# Stop running oracle server
stop:
    @pkill -f "target/debug/oracle" 2>/dev/null || pkill -f "target/release/oracle" 2>/dev/null || echo "No oracle process found"

# Stop running daemon
stop-daemon:
    @pkill -f "target/debug/daemon" 2>/dev/null || pkill -f "target/release/daemon" 2>/dev/null || echo "No daemon process found"

# =============================================================================
# Cleanup
# =============================================================================

# Clean build artifacts
clean:
    cargo clean

# Clean all data (weather, events, logs)
clean-data:
    rm -rf weather_data/* event_data/* data/* logs/*

# Clean everything (build, test data, runtime data)
clean-all: clean clean-data
    rm -rf result .direnv

# =============================================================================
# Release
# =============================================================================

# Update version in all Cargo.toml files
set-version VERSION:
    #!/usr/bin/env bash
    if ! command -v cargo-set-version &> /dev/null; then
        echo "Installing cargo-edit..."
        cargo install cargo-edit --locked
    fi
    cargo set-version --workspace {{VERSION}}
    echo "Version updated to {{VERSION}}"

# Create a release tag
release VERSION:
    just set-version {{VERSION}}
    git add Cargo.toml Cargo.lock crates/*/Cargo.toml
    git commit -m "chore: release v{{VERSION}}"
    git tag -a "v{{VERSION}}" -m "Release v{{VERSION}}"
    @echo ""
    @echo "Created tag v{{VERSION}}"
    @echo "Run: git push origin master --tags"

# =============================================================================
# Help
# =============================================================================

# Show project info
info:
    @echo "NOAA Oracle - Decentralized Weather Data Oracle"
    @echo ""
    @echo "Two independent services:"
    @echo ""
    @echo "  Oracle - REST API server that:"
    @echo "    - Serves weather data (parquet files)"
    @echo "    - Hosts browser UI for querying data"
    @echo "    - Manages DLC prediction events"
    @echo "    - Signs attestations for dlctix contracts"
    @echo "    - Can run standalone with pre-existing data"
    @echo ""
    @echo "  Daemon - Background service that:"
    @echo "    - Fetches weather data from NOAA APIs"
    @echo "    - Creates parquet files"
    @echo "    - Uploads to oracle server"
    @echo "    - Optional: oracle can run without it"
    @echo ""
    @echo "Quick start:"
    @echo "  just setup         # Create dirs and signing key"
    @echo "  just run-oracle    # Start oracle (port 9800)"
    @echo "  just run-daemon    # Start daemon (optional)"
    @echo ""
    @echo "Using existing data:"
    @echo "  just run-oracle-standalone /path/to/weather_data"
