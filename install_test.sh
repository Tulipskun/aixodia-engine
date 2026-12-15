#!/usr/bin/env bash
# Tests for install. Run: bash install_test.sh
# Downloads are served by a fake curl, so nothing touches the network and
# nothing is written outside a temp prefix.
set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
fails=0
pass() { echo "ok   - $1"; }
fail() { echo "FAIL - $1"; fails=$((fails + 1)); }

# Isolate PATH from programs installed on the host (especially cloudflared), so
# the fresh-install test always exercises the download path deterministically.
test_path() {
  local fakecurl="$1" path cmd source
  path="$(mktemp -d)"
  for cmd in bash uname id dirname mkdir mktemp chmod mv rm basename sha256sum; do
    source="$(command -v "$cmd" || true)"
    [ -n "$source" ] && ln -s "$source" "$path/$cmd"
  done
  ln -s "$fakecurl/curl" "$path/curl"
  printf '%s\n' "$path"
}

# --- fresh install drops the binaries and the tunnel helper in the prefix ----
prefix=$(mktemp -d)
fakecurl=$(mktemp -d)
cat > "$fakecurl/curl" <<'FAKE'
#!/usr/bin/env bash
# stand-in curl: writes a dummy loadable binary and succeeds; the .sha256
# sidecar request answers with that binary's real digest.
out=""; url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
BIN=$'#!/bin/sh\nexit 0'
case "$url" in
  *.sha256) h=$(printf '%s\n' "$BIN" | sha256sum); printf '%s  aixodia\n' "${h%% *}" ;;
  *) [ -n "$out" ] && printf '%s\n' "$BIN" > "$out" ;;
esac
FAKE
chmod +x "$fakecurl/curl"
testbin="$(test_path "$fakecurl")"
out=$(PATH="$testbin" bash "$HERE/install" -y "$prefix" 2>&1); rc=$?
if [ "$rc" -eq 0 ]; then
  pass "install exits 0"
else
  fail "install rc=$rc ($out)"
fi
for f in aixodia; do
  if [ -x "$prefix/$f" ]; then
    pass "installed $f (executable)"
  else
    fail "missing or not executable: $prefix/$f"
  fi
done

# --- a failed download fails the install ------------------------------------
prefix=$(mktemp -d)
fakecurl=$(mktemp -d)
cat > "$fakecurl/curl" <<'FAKE'
#!/usr/bin/env bash
# stand-in curl: always fails
die() { printf 'curl: %s\n' "$*" >&2; exit 1; }
die "simulated failure"
FAKE
chmod +x "$fakecurl/curl"
testbin="$(test_path "$fakecurl")"
out=$(PATH="$testbin" bash "$HERE/install" -y "$prefix" 2>&1); rc=$?
if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -qi "cannot download"; then
  pass "a failed download fails loudly"
else
  fail "failed download (rc=$rc, out=$out)"
fi

# --- downloads match the host architecture ----------------------------------
record=$(mktemp)
fakecurl=$(mktemp -d)
cat > "$fakecurl/curl" <<'FAKE'
#!/usr/bin/env bash
# stand-in curl: records the requested url and writes a dummy file
out=""; url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
printf '%s\n' "$url" >> "${RECORD:?}"
BIN=$'#!/bin/sh\nexit 0'
case "$url" in
  *.sha256) h=$(printf '%s\n' "$BIN" | sha256sum); printf '%s  aixodia\n' "${h%% *}" ;;
  *) [ -n "$out" ] && printf '%s\n' "$BIN" > "$out" ;;
esac
FAKE
chmod +x "$fakecurl/curl"
testbin="$(test_path "$fakecurl")"
want=amd64
case "$(uname -m)" in aarch64|arm64) want=arm64 ;; esac
prefix=$(mktemp -d)
PATH="$testbin" RECORD="$record" bash "$HERE/install" -y "$prefix" >/dev/null 2>&1
if grep -q "aixodia-engine-linux-$want" "$record"; then
  pass "engine download matches the host arch ($want)"
else
  fail "engine url for $want: $(tr '\n' ' ' < "$record")"
