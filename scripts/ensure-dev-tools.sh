#!/usr/bin/env bash
set -euo pipefail

# sqlx-cli is installed in the dev image from Cargo.lock. This script only checks it.
SQLX_VERSION="$(
  awk '
    $0 == "[[package]]" { in_pkg=1; name=""; version="" }
    in_pkg && $1 == "name" && $3 == "\"sqlx\"" { name="sqlx" }
    in_pkg && $1 == "version" { gsub(/"/, "", $3); version=$3 }
    in_pkg && name == "sqlx" && version != "" { print version; exit }
  ' Cargo.lock
)"

if [[ -z "$SQLX_VERSION" ]]; then
  echo "could not resolve sqlx version from Cargo.lock"
  exit 1
fi

if ! command -v sqlx >/dev/null 2>&1; then
  echo "sqlx-cli ${SQLX_VERSION} is not installed in this image."
  echo "Rebuild the dev image. Boot does not compile sqlx-cli."
  exit 1
fi

INSTALLED_VERSION="$(sqlx --version | awk '{print $2}')"
if [[ "$INSTALLED_VERSION" != "$SQLX_VERSION" ]]; then
  echo "sqlx-cli version mismatch: installed=${INSTALLED_VERSION} required=${SQLX_VERSION}"
  echo "Rebuild the dev image so it matches Cargo.lock."
  exit 1
fi

echo "sqlx-cli ${INSTALLED_VERSION}"
