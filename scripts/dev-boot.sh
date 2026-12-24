#!/usr/bin/env bash
set -euo pipefail

# The image toolchain is the one to compile with. A mounted rust-toolchain.toml
# that says "nightly" would otherwise make rustup download a new nightly on start.
if [[ -f /rust_toolchain ]]; then
  RUSTUP_TOOLCHAIN="$(tr -d '[:space:]' < /rust_toolchain)"
  export RUSTUP_TOOLCHAIN
fi

# Image binaries win. /cargo-tools is only a fallback from an older volume.
export PATH="/usr/local/cargo/bin:/cargo-tools/bin:${PATH}"

if ! ./scripts/ensure-dev-tools.sh; then
  echo
  echo "dev tool check failed. Rebuild the dev image; boot does not install tools."
  echo "The container will stay up so Compose does not restart it."
  exec sleep infinity
fi

cargo fetch 2>/dev/null || true

exec cargo watch -w src -w Cargo.toml -w migrations -w ../lib -s 'bash scripts/dev-run.sh'
