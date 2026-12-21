#!/bin/sh
# Install lightbox, a terminal review pane for media produced by coding agents.
#
#   curl -sSL https://raw.githubusercontent.com/OAISP/lightbox/main/install.sh | sh
#
# Environment:
#   LIGHTBOX_VERSION        pin a release, e.g. v0.1.0 (default: latest)
#   LIGHTBOX_SKIP_VERIFY=1  install even when the checksum cannot be verified
#   PREFIX                  install directory (default: /usr/local/bin, else ~/.local/bin)
#   LIGHTBOX_NO_SETUP=1     skip offering `lightbox setup` afterwards
#
# This script never invokes sudo.
set -eu

REPO="OAISP/lightbox"
BIN="lightbox"

say() { printf '%s\n' "$*"; }
die() { printf 'error: %s\n' "$*" >&2; exit 1; }

os=$(uname -s | tr '[:upper:]' '[:lower:]')
case "$os" in
  linux|darwin) ;;
  *) die "unsupported OS: $os (on Windows, download lightbox_windows_amd64.zip from https://github.com/${REPO}/releases)" ;;
esac

arch=$(uname -m)
case "$arch" in
  x86_64|amd64)  arch=amd64 ;;
  aarch64|arm64) arch=arm64 ;;
  *) die "unsupported architecture: $arch" ;;
esac

asset="${BIN}_${os}_${arch}.tar.gz"

version="${LIGHTBOX_VERSION:-latest}"
if [ "$version" = "latest" ]; then
  base="https://github.com/${REPO}/releases/latest/download"
else
  base="https://github.com/${REPO}/releases/download/${version}"
fi

if command -v curl >/dev/null 2>&1; then
  fetch() { curl -sSfL "$1" -o "$2"; }
elif command -v wget >/dev/null 2>&1; then
  fetch() { wget -qO "$2" "$1"; }
else
  die "need curl or wget"
fi

tmp=$(mktemp -d)
# shellcheck disable=SC2064
trap "rm -rf '$tmp'" EXIT INT TERM

say "downloading ${BIN} ${version} for ${os}/${arch}"
fetch "${base}/${asset}" "${tmp}/${asset}" || die "download failed: ${base}/${asset}"

unverified="set LIGHTBOX_SKIP_VERIFY=1 to install without verifying"
if [ "${LIGHTBOX_SKIP_VERIFY:-}" = 1 ]; then
  say "warning: LIGHTBOX_SKIP_VERIFY=1, installing without checksum verification"
else
  fetch "${base}/checksums.txt" "${tmp}/checksums.txt" 2>/dev/null ||
    die "could not download checksums.txt; ${unverified}"
  expected=$(grep " ${asset}\$" "${tmp}/checksums.txt" | awk '{print $1}')
  [ -n "$expected" ] || die "checksums.txt has no entry for ${asset}"
  if command -v sha256sum >/dev/null 2>&1; then
    actual=$(sha256sum "${tmp}/${asset}" | awk '{print $1}')
  elif command -v shasum >/dev/null 2>&1; then
    actual=$(shasum -a 256 "${tmp}/${asset}" | awk '{print $1}')
  else
    die "no sha256sum or shasum found; ${unverified}"
  fi
  [ "$actual" = "$expected" ] || die "checksum mismatch for ${asset}
  expected $expected
  got      $actual"
  say "checksum verified"
fi

tar -xzf "${tmp}/${asset}" -C "$tmp" || die "could not extract ${asset}"
[ -f "${tmp}/${BIN}" ] || die "archive did not contain ${BIN}"
chmod +x "${tmp}/${BIN}"

if [ -n "${PREFIX:-}" ]; then
  dest="$PREFIX"
  mkdir -p "$dest" 2>/dev/null || die "cannot create $dest"
  [ -w "$dest" ] || die "$dest is not writable"
elif [ -w /usr/local/bin ]; then
  dest=/usr/local/bin
else
  dest="$HOME/.local/bin"
  mkdir -p "$dest"
  say "note: /usr/local/bin is not writable, installing to $dest"
fi

mv "${tmp}/${BIN}" "${dest}/${BIN}"
say "installed $("${dest}/${BIN}" --version) to ${dest}/${BIN}"

case ":${PATH}:" in
  *":${dest}:"*) ;;
  *) say ""
     say "  ${dest} is not on your PATH. Add it:"
     say "    export PATH=\"${dest}:\$PATH\"" ;;
esac

command -v ffmpeg >/dev/null 2>&1 || say "note: install ffmpeg to review video"
say ""
# Under `curl | sh` stdin is the script, so setup asks on the terminal itself.
if [ -t 1 ] && [ -r /dev/tty ] && [ -z "${LIGHTBOX_NO_SETUP:-}" ]; then
  "${dest}/${BIN}" setup < /dev/tty || true
else
  say "next: run \`${BIN} setup\` to connect Claude Code, Codex or pi"
fi
