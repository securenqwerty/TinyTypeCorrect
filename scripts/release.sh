#!/usr/bin/env bash
set -euo pipefail

# Automated release & AUR updater for TinyTypeCorrect.
# Usage: ./scripts/release.sh 0.1.2

REPO="securenqwerty/TinyTypeCorrect"
AUR_KEY="${AUR_SSH_KEY:-$HOME/.ssh/aur}"
SSH_CMD="ssh -i $AUR_KEY -o IdentitiesOnly=yes"

if [[ $# -ne 1 ]]; then
  echo "Usage: $0 <version>  (e.g. 0.1.2)" >&2
  exit 1
fi

VER="${1#v}"
if [[ ! "$VER" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
  echo "Error: version must match X.Y.Z (got '$VER')" >&2
  exit 1
fi

if [[ -n "$(git status --porcelain)" ]]; then
  echo "Error: git working tree is not clean. Commit or stash changes first." >&2
  exit 1
fi

echo "==> 0/6 Running tests and packaging checks"
cargo test --features gui,dictation
bash scripts/check-packaging.sh

echo "==> 1/6 Updating version to $VER"
sed -i -E "0,/^version = \"[^\"]+\"/s//version = \"$VER\"/" Cargo.toml
sed -i -E "s/^pkgver=.*/pkgver=$VER/" packaging/PKGBUILD
sed -i -E "s/^pkgrel=.*/pkgrel=1/" packaging/PKGBUILD
sed -i -E "s/#define MyAppVersion \"[^\"]+\"/#define MyAppVersion \"$VER\"/" packaging/windows/installer.iss
cargo metadata --format-version 1 > /dev/null

echo "==> 2/6 Committing, tagging v$VER, and pushing to GitHub"
git add Cargo.toml Cargo.lock packaging/PKGBUILD packaging/windows/installer.iss
git commit -m "Release v$VER"
git tag "v$VER"
git push origin main "v$VER"

echo "==> 3/6 Waiting for GitHub Release v$VER assets"
ASSET_NAME="tinytypecorrect-$VER-1-x86_64.pkg.tar.zst"
ASSET_URL="https://github.com/$REPO/releases/download/v$VER/$ASSET_NAME"

if command -v gh >/dev/null 2>&1; then
  sleep 5
  RUN_ID="$(gh run list -R "$REPO" -w release.yml -L 1 --json databaseId -q '.[0].databaseId' || true)"
  if [[ -n "$RUN_ID" ]]; then
    gh run watch "$RUN_ID" -R "$REPO" --exit-status
  fi
fi

# Fallback poll in case gh is unavailable or asset takes a moment to appear.
for i in $(seq 1 60); do
  if curl -fsIL "$ASSET_URL" >/dev/null 2>&1; then
    break
  fi
  if [[ "$i" -eq 60 ]]; then
    echo "Error: timed out waiting for $ASSET_URL" >&2
    exit 1
  fi
  sleep 10
done

echo "==> 4/6 Computing SHA256 for $ASSET_NAME"
SHA256="$(curl -fsSL "$ASSET_URL" | sha256sum | awk '{print $1}')"
echo "    sha256=$SHA256"

echo "==> 5/6 Updating packaging/aur/ and generating .SRCINFO"
sed -i -E "s/^pkgver=.*/pkgver=$VER/" packaging/aur/tinytc-bin/PKGBUILD
sed -i -E "s/^pkgrel=.*/pkgrel=1/" packaging/aur/tinytc-bin/PKGBUILD
sed -i -E "s/^sha256sums=\('[^']*'\)/sha256sums=('$SHA256')/" packaging/aur/tinytc-bin/PKGBUILD
(cd packaging/aur/tinytc-bin && makepkg --printsrcinfo > .SRCINFO)

sed -i -E "s/^pkgver=.*/pkgver=$VER/" packaging/aur/PKGBUILD
sed -i -E "s/^pkgrel=.*/pkgrel=1/" packaging/aur/PKGBUILD
(cd packaging/aur && makepkg --printsrcinfo > .SRCINFO)

bash scripts/check-packaging.sh

echo "==> 6/6 Pushing tinytc-bin and tinytc to AUR, then syncing GitHub"
TMP_DIR="$(mktemp -d)"
trap 'rm -rf "$TMP_DIR"' EXIT

GIT_SSH_COMMAND="$SSH_CMD" git clone "ssh://aur@aur.archlinux.org/tinytc-bin.git" "$TMP_DIR/tinytc-bin"
cp packaging/aur/tinytc-bin/PKGBUILD packaging/aur/tinytc-bin/.SRCINFO "$TMP_DIR/tinytc-bin/"
git -C "$TMP_DIR/tinytc-bin" add PKGBUILD .SRCINFO
git -C "$TMP_DIR/tinytc-bin" commit -m "Update to $VER"
GIT_SSH_COMMAND="$SSH_CMD" git -C "$TMP_DIR/tinytc-bin" push origin master

GIT_SSH_COMMAND="$SSH_CMD" git clone "ssh://aur@aur.archlinux.org/tinytc.git" "$TMP_DIR/tinytc"
cp packaging/aur/PKGBUILD packaging/aur/.SRCINFO "$TMP_DIR/tinytc/"
git -C "$TMP_DIR/tinytc" add PKGBUILD .SRCINFO
git -C "$TMP_DIR/tinytc" commit -m "Update to $VER"
GIT_SSH_COMMAND="$SSH_CMD" git -C "$TMP_DIR/tinytc" push origin master

git add packaging/aur/PKGBUILD packaging/aur/.SRCINFO packaging/aur/tinytc-bin/PKGBUILD packaging/aur/tinytc-bin/.SRCINFO
git commit -m "Update AUR packages to $VER"
git push origin main

echo "Done! Release v$VER and AUR packages (tinytc, tinytc-bin) are live."
