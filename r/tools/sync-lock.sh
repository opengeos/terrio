#!/bin/sh
# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

# Writes the R crate's Cargo.lock from the repository's root Cargo.lock, so the R
# bindings build with the dependency versions the core crates use. Only the crates
# the R crate adds (savvy and its dependencies) are resolved here. The lockfile is
# not committed: run from a checkout, this rebuilds it; in a source tarball, which
# ships its own lockfile and no root one, it does nothing.
#
# Usage: sync-lock.sh <path to r/src/rust>
set -e
rust_dir="$1"
root_lock="${rust_dir}/../../../Cargo.lock"
[ -f "${root_lock}" ] || exit 0
cp "${root_lock}" "${rust_dir}/Cargo.lock"
if ! cargo update --quiet --offline --workspace --manifest-path "${rust_dir}/Cargo.toml" 2>/dev/null; then
  echo "sync-lock.sh: resolving the R crate's own dependencies online"
  cargo update --quiet --workspace --manifest-path "${rust_dir}/Cargo.toml"
fi
