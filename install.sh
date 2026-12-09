#!/usr/bin/env bash
# aixodia installer — one line:
#
#   curl -fsSL https://raw.githubusercontent.com/Tulipskun/aixodia-engine/main/install.sh | bash
#
# (run with sudo to install to /usr/local/bin; without sudo it installs to
#  ~/.local/bin)
#
# Installs:
#   aixodia-engine  the engine binary (it serves this machine's LAN address)
#   aixodia         the detached launcher (start / stop / status / logs / pair)
#
# Nothing here needs a Cloudflare account. The person who may use the engine is
# the GitHub account `gh` is signed in as; `aixodia start` records it once and
# `aixodia pair` prints a one-time link for a browser on the same network.
#
# cloudflared is still fetched when the machine has none, because the optional
# P2P/backup paths use it; an install without it is a complete install and the
# engine never requires it.
#
# Updating is the same command again: it replaces the files and stops there.
# A running engine picks the new build up in place with `aixodia update`, which
# signals it to exec itself (same pid, session intact).
set -euo pipefail

REPO_SLUG="Tulipskun/aixodia-engine"
REF="main"
RAW_BASE="https://raw.githubusercontent.com/$REPO_SLUG/$REF"

# An optional first argument overrides the install prefix (used by tests). In
# normal use the prefix is chosen from the invoking user.
if [ -n "${1:-}" ]; then
  PREFIX="$1"
elif [ "$(id -u)" -eq 0 ]; then
  PREFIX="/usr/local/bin"
else
  PREFIX="$HOME/.local/bin"
fi

log() { printf '==> %s\n' "$*"; }
die() { printf 'install: %s\n' "$*" >&2; exit 1; }

command -v curl >/dev/null 2>&1 || die "curl is required"

mkdir -p "$(dirname "$PREFIX")" 2>/dev/null || true

# Writing to /usr/local/bin needs root; a writable prefix (tests, custom
# installs) does not.
if [ "$(id -u)" -ne 0 ] && [ ! -w "$PREFIX" ] && [ ! -w "$(dirname "$PREFIX")" ]; then
  die "needs root to write $PREFIX — run it as: curl -fsSL <url> | sudo bash"
fi

os="$(uname -s)"
arch="$(uname -m)"
case "$os/$arch" in
  Linux/x86_64) PLATFORM=linux-amd64 ;;
  Linux/aarch64 | Linux/arm64) PLATFORM=linux-arm64 ;;
  *) die "unsupported platform: $os/$arch (only Linux x86_64 and arm64 builds are published)" ;;
esac

ENGINE_URL="https://github.com/$REPO_SLUG/releases/download/engine-latest/aixodia-engine-$PLATFORM"
CLOUDFLARED_URL="https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-$PLATFORM"

mkdir -p "$PREFIX"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# fetch <url> <dest> — downloads to a temp name and moves it into place, so a
# binary that is currently running can still be replaced.
fetch() {
  local url="$1" dest="$2"
  log "download $(basename "$dest")"
  curl -fsSL --retry 3 --retry-delay 2 -o "$TMP/download" "$url" \
    || die "cannot download $url"
  chmod +x "$TMP/download"
  mv -f "$TMP/download" "$dest"
}

# engine_can_load <binary> — false when a shared library it needs is missing.
engine_can_load() {
  ! ldd "$1" 2>/dev/null | grep -q "not found"
}

# engine_reason <binary> — why this binary does not load here, in one line.
engine_reason() {
  local needed host missing
  needed="$(glibc_required "$1")"
  host="$(glibc_host)"
  if [ -n "$needed" ] && [ -n "$host" ] &&
    [ "$(printf '%s\n%s\n' "$needed" "$host" | sort -V | tail -1)" != "$host" ]; then
    echo "it needs glibc $needed and this host has $host"
    return
  fi
  missing="$(ldd "$1" 2>/dev/null | grep "not found" | head -3 | tr -s ' ' | tr '\n' ' ')"
  echo "a shared library is missing: ${missing:-unknown}"
}

# glibc_required <binary> — the newest GLIBC_x.y the binary asks the loader for,
# or nothing. A minimal host may have none of these tools, and an installer that
# died because `objdump` was absent would be worse than one that says nothing.
glibc_required() {
  command -v objdump >/dev/null 2>&1 || command -v readelf >/dev/null 2>&1 || return 0
  { objdump -T "$1" 2>/dev/null || readelf -sW "$1" 2>/dev/null; } 2>/dev/null |
    grep -oE 'GLIBC_[0-9]+\.[0-9]+' 2>/dev/null | sed 's/GLIBC_//' |
    sort -uV 2>/dev/null | tail -1 || true
}

# glibc_host — the glibc this machine runs.
glibc_host() {
  { ldd --version 2>/dev/null || getconf GNU_LIBC_VERSION 2>/dev/null; } 2>/dev/null |
    grep -oE '[0-9]+\.[0-9]+' 2>/dev/null | head -1 || true
}

fetch "$ENGINE_URL" "$PREFIX/aixodia-engine"
# The pane asks the host for nothing — it is a compositor the engine owns — so
# the only thing that can stop this binary loading is the C library it was built
# against, and no package fixes a host older than the build.
if ! engine_can_load "$PREFIX/aixodia-engine"; then
  die "the engine cannot load on this host: $(engine_reason "$PREFIX/aixodia-engine")"
fi
fetch "$RAW_BASE/aixodia" "$PREFIX/aixodia"

if command -v cloudflared >/dev/null 2>&1; then
  log "cloudflared already installed, keeping it"
else
  fetch "$CLOUDFLARED_URL" "$PREFIX/cloudflared" || log "cloudflared not installed (optional)"
fi

log "installed: $PREFIX/aixodia-engine $PREFIX/aixodia"
echo
echo "Start it with:"
echo "  aixodia start          # records the GitHub account gh is signed in as"
echo "  aixodia pair           # prints a one-time link for a browser on your LAN"

# An unattended host — a chroot with no init, Termux, a container — has nothing
# to keep the engine up. When the operator is here at install time, this is the
# one moment the owner can be recorded safely, so asking again would be the
# wrong default. A missing `gh` is not fatal: the startup just says no owner
# is recorded and pairing stays closed until one is.
if [ -t 0 ] && command -v gh >/dev/null 2>&1; then
  echo
  if "$PREFIX/aixodia" autostart on; then
    echo "aixodia: the engine will also start whenever a shell opens"
  else
    echo "aixodia: could not set up autostart; run 'aixodia autostart on' yourself" >&2
  fi
fi
