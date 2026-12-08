#!/usr/bin/env bash
# What CI runs (plan.md E0.1): formatting, lints as errors, and every test.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
