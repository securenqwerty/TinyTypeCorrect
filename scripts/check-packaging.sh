#!/usr/bin/env bash
set -euo pipefail

# Validate packaging files, AUR dependency invariants, .SRCINFO sync,
# version consistency, and Windows installer assets.
# Usage: ./scripts/check-packaging.sh [--skip-aur-ver]

SKIP_AUR_VER=0
if [[ "${1:-}" == "--skip-aur-ver" ]]; then
  SKIP_AUR_VER=1
fi

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

FAIL=0
pass() { echo "  [ok] $1"; }
fail() { echo "  [FAIL] $1" >&2; FAIL=1; }

echo "==> 1. Shell syntax (bash -n)"
for f in \
  packaging/PKGBUILD \
  packaging/aur/PKGBUILD \
  packaging/aur/tinytc-bin/PKGBUILD \
  packaging/aur/tinytc-git/PKGBUILD \
  packaging/build-package.sh \
  scripts/release.sh \
  scripts/check-packaging.sh; do
  if [[ -f "$f" ]] && bash -n "$f"; then
    pass "$f"
  else
    fail "$f syntax check failed"
  fi
done

echo "==> 2. Version consistency"
CARGO_VER="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)"
PKG_VER="$(sed -n 's/^pkgver=\(.*\)/\1/p' packaging/PKGBUILD | head -n1)"
ISS_VER="$(sed -n 's/.*#define MyAppVersion "\(.*\)"/\1/p' packaging/windows/installer.iss | head -n1)"
AUR_META_VER="$(sed -n 's/^pkgver=\(.*\)/\1/p' packaging/aur/PKGBUILD | head -n1)"
AUR_BIN_VER="$(sed -n 's/^pkgver=\(.*\)/\1/p' packaging/aur/tinytc-bin/PKGBUILD | head -n1)"

if [[ -n "$CARGO_VER" && "$PKG_VER" == "$CARGO_VER" ]]; then
  pass "packaging/PKGBUILD matches Cargo.toml ($CARGO_VER)"
else
  fail "packaging/PKGBUILD ($PKG_VER) != Cargo.toml ($CARGO_VER)"
fi

if [[ "$ISS_VER" == "$CARGO_VER" ]]; then
  pass "packaging/windows/installer.iss matches Cargo.toml ($CARGO_VER)"
else
  fail "packaging/windows/installer.iss ($ISS_VER) != Cargo.toml ($CARGO_VER)"
fi

if [[ "$SKIP_AUR_VER" -eq 0 ]]; then
  if [[ "$AUR_META_VER" == "$CARGO_VER" ]]; then
    pass "packaging/aur/PKGBUILD matches Cargo.toml ($CARGO_VER)"
  else
    fail "packaging/aur/PKGBUILD ($AUR_META_VER) != Cargo.toml ($CARGO_VER)"
  fi
  if [[ "$AUR_BIN_VER" == "$CARGO_VER" ]]; then
    pass "packaging/aur/tinytc-bin/PKGBUILD matches Cargo.toml ($CARGO_VER)"
  else
    fail "packaging/aur/tinytc-bin/PKGBUILD ($AUR_BIN_VER) != Cargo.toml ($CARGO_VER)"
  fi
else
  pass "AUR version check skipped (--skip-aur-ver)"
fi

echo "==> 3. AUR dependency & conflict invariants"
# Prevent yay upgrade deadlock: meta-package must NOT version-pin tinytc-bin=X.Y.Z
if grep -qE 'tinytc-bin=' packaging/aur/PKGBUILD packaging/aur/.SRCINFO; then
  fail "packaging/aur/PKGBUILD or .SRCINFO must not version-pin tinytc-bin= (causes yay upgrade deadlock)"
else
  pass "tinytc meta-package does not version-pin tinytc-bin"
fi

if grep -qE "^depends=.*'tinytc-bin'" packaging/aur/PKGBUILD; then
  pass "tinytc meta-package depends on tinytc-bin"
else
  fail "tinytc meta-package must depend on 'tinytc-bin'"
fi

