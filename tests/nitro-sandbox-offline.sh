#!/bin/sh
# SPDX-License-Identifier: Apache-2.0
# Compile the driver and protocol tests against cached dependencies, outside the workspace.
set -eu
cd "$(dirname "$0")/.."
case "$(uname -sm)" in
    'Linux x86_64'|'Linux aarch64') ;;
    *) echo "Nitro Sandbox tests require Linux x86_64 or aarch64" >&2; exit 1 ;;
esac
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
ln -s "$PWD/src/libkrun/src/api/sandbox" "$tmp/sandbox"
cat >"$tmp/Cargo.toml" <<'TOML'
[package]
name = "nitro-sandbox-offline"
version = "0.0.0"
edition = "2024"

[lib]
path = "sandbox/mod.rs"

[features]
aws-nitro-sandbox = []

[dependencies]
libc = "0.2"
log = "0.4"
vm-memory = { version = "0.18.0", default-features = false }

[lints.rust]
# The runtime that calls the real driver is outside this isolated test.
dead_code = "allow"
TOML
cargo test --offline --manifest-path "$tmp/Cargo.toml" --lib
if command -v cargo-clippy >/dev/null 2>&1; then
    cargo clippy --offline --manifest-path "$tmp/Cargo.toml" --tests -- -D warnings
fi
