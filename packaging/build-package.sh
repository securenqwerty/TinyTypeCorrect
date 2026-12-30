#!/usr/bin/env bash
# Build the Arch package from this working tree:
#   packaging/build-package.sh            # package only
#   packaging/build-package.sh --install  # package and pacman -U it
set -euo pipefail

cd "$(dirname "$0")/.."
pkgname=tinytypecorrect
pkgver=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n1)

tar \
  --exclude=./target \
  --exclude=./.git \
  --exclude='./packaging/*.tar.gz' \
  --exclude='./packaging/*.pkg.tar.*' \
  --exclude='./packaging/pkg' \
  --exclude='./packaging/src' \
  --transform "s,^\.,$pkgname-$pkgver," \
  -czf "packaging/$pkgname-$pkgver.tar.gz" .

cd packaging
makepkg -f "$@"
