#!/usr/bin/env bash
# Run every host and WASI check for the Pumpkin plugin.
#
# The plugin has its own rust-toolchain.toml (Rust 1.100.1, for wasm32-wasip3), so
# every check runs from the plugin directory with that toolchain selected. The
# wasm32-wasip3 sysroot and the host tools then come from the same toolchain.
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
plugin_dir="$repo_root/crates/atmospheric-pumpkin"
cd "$plugin_dir"

toolchain="$(rustup show active-toolchain | awk '{print $1}')"
rustup target add --toolchain "$toolchain" wasm32-wasip3 >/dev/null

# Homebrew's cargo/rustc can shadow the rustup shims on developer machines.
# Put the selected toolchain's bin first and pin RUSTUP_TOOLCHAIN to it.
toolchain_bin="$(dirname "$(rustup which --toolchain "$toolchain" rustc)")"
export PATH="$toolchain_bin:$PATH"
export RUSTUP_TOOLCHAIN="$toolchain"
export RUSTC="$toolchain_bin/rustc"
export RUSTDOC="$toolchain_bin/rustdoc"

cargo fmt -- --check
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo clippy --locked --release --target wasm32-wasip3 -- -D warnings

cd "$repo_root"
bash scripts/build-pumpkin.sh
printf 'pumpkin checks: ok\n'
