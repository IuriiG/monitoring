#!/usr/bin/env bash
# Builds the static programs for x86 and ARM servers into dist/. "build.sh test" runs the tests and the linter.
# Needs: rustup with both musl targets, and in .venv the packages ziglang and cargo-zigbuild.
set -euo pipefail
cd "$(dirname "$0")"
export PATH="$HOME/.cargo/bin:$PWD/.venv/bin:$PATH"
if ! command -v cc >/dev/null; then   # no C compiler on this machine: Zig does that work
  export CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="$PWD/.cargo/zig-cc" HOST_CC="$PWD/.cargo/zig-cc"
  export HOST_AR="$PWD/.cargo/zig-ar"
fi
export CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS:-3}   # leave a core for what else runs on this machine

if [ "${1:-}" = test ]; then
  cargo fmt --check
  nice cargo clippy --quiet --all-targets -- -D warnings
  nice cargo zigbuild --quiet --tests --target x86_64-unknown-linux-musl
  CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUNNER="env" nice cargo-zigbuild test --target x86_64-unknown-linux-musl
  exit
fi
mkdir -p dist
for target in x86_64 aarch64; do
  nice cargo zigbuild --quiet --release --target "$target-unknown-linux-musl"
  install -m 755 "target/$target-unknown-linux-musl/release/resource-monitor" "dist/resource-monitor-$target"
done
ls -l dist