fi
if ! grep -q "cloudflared" "$record"; then
  pass "the installer downloads no cloudflared (the binary fetches it when a tunnel needs it)"
else
  fail "installer still downloads cloudflared: $(tr '\n' ' ' < "$record")"
fi

# --- the install starts the engine, rather than leaving two files on disk ---
prefix=$(mktemp -d)
fakecurl=$(mktemp -d)
startrec=$(mktemp)
cat > "$fakecurl/curl" <<'FAKE'
#!/usr/bin/env bash
# stand-in curl: writes a recording launcher for aixodia, a dummy binary for
# everything else, so the install's own `start` call can be observed.
out=""; url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
BIN=$'#!/bin/sh\nprintf "%s\\n" "$*" >> "$RECORD"'
case "$url" in
  *.sha256) h=$(printf '%s\n' "$BIN" | sha256sum); printf '%s  aixodia\n' "${h%% *}" ;;
  *aixodia-engine-linux-*) [ -n "$out" ] && printf '%s\n' "$BIN" > "$out" ;;
  *) [ -n "$out" ] && printf 'x\n' > "$out" ;;
esac
FAKE
chmod +x "$fakecurl/curl"
testbin="$(test_path "$fakecurl")"
PATH="$testbin" RECORD="$startrec" bash "$HERE/install" -y "$prefix" >/dev/null 2>&1
if grep -q "^start" "$startrec" 2>/dev/null; then
  pass "the install starts the engine it installed"
else
  fail "install did not call start (record: $(tr '\n' ' ' < "$startrec" 2>/dev/null))"
fi

# A start that fails must not fail the install: the files are already in place,
# and the host may simply have no gh or a busy port.
prefix=$(mktemp -d)
fakecurl=$(mktemp -d)
cat > "$fakecurl/curl" <<'FAKE'
#!/usr/bin/env bash
out=""; url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
BIN=$'#!/bin/sh\nif [ "$1" = start ]; then exit 1; fi\nexit 0'
case "$url" in
  *.sha256) h=$(printf '%s\n' "$BIN" | sha256sum); printf '%s  aixodia\n' "${h%% *}" ;;
  *aixodia-engine-linux-*) [ -n "$out" ] && printf '%s\n' "$BIN" > "$out" ;;
  *) [ -n "$out" ] && printf 'x\n' > "$out" ;;
esac
FAKE
chmod +x "$fakecurl/curl"
testbin="$(test_path "$fakecurl")"
out=$(PATH="$testbin" bash "$HERE/install" -y "$prefix" 2>&1); rc=$?
if [ "$rc" -eq 0 ] && printf '%s' "$out" | grep -q "did not start"; then
  pass "a failed start is reported without failing the install"
else
  fail "failed start handling (rc=$rc, out=$out)"
fi

# --- a non-root install makes ~/.local/bin reachable ---------------------
# That directory is not on PATH on a bare image, so an install that stops at the
# files leaves every command needing its full path — and leaves cron and systemd,
# which read no shell configuration, told the engine binary is missing.
fakehome=$(mktemp -d)
prefix="$fakehome/.local/bin"
fakecurl=$(mktemp -d)
cat > "$fakecurl/curl" <<'FAKE'
#!/usr/bin/env bash
out=""; url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
BIN=$'#!/bin/sh\nexit 0'
case "$url" in
  *.sha256) h=$(printf '%s\n' "$BIN" | sha256sum); printf '%s  aixodia\n' "${h%% *}" ;;
  *) [ -n "$out" ] && printf '%s\n' "$BIN" > "$out" ;;
esac
FAKE
chmod +x "$fakecurl/curl"
testbin="$(test_path "$fakecurl")"
PATH="$testbin" HOME="$fakehome" SHELL=/bin/bash bash "$HERE/install" -y "$prefix" >/dev/null 2>&1
if grep -qF "export PATH=\"$prefix:\$PATH\"" "$fakehome/.bashrc" 2>/dev/null &&
  grep -qF "export PATH=\"$prefix:\$PATH\"" "$fakehome/.profile" 2>/dev/null; then
  pass "the default prefix is added to PATH for the next shell"
