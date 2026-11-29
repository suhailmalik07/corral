# corral — local LLM stack
#
#   just install     build and install the corral CLI onto PATH
#   just             list the recipes

set shell := ["bash", "-euo", "pipefail", "-c"]

root := justfile_directory()

_default:
    @just --list --unsorted

# Build and install the corral CLI (default: ~/.local/bin, override with BIN_DIR)
install:
    #!/usr/bin/env bash
    set -euo pipefail
    bin_dir="${BIN_DIR:-${XDG_BIN_HOME:-$HOME/.local/bin}}"
    cargo build --release --manifest-path "{{root}}/corral/Cargo.toml"
    install -Dm755 "{{root}}/corral/target/release/corral" "$bin_dir/corral"
    case ":$PATH:" in
      *":$bin_dir:"*) ;;
      *) printf 'warning: %s is not on PATH; add it to use `corral` directly\n' "$bin_dir" >&2 ;;
    esac
    printf 'installed %s\n' "$bin_dir/corral"
    "$bin_dir/corral" help >/dev/null

# Remove the installed corral CLI
uninstall:
    #!/usr/bin/env bash
    set -euo pipefail
    bin_dir="${BIN_DIR:-${XDG_BIN_HOME:-$HOME/.local/bin}}"
    rm -f "$bin_dir/corral"
    printf 'removed %s\n' "$bin_dir/corral"

# Build every crate (corral, sidecar, dashboard)
build:
    cargo build --release --manifest-path "{{root}}/corral/Cargo.toml"
    cargo build --release --manifest-path "{{root}}/sidecar/Cargo.toml"
    cargo build --manifest-path "{{root}}/dashboard/Cargo.toml"

# Run the test suites
test:
    cargo test --manifest-path "{{root}}/corral/Cargo.toml"
    cargo test --manifest-path "{{root}}/sidecar/Cargo.toml"
    cargo test --manifest-path "{{root}}/dashboard/Cargo.toml"

# Clippy and rustfmt check across the three crates
lint:
    #!/usr/bin/env bash
    set -euo pipefail
    for crate in corral sidecar dashboard; do
      cargo clippy --all-targets --manifest-path "{{root}}/$crate/Cargo.toml" -- -D warnings
      cargo fmt --check --manifest-path "{{root}}/$crate/Cargo.toml"
    done

# Show the stack state (engines, sidecar, proxy, VRAM)
status:
    #!/usr/bin/env bash
    set -euo pipefail
    if command -v corral >/dev/null; then
      corral status
    else
      "{{root}}/corral/target/release/corral" status
    fi

# Open the dashboard against the running stack
dashboard *args:
    cargo run --manifest-path "{{root}}/dashboard/Cargo.toml" -- {{args}}

# Open the dashboard with synthetic metrics (no engine needed)
demo:
    cargo run --manifest-path "{{root}}/dashboard/Cargo.toml" -- --demo
