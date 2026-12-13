#!/usr/bin/env bash
# Build the Pumpkin plugin component (crates/atmospheric-pumpkin) for
# wasm32-wasip3 and print the path of the .wasm file to install.
#
# The crate is an rlib so it builds and tests on the host; the component is
# the same crate linked as a cdylib for the WASI target.
set -euo pipefail

repo_root="$(git rev-parse --show-toplevel)"
plugin_dir="$repo_root/crates/atmospheric-pumpkin"
cd "$plugin_dir"

profile="release"
if [[ "${1:-}" == "--debug" ]]; then
  profile="dev"
fi

# The plugin has its own rust-toolchain.toml (Rust 1.100.1, for wasm32-wasip3), so
# resolve the toolchain from the plugin directory, not the repository root.
toolchain="$(rustup show active-toolchain | awk '{print $1}')"
rustup target add --toolchain "$toolchain" wasm32-wasip3 >/dev/null

# Homebrew's cargo/rustc can shadow the rustup shims on developer machines.
# Put the selected toolchain's bin first and pin RUSTUP_TOOLCHAIN to it, so the
# cargo, rustc and WASI sysroot used are the same ones.
toolchain_bin="$(dirname "$(rustup which --toolchain "$toolchain" rustc)")"
export PATH="$toolchain_bin:$PATH"
export RUSTUP_TOOLCHAIN="$toolchain"
export RUSTC="$toolchain_bin/rustc"

cargo rustc -p atmospheric-pumpkin --locked \
  --profile "$profile" --target wasm32-wasip3 --crate-type cdylib

out_dir="release"
if [[ "$profile" == "dev" ]]; then
  out_dir="debug"
fi
artifact="$PWD/target/wasm32-wasip3/$out_dir/atmospheric_pumpkin.wasm"
if [[ ! -f "$artifact" ]]; then
  printf 'build-pumpkin: expected %s was not produced\n' "$artifact" >&2
  exit 1
fi
printf '%s\n' "$artifact"