else
  fail "PATH line missing from the fake home's shell files"
fi
# Running it again must not stack the line.
PATH="$testbin" HOME="$fakehome" SHELL=/bin/bash bash "$HERE/install" -y "$prefix" >/dev/null 2>&1
if [ "$(grep -cF "export PATH=\"$prefix:\$PATH\"" "$fakehome/.bashrc")" -eq 1 ]; then
  pass "reinstalling does not duplicate the PATH line"
else
  fail "PATH line duplicated by a second install"
fi
# A prefix chosen by the operator is not theirs to edit.
otherprefix=$(mktemp -d)
PATH="$testbin" HOME="$fakehome" SHELL=/bin/bash bash "$HERE/install" -y "$otherprefix" >/dev/null 2>&1
if grep -qF "$otherprefix" "$fakehome/.bashrc" 2>/dev/null; then
  fail "a custom prefix was written into PATH"
else
  pass "a custom prefix leaves PATH alone"
fi

# --- a terminal gets the in-place progress bar; a pipe stays quiet ----------
prefix=$(mktemp -d)
fakecurl=$(mktemp -d)
argrec=$(mktemp)
cat > "$fakecurl/curl" <<'FAKE'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${RECORD:?}"
out=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -*) shift ;;
    *) shift ;;
  esac
done
BIN=$'#!/bin/sh\nexit 0'
case "$*" in
  *.sha256*) h=$(printf '%s\n' "$BIN" | sha256sum); printf '%s  aixodia\n' "${h%% *}" ;;
  *) [ -n "$out" ] && printf '%s\n' "$BIN" > "$out" ;;
esac
exit 0
FAKE
chmod +x "$fakecurl/curl"
testbin="$(test_path "$fakecurl")"
RECORD="$argrec" PATH="$testbin:$PATH" script -qec "bash '$HERE/install' '$prefix'" /dev/null >/dev/null 2>&1
if grep -q -- "--progress-bar" "$argrec"; then
  pass "a terminal stderr gets curl's in-place progress bar"
else
  fail "no progress bar under a tty (args: $(tr '\n' ' ' <"$argrec"))"
fi
: > "$argrec"
PATH="$testbin" RECORD="$argrec" bash "$HERE/install" -y "$prefix" >/dev/null 2>&1
if grep -q -- "--progress-bar" "$argrec"; then
  fail "a redirected stderr still asked curl for a progress bar"
else
  pass "a redirected stderr stays quiet"
fi

# --- a tampered download is refused and removed --------------------------------
prefix=$(mktemp -d)
fakecurl=$(mktemp -d)
cat > "$fakecurl/curl" <<'FAKE'
#!/usr/bin/env bash
out=""; url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -*) shift ;;
    *) url="$1"; shift ;;
  esac
done
case "$url" in
  *.sha256) printf '0000000000000000000000000000000000000000000000000000000000000000  aixodia\n' ;;
  *) [ -n "$out" ] && printf '#!/bin/sh\nexit 0\n' > "$out" ;;
esac
FAKE
chmod +x "$fakecurl/curl"
testbin="$(test_path "$fakecurl")"
out=$(PATH="$testbin" bash "$HERE/install" -y "$prefix" 2>&1); rc=$?
if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -q "failed its sha256 check" && [ ! -e "$prefix/aixodia" ]; then
  pass "a download failing its sha256 check is refused and removed"
else
  fail "tampered download (rc=$rc, out=$out, exists=$([ -e "$prefix/aixodia" ] && echo yes || echo no))"
fi

# --- an unknown option is an error, not a prefix --------------------------------
out=$(bash "$HERE/install" --bogus 2>&1); rc=$?
if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -q "unknown option"; then
  pass "an unknown option fails instead of becoming the prefix"
else
  fail "unknown option (rc=$rc, out=$out)"
fi

echo
if [ "$fails" -eq 0 ]; then
  echo "all installer tests passed"
else
  echo "$fails installer test(s) failed"
  exit 1
fi
