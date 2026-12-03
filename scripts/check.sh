#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

step() {
  echo "== $*" >&2
  "$@"
}

step cargo fmt --all --check
step cargo fmt --manifest-path conformance/acp/Cargo.toml --check
step cargo clippy --workspace --all-targets --locked -- -D warnings
step cargo clippy --manifest-path conformance/acp/Cargo.toml --all-targets --locked -- -D warnings
step cargo nextest run --workspace --locked
step cargo build -p hotl --bin hotl --locked
step cargo build -p hotl-testkit --example fake_anthropic --locked
step cargo test --manifest-path conformance/acp/Cargo.toml --locked
echo "check.sh: all checks passed" >&2
