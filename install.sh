#!/bin/sh
# Installs kroak, or upgrades it if it is already installed.
#
#   curl -fsSL https://raw.githubusercontent.com/Brayantcw/kroak/main/install.sh | sh
#
# KROAK_VERSION=v1.0.0  install this version instead of the newest
# KROAK_DIR=/some/folder install there
set -eu

REPO=Brayantcw/kroak

say() { printf '%s\n' "$*"; }
fail() { printf 'kroak: %s\n' "$*" >&2; exit 1; }
has() { command -v "$1" >/dev/null 2>&1; }

target() {
  os=$(uname -s) arch=$(uname -m)
  # A shell running under Rosetta reports Intel on Apple silicon.
  if [ "$os" = Darwin ] && [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ]; then
    arch=arm64
  fi
  case $arch in
    arm64 | aarch64) arch=aarch64 ;;
    x86_64 | amd64) arch=x86_64 ;;
    *) fail "there is no build for $arch processors" ;;
  esac
  case $os in
    Darwin) say "$arch-apple-darwin" ;;
    Linux) say "$arch-unknown-linux-gnu" ;;
    *) fail "there is no build for $os, only for macOS and Linux" ;;
  esac
}

# "releases/latest" leaves out pre-releases, so ask for the newest of all.
# The API limits requests per address, which shared networks can use up. The
# feed does not use the API, but also lists versions that are still being built,
# so take the first one that has its files.
newest() {
  tag=$(curl -fsSL "https://api.github.com/repos/$REPO/releases?per_page=1" 2>/dev/null |
    sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' | head -n 1)
  if [ -z "$tag" ]; then
    for t in $(curl -fsSL "https://github.com/$REPO/releases.atom" |
      sed -n 's|.*/releases/tag/\([^"]*\)".*|\1|p'); do
      if curl -fsSL -o /dev/null "https://github.com/$REPO/releases/download/$t/SHA256SUMS" 2>/dev/null; then
        tag=$t
        break
      fi
    done
  fi
  say "$tag"
}

checksum() {
  if has sha256sum; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d ' ' -f 1
}

main() {
  has curl || fail "curl is needed"
  has tar || fail "tar is needed"

  target=$(target)
  version=${KROAK_VERSION:-$(newest || true)}
  [ -n "$version" ] || fail "could not ask GitHub for the newest version. Try again later, or set KROAK_VERSION"
  version=v${version#v}

  old=$(command -v kroak || true)
  if [ -n "${KROAK_DIR:-}" ]; then
    dir=$KROAK_DIR
  elif [ -n "$old" ]; then
    case $(readlink "$old" || true) in
      *Cellar*) fail "this kroak came from Homebrew. Upgrade it with: brew upgrade brayantcw/tap/kroak" ;;
    esac
    dir=$(dirname "$old")
  elif [ -w /usr/local/bin ]; then
    dir=/usr/local/bin
  else
    dir=$HOME/.local/bin
  fi

  if [ -x "$dir/kroak" ] && [ "$("$dir/kroak" --version 2>/dev/null || true)" = "kroak ${version#v}" ]; then
    say "kroak ${version#v} is already installed in $dir"
    return
  fi

  tmp=$(mktemp -d)
  trap 'rm -rf "$tmp"' EXIT
  trap 'exit 1' HUP INT TERM

  file=kroak-$target.tar.gz
  url=https://github.com/$REPO/releases/download/$version
  say "Downloading kroak ${version#v} for $target"
  curl -fsSL -o "$tmp/$file" "$url/$file" || fail "could not download $url/$file"
  curl -fsSL -o "$tmp/SHA256SUMS" "$url/SHA256SUMS" || fail "could not download the checksums"
  want=$(awk -v f="$file" '$2 == f { print $1 }' "$tmp/SHA256SUMS")
  if [ -z "$want" ] || [ "$(checksum "$tmp/$file")" != "$want" ]; then
    fail "the download does not match its checksum, so nothing was installed"
  fi
  tar -xzf "$tmp/$file" -C "$tmp" kroak
  "$tmp/kroak" --version >/dev/null 2>&1 ||
    fail "this build does not run here, so nothing was installed. Linux needs glibc 2.34 or newer (Ubuntu 22.04, Debian 12)"

  mkdir -p "$dir" 2>/dev/null || true
  sudo=
  if [ ! -w "$dir" ]; then
    has sudo || fail "cannot write to $dir. Set KROAK_DIR to another folder"
    say "$dir needs your password"
    sudo=sudo
  fi
  # Copy next to the old one and swap, so an open kroak keeps working.
  $sudo mkdir -p "$dir"
  $sudo cp "$tmp/kroak" "$dir/.kroak.new"
  $sudo chmod 755 "$dir/.kroak.new"
  $sudo mv -f "$dir/.kroak.new" "$dir/kroak"
  say "Installed kroak ${version#v} in $dir"

  case ":$PATH:" in
    *":$dir:"*) ;;
    *) say "To run it as \"kroak\", add this line to your shell's startup file:"
       say "  export PATH=\"$dir:\$PATH\"" ;;
  esac
}

main
