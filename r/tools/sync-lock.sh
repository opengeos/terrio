#!/bin/sh
# SPDX-FileCopyrightText: Copyright (c) 2026 Qiusheng Wu and Terrio contributors
# SPDX-License-Identifier: MIT

# Writes the R crate's Cargo.lock from the repository's root Cargo.lock, so the R
# bindings build with the dependency versions the core crates use. Only the crates
# the R crate adds (savvy and its dependencies) are resolved here. The lockfile is
# not committed: run from a checkout, this rebuilds it; in a source tarball, which
# ships its own lockfile and no root one, it does nothing.
#
# Usage: sync-lock.sh <path to r/src/rust> [path to root Cargo.lock]
set -e
rust_dir="$1"
root_lock="${2:-${rust_dir}/../../../Cargo.lock}"
[ -f "${root_lock}" ] || exit 0
cp "${root_lock}" "${rust_dir}/Cargo.lock"
if ! cargo update --quiet --offline --workspace --manifest-path "${rust_dir}/Cargo.toml" 2>/dev/null; then
  echo "sync-lock.sh: resolving the R crate's own dependencies online"
  cargo update --quiet --workspace --manifest-path "${rust_dir}/Cargo.toml"
fi

# Pin any shared registry crate that drifted during workspace resolution back to the
# exact version recorded in root Cargo.lock.
pin_args=$(awk '
  function compat_key(ver,   a, n) {
    n = split(ver, a, ".")
    if (a[1] == "0") {
      return (n >= 2 && a[2] == "0" && n >= 3) ? "0.0." a[3] : "0." a[2]
    }
    return a[1]
  }
  function flush_pkg() {
    if (name == "" || ver == "" || src == "") {
      name = ""; ver = ""; src = ""; return
    }
    if (reading_root) {
      root_count[name]++
      root_sole[name] = ver
      root_compat[name, compat_key(ver)] = ver
    } else if (name in root_count) {
      target = ""
      if (root_count[name] == 1) {
        target = root_sole[name]
      } else {
        k = name SUBSEP compat_key(ver)
        if (k in root_compat) target = root_compat[k]
      }
      if (target != "" && target != ver) {
        printf "%s %s %s\n", name, ver, target
      }
    }
    name = ""; ver = ""; src = ""
  }
  FNR == 1 {
    flush_pkg()
    reading_root = (NR == FNR)
  }
  /^\[\[package\]\]$/ { flush_pkg(); next }
  /^name = "/ {
    s = $0; sub(/^name = "/, "", s); sub(/".*$/, "", s); name = s; next
  }
  /^version = "/ {
    s = $0; sub(/^version = "/, "", s); sub(/".*$/, "", s); ver = s; next
  }
  /^source = "/ {
    s = $0; sub(/^source = "/, "", s); sub(/".*$/, "", s); src = s; next
  }
  END { flush_pkg() }
' "${root_lock}" "${rust_dir}/Cargo.lock")

if [ -n "${pin_args}" ]; then
  printf '%s\n' "${pin_args}" | while read -r pkg_name cur_ver target_ver; do
    [ -n "${pkg_name}" ] || continue
    awk -v p="${pkg_name}" -v v="${cur_ver}" '
      /^\[\[package\]\]$/ { n=""; ver="" }
      /^name = "/ { s=$0; sub(/^name = "/,"",s); sub(/".*$/,"",s); n=s }
      /^version = "/ { s=$0; sub(/^version = "/,"",s); sub(/".*$/,"",s); ver=s }
      n == p && ver == v { found=1; exit }
      END { exit(found ? 0 : 1) }
    ' "${rust_dir}/Cargo.lock" || continue
    if ! cargo update --quiet --offline --manifest-path "${rust_dir}/Cargo.toml" -p "${pkg_name}@${cur_ver}" --precise "${target_ver}" </dev/null 2>/dev/null; then
      cargo update --quiet --manifest-path "${rust_dir}/Cargo.toml" -p "${pkg_name}@${cur_ver}" --precise "${target_ver}" </dev/null
    fi
  done
fi