# tinytc-bin must NOT conflict with the tinytc meta-package
if grep -E '^conflicts=' packaging/aur/tinytc-bin/PKGBUILD | grep -qE "['\"]tinytc['\"]"; then
  fail "tinytc-bin must not conflict with 'tinytc' meta-package"
else
  pass "tinytc-bin does not conflict with tinytc meta-package"
fi

# tinytc-git must provide and conflict with tinytc, tinytc-bin, tinytypecorrect
GIT_PROV="$(grep -E '^provides=' packaging/aur/tinytc-git/PKGBUILD || true)"
GIT_CONF="$(grep -E '^conflicts=' packaging/aur/tinytc-git/PKGBUILD || true)"
for name in tinytc tinytc-bin tinytypecorrect; do
  if echo "$GIT_PROV" | grep -q "'$name'" && echo "$GIT_CONF" | grep -q "'$name'"; then
    pass "tinytc-git provides and conflicts with '$name'"
  else
    fail "tinytc-git must provide and conflict with '$name'"
  fi
done

echo "==> 4. .SRCINFO presence & sync"
for dir in packaging/aur packaging/aur/tinytc-bin packaging/aur/tinytc-git; do
  if [[ ! -f "$dir/.SRCINFO" ]]; then
    fail "$dir/.SRCINFO is missing"
    continue
  fi
  P_VER="$(sed -n 's/^pkgver=\(.*\)/\1/p' "$dir/PKGBUILD" | head -n1)"
  P_REL="$(sed -n 's/^pkgrel=\(.*\)/\1/p' "$dir/PKGBUILD" | head -n1)"
  S_VER="$(sed -n 's/^[[:space:]]*pkgver = \(.*\)/\1/p' "$dir/.SRCINFO" | head -n1)"
  S_REL="$(sed -n 's/^[[:space:]]*pkgrel = \(.*\)/\1/p' "$dir/.SRCINFO" | head -n1)"
  if [[ "$P_VER" == "$S_VER" && "$P_REL" == "$S_REL" ]]; then
    pass "$dir/.SRCINFO matches PKGBUILD version ($P_VER-$P_REL)"
  else
    fail "$dir/.SRCINFO ($S_VER-$S_REL) != PKGBUILD ($P_VER-$P_REL)"
  fi
  if command -v makepkg >/dev/null 2>&1; then
    GENERATED="$(cd "$dir" && makepkg --printsrcinfo)"
    if diff -u "$dir/.SRCINFO" <(printf '%s\n' "$GENERATED"); then
      pass "$dir/.SRCINFO matches makepkg --printsrcinfo"
    else
      fail "$dir/.SRCINFO is out of sync with makepkg --printsrcinfo"
    fi
  fi
done

echo "==> 5. Windows packaging assets"
ICO="packaging/windows/tinytc.ico"
if [[ -f "$ICO" ]]; then
  MAGIC="$(od -An -tx1 -N4 "$ICO" | tr -d ' \n')"
  if [[ "$MAGIC" == "00000100" ]]; then
    pass "$ICO has valid ICO header"
  else
    fail "$ICO invalid header ($MAGIC, expected 00000100)"
  fi
else
  fail "$ICO is missing"
fi

ISS="packaging/windows/installer.iss"
if [[ -f "$ISS" ]]; then
  for key in "AppId=" "SetupIconFile=tinytc.ico" "UninstallDisplayIcon="; do
    if grep -q "$key" "$ISS"; then
      pass "$ISS contains $key"
    else
      fail "$ISS missing $key"
    fi
  done
  while IFS= read -r src; do
    # Skip build outputs in target/ which are produced during release builds.
    if [[ "$src" == *'target\'* || "$src" == *'target/'* ]]; then
      continue
    fi
    REL_PATH="packaging/windows/${src//\\//}"
    if [[ -f "$REL_PATH" ]]; then
      pass "installer source exists: $src"
    else
      fail "installer source missing: $src (checked $REL_PATH)"
    fi
  done < <(sed -n 's/^Source: "\([^"]*\)".*/\1/p' "$ISS")
else
  fail "$ISS is missing"
fi

if [[ "$FAIL" -ne 0 ]]; then
  echo "Packaging checks FAILED." >&2
  exit 1
fi
echo "All packaging checks PASSED."
