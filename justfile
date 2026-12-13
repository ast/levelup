# Show available recipes
default:
    @just --list

# --- Workspace ---

# Type-check everything
check:
    cargo check --workspace

# Debug build
build:
    cargo build --workspace

# Release build
release:
    cargo build --workspace --release

# Run the inline tests
test:
    cargo test --workspace

# Clippy with warnings treated as errors
lint:
    cargo clippy --workspace --all-targets -- -D warnings

# Format every Rust file
fmt:
    cargo fmt --all

# Verify formatting without modifying
fmt-check:
    cargo fmt --all -- --check

# --- Tools ---

# Run the heimdall LAN device finder (forward args after `--`, e.g. `just heimdall -- scan`)
heimdall *ARGS:
    cargo run --quiet -p heimdall -- {{ARGS}}

# Run the gorm Bluetooth device manager (forward args after `--`, e.g. `just gorm -- scan`)
gorm *ARGS:
    cargo run --quiet -p gorm -- {{ARGS}}

# Install both binaries to ~/.cargo/bin
install:
    cargo install --path heimdall --locked
    cargo install --path gorm --locked

# Print a tool's shell completions for SHELL (bash/zsh/fish/elvish/powershell).
completions TOOL SHELL:
    @cargo run --quiet --bin {{TOOL}} -p {{TOOL}} -- completions {{SHELL}}
