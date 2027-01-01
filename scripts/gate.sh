#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings

docker compose up -d --wait
export DATABASE_URL="${DATABASE_URL:-postgres://wamn:wamn@127.0.0.1:55432/wamn}"
# SQLx shares 20 connections per test file. Each test can take 5, so four always fit.
cargo test --workspace --exclude wamn-sim
cargo test -p wamn-sim -- --test-threads=4
