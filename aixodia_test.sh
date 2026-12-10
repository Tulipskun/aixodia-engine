#!/usr/bin/env bash
# Launcher tests: detached start. Run: bash aixodia_test.sh
set -u

HERE="$(cd "$(dirname "$0")" && pwd)"
LAUNCHER="$HERE/aixodia"
# Nothing listens here, so healthz fails at once instead of timing out.
DEAD_URL="http://127.0.0.1:1"
# curl reads a file over the file:// scheme, so a stub engine can answer healthz
# by publishing its own pid, the way the real engine publishes its JSON body.
fails=0
pass() { echo "ok   - $1"; }
fail() { echo "FAIL - $1"; fails=$((fails + 1)); }

tmpdir() { mktemp -d; }

make_gh() {
  mkdir -p "$1"
  cat > "$1/gh" <<'GH'
#!/usr/bin/env bash
# The login the launcher asks gh for. GH_FAKE_LOGIN is set by the tests that
# care which account owns the engine; a test that wants "not signed in" leaves
# it empty and gh exits non-zero, as the real one does. Every call that touches
# GitHub is written down in GH_LOG so a test can assert what was published.
if [ -n "${GH_LOG:-}" ]; then printf '%s\n' "$*" >> "$GH_LOG"; fi
case "$1" in
  api) [ -n "${GH_FAKE_LOGIN:-}" ] || exit 1; printf '%s\n' "$GH_FAKE_LOGIN" ;;
  auth)
    if [ "${2:-}" = "status" ]; then
      [ -n "${GH_FAKE_LOGIN:-}" ] || exit 1
      printf 'github.com\n  \u2713 Logged in to github.com account %s (GH_TOKEN)\n' "$GH_FAKE_LOGIN" >&2
      if [ "${GH_FAKE_REPO_SCOPE:-1}" = "1" ]; then
        printf "  - Token scopes: 'gist', 'repo', 'workflow'\n" >&2
      else
        printf "  - Token scopes: 'gist'\n" >&2
      fi
      exit 0
    fi
    # `gh auth login`: accepted, so the caller can ask for the login again. The
    # real command asks for the scope the rendezvous needs; GH_LOG records it.
    printf 'aixodia-test: gh auth login accepted\n'
    exit 0 ;;
  repo)
    # `gh repo create` — an existing repository is a failed create.
    if [ "${GH_FAKE_REPO_EXISTS:-0}" = "1" ]; then
      echo "GraphQL: Name already exists on this account (createRepository)" >&2
      exit 1
    fi
    printf 'https://github.com/%s\n' "${4:-owner/repo}"
    exit 0 ;;
  variable)
    [ -n "${GH_FAKE_LOGIN:-}" ] || exit 1
    exit 0 ;;
esac
GH
  chmod +x "$1/gh"
}

# A stub engine that records its environment and leaves with a distinct status.
make_engine() {
  cat > "$1" <<'STUB'
#!/usr/bin/env bash
if [ "$#" -gt 0 ] && [ "$1" = "update" ]; then
  echo "installed the build published"
  exit 0
fi
printf '%s\n' "$$" > "$ENGINE_PID_FILE"
printf '%s\n' "$PWD" > "$ENGINE_CWD_FILE"
printf '%s\n' "$PWD" > "$ENGINE_HOME_FILE"
env | grep -E '^(AIXODIA_|AGENT_ROUTER_UA=|HF_TOKEN=|AUTH_WORKER_URL=|AUTH_SYNC_SECRET=|ACCESS_TEAM_DOMAIN=|ACCESS_APP_AUD=|ALLOWED_ORIGINS=|ALLOWED_GITHUB_USERS=|GITHUB_CLIENT_ID=|GITHUB_CLIENT_SECRET=|GITHUB_REDIRECT_URI=)' > "$ENGINE_ENV_FILE" || true
echo "engine stdout: redirected"
echo "engine stderr: redirected" >&2
exit 37
STUB
  chmod +x "$1"
}

# A stub engine that stays up until it is asked to leave, the way the real
# engine runs until SIGTERM, and answers healthz with its own pid.
make_resident_engine() {
  cat > "$1" <<'STUB'
#!/usr/bin/env bash
# `update` and `publish` are one-shot commands, not a boot: a start that ran
# the update check against this stub must not make it serve forever.
case "${1:-}" in
  update) echo "already the published build"; exit 0 ;;
  publish) printf 'fake publish called for %s\n' "${AIXODIA_STATE_DIR:-}"; exit 0 ;;
esac
mkdir -p "$(dirname "$ENGINE_HEALTH_FILE")"
printf '%s\n' "$$" > "$ENGINE_PID_FILE"
printf '%s\n' "$PWD" > "$ENGINE_CWD_FILE"
printf '%s\n' "$PWD" > "$ENGINE_HOME_FILE"
env | grep -E '^(AIXODIA_|AGENT_ROUTER_UA=|HF_TOKEN=|AUTH_WORKER_URL=|AUTH_SYNC_SECRET=|ACCESS_TEAM_DOMAIN=|ACCESS_APP_AUD=|ALLOWED_ORIGINS=|ALLOWED_GITHUB_USERS=|GITHUB_CLIENT_ID=|GITHUB_CLIENT_SECRET=|GITHUB_REDIRECT_URI=)' > "$ENGINE_ENV_FILE" || true
# A gateway test asks the stub to leave the address a real cloudflared would
# have printed; a LAN start never sets this and never writes the file.
if [ -n "${ENGINE_GATEWAY_URL:-}" ]; then
  printf '%s\n' "$ENGINE_GATEWAY_URL" > "$AIXODIA_STATE_DIR/gateway.url"
fi
printf '{"pid":%s,"status":"ok"}\n' "$$" > "$ENGINE_HEALTH_FILE"
echo "engine boot: detached"
trap 'rm -f "$ENGINE_HEALTH_FILE"; echo "engine stopped cleanly" > "$ENGINE_STOP_FILE"; exit 0' TERM
# A retired generation leaves this marker in the same state directory; the next
# engine must not read it as an order to leave.
rm -f "$ENGINE_STOP_FILE"
while [ ! -e "$ENGINE_STOP_FILE" ]; do sleep 0.1; done
STUB
  chmod +x "$1"
}

setup() {
  home=$(tmpdir)
  fakebin=$(tmpdir)
  bin="$fakebin/aixodia-engine"
  TEST_URL="$DEAD_URL"
  make_gh "$fakebin"
  # The gateway command checks for cloudflared before it writes a tunnel
  # choice. A stand-in makes the check pass without depending on what the host
  # has installed; the engine stub never runs it.
  printf '#!/bin/sh\nexit 0\n' > "$fakebin/cloudflared"
  chmod +x "$fakebin/cloudflared"
  GH_FAKE_LOGIN=OWNER
  export GH_FAKE_LOGIN
}

wait_for_file() {
  for _ in $(seq 1 100); do
    [ -s "$1" ] && return 0
    sleep 0.05
  done
  return 1
}

wait_gone() {
  for _ in $(seq 1 100); do
    kill -0 "$1" 2>/dev/null || return 0
    sleep 0.05
  done
  return 1
}

# The tests never install anything: `start` would otherwise reach for the package
# manager, which is a different machine's business and not a test's.
export AIXODIA_SKIP_DEPENDENCIES=1

run_launcher() {
  GH_FAKE_LOGIN="${GH_FAKE_LOGIN:-OWNER}" \
    AIXODIA_HOME="$home/state" AIXODIA_ENGINE_BIN="$bin" \
    AIXODIA_LOCAL_URL="${TEST_URL:-$DEAD_URL}" AIXODIA_START_WAIT="${START_WAIT:-3}" \
    PATH="$fakebin:$PATH" \
    ENGINE_PID_FILE="$home/pid" ENGINE_CWD_FILE="$home/cwd" \
    ENGINE_HEALTH_FILE="$home/hz/healthz" \
    ENGINE_HOME_FILE="$home/engine-home" ENGINE_ENV_FILE="$home/engine-env" \
    ENGINE_STOP_FILE="$home/stopped" bash "$LAUNCHER" "$@"
}

# healthz appends /healthz to the base URL, so the stub publishes under it.
live_url() { TEST_URL="file://$home/hz"; }
dead_url() { TEST_URL="$DEAD_URL"; }

stop_engine() {
  local pid="$1"
  [ -n "$pid" ] || return 0
  run_launcher stop >/dev/null 2>&1
  wait_gone "$pid" || fail "test engine $pid outlived stop"
}

# A death has to be written down: the engine once vanished with nothing in its
# log, and no exit status to say whether it was killed or crashed. Stopping it is
# a death with a known cause, which is the one this can test.
report_death() {
  local log="$home/state/engine.log"
  local waited=0
  while [ "$waited" -lt 50 ]; do
    if grep -q "engine exited with status" "$log" 2>/dev/null; then
      pass "the engine's death is written to its log"
      return 0
    fi
    sleep 0.1
    waited=$((waited + 1))
  done
  fail "no exit status in the log (last lines: $(tail -2 "$log" 2>/dev/null | tr '\n' ' '))"
}

# A loader error is a missing package, not a crash: a host without X cannot load
# an engine built with the screen pane, and the answer is the package name, not
# the last twenty log lines on their own.
setup
bin="$fakebin/aixodia-engine"
cat > "$bin" <<'STUB'
#!/usr/bin/env bash
echo "/usr/local/bin/aixodia-engine: error while loading shared libraries: libX11.so.6: cannot open shared object file: No such file or directory" >&2
exit 127
STUB
chmod +x "$bin"
out_file="$home/out"
env AIXODIA_HOME="$home/state" AIXODIA_ENGINE_BIN="$bin" \
  AIXODIA_LOCAL_URL="$DEAD_URL" PATH="$fakebin:$PATH" \
  ENGINE_PID_FILE="$home/pid" ENGINE_CWD_FILE="$home/cwd" \
  ENGINE_HOME_FILE="$home/engine-home" ENGINE_STOP_FILE="$home/stopped" \
  bash "$LAUNCHER" start >"$out_file" 2>&1
if grep -q "could not load a library it needs" "$out_file"; then
  pass "a loader error is explained instead of being called a crash"
else
  fail "a loader error is not explained (output=$(tr '\n' ' ' < "$out_file"))"
fi

# Bare is not start: typing the command alone must not bring an engine up by
# accident — `aixodia start` is the only spelling that starts one.
setup
bin="$fakebin/aixodia-engine"
make_engine "$bin"
out=$(run_launcher 2>&1); rc=$?
if [ "$rc" -eq 0 ] && printf '%s' "$out" | grep -q "usage: aixodia <command>" && [ ! -e "$home/pid" ]; then
  pass "bare aixodia prints usage and starts nothing"
else
  fail "bare aixodia did not just print usage (rc=$rc, pid_file=$(cat "$home/pid" 2>/dev/null), output=$(printf '%s' "$out" | head -c 200))"
fi

# No Cloudflare token is required any more: the engine starts, and the owner is
# recorded from `gh` so a pairing link has someone to let in.
setup
bin="$fakebin/aixodia-engine"
make_engine "$bin"
out_file="$home/out"
env -u CF_TOKEN AIXODIA_HOME="$home/state" AIXODIA_ENGINE_BIN="$bin" \
  AIXODIA_LOCAL_URL="$DEAD_URL" PATH="$fakebin:$PATH" \
  ENGINE_PID_FILE="$home/pid" ENGINE_CWD_FILE="$home/cwd" \
  ENGINE_HOME_FILE="$home/engine-home" ENGINE_STOP_FILE="$home/stopped" \
  bash "$LAUNCHER" start >"$out_file" 2>&1
rc=$?
if [ -e "$home/state/owner.json" ] &&
   grep -q '"login":"OWNER"' "$home/state/owner.json"; then
  pass "start records the GitHub owner without a Cloudflare token"
else
  fail "owner not recorded (rc=$rc, file=$(cat "$home/state/owner.json" 2>/dev/null), output=$(cat "$out_file"))"
fi
if [ -e "$home/pid" ] && ! grep -q "CF_TOKEN is not set" "$out_file"; then
  pass "start needs no CF_TOKEN"
else
  fail "start still demands CF_TOKEN (output=$(cat "$out_file"))"
fi

# An unreachable GitHub CLI must not stop the engine: the owner is missing and
# the boot says so, but nothing blocks.
setup
bin="$fakebin/aixodia-engine"
make_engine "$bin"
out_file="$home/out"
env -u CF_TOKEN GH_FAKE_LOGIN= AIXODIA_HOME="$home/state" AIXODIA_ENGINE_BIN="$bin" \
  AIXODIA_LOCAL_URL="$DEAD_URL" PATH="$fakebin:/usr/bin:/bin" \
  AIXODIA_SKIP_DEPENDENCIES=1 \
  ENGINE_PID_FILE="$home/pid" ENGINE_CWD_FILE="$home/cwd" \
  ENGINE_HOME_FILE="$home/engine-home" ENGINE_STOP_FILE="$home/stopped" \
  bash "$LAUNCHER" start >"$out_file" 2>&1
rc=$?
# The start itself may still fail (the stub engine exits); what must not happen
# is a demand for a Cloudflare token or a crash before the engine is tried.
if grep -q "no GitHub owner recorded" "$out_file" && ! grep -q "CF_TOKEN is not set" "$out_file"; then
  pass "an unsigned gh still starts the engine and says no owner is recorded"
else
  fail "an unsigned gh is not explained (rc=$rc, output=$(cat "$out_file"))"
fi

# start detaches: the launcher returns while the engine keeps running in its own
# session with no terminal, inside AIXODIA_HOME, logging to a file.
setup
bin="$fakebin/aixodia-engine"
make_resident_engine "$bin"
live_url
out_file="$home/out"
run_launcher start >"$out_file" 2>&1
rc=$?
if [ "$rc" -eq 0 ]; then
  pass "start returns without waiting for the engine"
else
  fail "start blocked or failed (rc=$rc, output=$(cat "$out_file"))"
fi
engine_pid=""
if wait_for_file "$home/pid"; then
  engine_pid="$(cat "$home/pid")"
  if kill -0 "$engine_pid" 2>/dev/null; then
    pass "engine survives after the launcher exits"
  else
    fail "engine died with the launcher (pid $engine_pid)"
  fi
  read -r engine_ppid engine_sid engine_tty < <(ps -o ppid=,sid=,tty= -p "$engine_pid" 2>/dev/null | tr -s ' ')
  # The engine's parent is the supervisor whose only job is to write down how it
  # ended — a launcher that exec'd the engine could not: the process able to say
  # "exited with status 137" had replaced itself with the one that died. What
  # still matters is that the parent is not the shell that ran the launcher, so a
  # closed terminal takes nothing with it.
  if [ "$engine_ppid" != "$$" ] && [ "$engine_ppid" != "1" ]; then
    pass "detached engine is not the launcher's child"
  else
    fail "detached engine still parented (ppid=$engine_ppid)"
  fi
  if [ "$engine_sid" = "$engine_pid" ] && [ "$engine_tty" = "?" ]; then
    pass "detached engine owns a session with no controlling terminal"
  else
    fail "detached engine session/tty (sid=$engine_sid pid=$engine_pid tty=$engine_tty)"
  fi
  if [ "$(cat "$home/cwd" 2>/dev/null || true)" = "$home/state" ] &&
     [ "$(cat "$home/engine-home" 2>/dev/null || true)" = "$home/state" ]; then
    pass "engine starts inside the local state directory"
  else
    fail "engine working directory/state path mismatch (cwd=$(cat "$home/cwd" 2>/dev/null))"
  fi
  leaked="$(grep -vE '^AIXODIA_(STATE_DIR|BIND)=' "$home/engine-env" 2>/dev/null || true)"
  if [ -z "$leaked" ]; then
    pass "application configuration environment variables are not inherited by the engine"
  else
    fail "application configuration variables leaked into the engine (env=$leaked)"
  fi
  if grep -q "engine boot: detached" "$home/state/engine.log" 2>/dev/null; then
    pass "engine output is redirected to AIXODIA_HOME/engine.log"
  else
    fail "engine log missing (log=$(cat "$home/state/engine.log" 2>/dev/null))"
  fi
  if ! grep -q "engine boot: detached" "$out_file" &&
     grep -q "engine running (pid $engine_pid)" "$out_file"; then
    pass "launcher reports the engine pid and does not forward its output"
  else
    fail "launcher reporting wrong (output=$(cat "$out_file"))"
  fi
  if [ "$(cat "$home/state/aixodia.pid" 2>/dev/null || true)" = "$engine_pid" ]; then
    pass "AIXODIA_HOME/aixodia.pid holds the engine pid"
  else
    fail "pid file missing or wrong (file=$(cat "$home/state/aixodia.pid" 2>/dev/null))"
  fi
else
  fail "detached engine never started (output=$(cat "$out_file"))"
fi

# stop signals the detached engine, waits for it, and clears the pid file.
if [ -n "$engine_pid" ]; then
  out_file="$home/stop"
  run_launcher stop >"$out_file" 2>&1
  rc=$?
  if [ "$rc" -eq 0 ] && grep -q "engine stopped (pid $engine_pid" "$out_file"; then
    pass "stop reports the pid it terminated"
  else
    fail "stop reporting (rc=$rc, output=$(cat "$out_file"))"
  fi
  if wait_gone "$engine_pid"; then
    pass "stop waits for the engine to leave"
  else
    fail "engine still alive after stop (pid $engine_pid)"
  fi
  if [ -e "$home/stopped" ]; then
    pass "engine received SIGTERM"
  else
    fail "engine never saw SIGTERM"
  fi
  if [ ! -e "$home/state/aixodia.pid" ]; then
    pass "stop removes the pid file"
  else
    fail "stale pid file left behind"
  fi
fi

# status without an engine fails and names the pid file it found.
setup
bin="$fakebin/aixodia-engine"
make_engine "$bin"
mkdir -p "$home/state"
printf '424242\n' > "$home/state/aixodia.pid"
out=$(run_launcher status 2>&1)
rc=$?
if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -q "engine is not running; .*aixodia.pid names pid 424242"; then
  pass "status explains a dead engine and its pid file"
else
  fail "status while stopped (rc=$rc, output=$out)"
fi

# A pid file left by an unrelated process must never be signalled.
setup
bin="$fakebin/aixodia-engine"
make_resident_engine "$bin"
live_url
mkdir -p "$home/state"
sleep 120 &
squatter=$!
printf '%s\n' "$squatter" > "$home/state/aixodia.pid"
out_file="$home/out"
run_launcher start >"$out_file" 2>&1
rc=$?
if [ "$rc" -eq 0 ] && kill -0 "$squatter" 2>/dev/null; then
  pass "start refuses to signal a pid that is not the engine"
else
  fail "foreign pid was treated as the engine (rc=$rc, alive=$(kill -0 "$squatter" 2>/dev/null && echo yes || echo no), output=$(cat "$out_file"))"
fi
new_pid=""
if wait_for_file "$home/pid"; then
  new_pid="$(cat "$home/pid")"
  if [ -n "$new_pid" ] && [ "$new_pid" != "$squatter" ] && kill -0 "$new_pid" 2>/dev/null; then
    pass "start proceeds with a fresh engine after ignoring the stale pid"
  else
    fail "no fresh engine after a stale pid file (pid=$new_pid)"
  fi
else
  fail "engine never recorded a pid after a stale pid file"
fi
kill "$squatter" 2>/dev/null || true
wait "$squatter" 2>/dev/null
stop_engine "$new_pid"
report_death

# A second start takes over an engine that is up but not answering healthz.
setup
bin="$fakebin/aixodia-engine"
make_resident_engine "$bin"
dead_url
run_launcher start >"$home/out" 2>&1 || true
first_pid="$(cat "$home/pid" 2>/dev/null || true)"
: > "$home/pid"
run_launcher start >"$home/out2" 2>&1
rc=$?
second_pid="$(cat "$home/pid" 2>/dev/null || true)"
if [ -n "$first_pid" ] && [ -n "$second_pid" ] && [ "$first_pid" != "$second_pid" ] &&
   ! kill -0 "$first_pid" 2>/dev/null && kill -0 "$second_pid" 2>/dev/null; then
  pass "start stops an unresponsive engine and replaces it"
else
  fail "takeover (rc=$rc first=${first_pid:-none} second=${second_pid:-none} output=$(cat "$home/out2"))"
fi
stop_engine "$second_pid"

# An engine that dies during boot is reported with its log and leaves no pid file.
setup
bin="$fakebin/aixodia-engine"
make_engine "$bin"
out_file="$home/out"
run_launcher start >"$out_file" 2>&1
rc=$?
if [ "$rc" -ne 0 ] && grep -q "engine exited during startup" "$out_file" &&
   grep -q "engine stdout: redirected" "$out_file"; then
  pass "a boot failure surfaces with the log tail and a non-zero status"
else
  fail "boot failure reporting (rc=$rc, output=$(cat "$out_file"))"
fi
if [ ! -e "$home/state/aixodia.pid" ]; then
  pass "no pid file is left for an engine that exited"
else
  fail "pid file left for a dead engine"
fi

# The log file is rotated on start once it passes the size limit.
setup
bin="$fakebin/aixodia-engine"
make_resident_engine "$bin"
live_url
mkdir -p "$home/state"
head -c 2048 /dev/zero | tr '\0' 'x' > "$home/state/engine.log"
out_file="$home/out"
AIXODIA_LOG_MAX_KB=1 run_launcher start >"$out_file" 2>&1
if [ -s "$home/state/engine.log.1" ] && grep -q "rotated" "$out_file"; then
  pass "start rotates engine.log past the size limit"
else
  fail "log rotation (output=$(cat "$out_file"))"
fi
rotated_pid="$(cat "$home/pid" 2>/dev/null || true)"
if ! grep -q "engine boot: detached" "$home/state/engine.log.1"; then
  pass "rotation keeps the live log separate from the previous generation"
else
  fail "rotation copied the new run into the archive"
fi
stop_engine "$rotated_pid"

# logs falls back to the log file when the log table is unreachable.
if [ -s "$home/state/engine.log" ]; then
  out=$(AIXODIA_HOME="$home/state" AIXODIA_LOCAL_URL="$DEAD_URL" \
    bash "$LAUNCHER" logs 5 2>&1)
  if printf '%s' "$out" | grep -q "reading .*engine.log" && printf '%s' "$out" | grep -q "engine boot: detached"; then
    pass "logs falls back to the engine log file"
  else
    fail "logs fallback (output=$out)"
  fi
else
  fail "logs fallback: no log file to read"
fi
out=$(AIXODIA_HOME="$home/state" bash "$LAUNCHER" logs 99999 2>&1)
rc=$?
if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -q "log limit must be"; then
  pass "logs validates its limit"
else
  fail "logs limit validation (rc=$rc, output=$out)"
fi

# A stopped engine can still use the updater command to install the published
# binary; this command does not start a service.
setup
bin="$fakebin/aixodia-engine"
make_engine "$bin"
out=$(AIXODIA_HOME="$home" AIXODIA_ENGINE_BIN="$bin" AIXODIA_LOCAL_URL="$DEAD_URL" \
  PATH="$fakebin:$PATH" bash "$LAUNCHER" update 2>&1)
rc=$?
if [ "$rc" -eq 0 ] && printf '%s' "$out" | grep -q "installed the build published"; then
  pass "update installs the published build without starting the engine"
else
  fail "offline update (rc=$rc, output=$out)"
fi

# There is no attached mode left to ask for.
setup
bin="$fakebin/aixodia-engine"
make_resident_engine "$bin"
live_url
out=$(run_launcher run 2>&1)
rc=$?
alias_pid="$(cat "$home/pid" 2>/dev/null || true)"
if [ "$rc" -eq 0 ] && printf '%s' "$out" | grep -q "starting in the background"; then
  pass "the run alias starts the detached engine too"
else
  fail "run alias (rc=$rc, output=$out)"
fi
stop_engine "$alias_pid"
out=$(AIXODIA_HOME="$home" AIXODIA_LOCAL_URL="$DEAD_URL" bash "$LAUNCHER" --foreground 2>&1)
rc=$?
if [ "$rc" -eq 2 ] && printf '%s' "$out" | grep -q "unknown command"; then
  pass "there is no foreground flag"
else
  fail "foreground flag handling (rc=$rc, output=$out)"
fi

# Detachment lives in the launcher: setsid, a pid file and a redirected log.
if grep -q 'setsid' "$LAUNCHER" && grep -q 'aixodia.pid' "$LAUNCHER" && grep -q 'engine.log' "$LAUNCHER"; then
  pass "launcher daemonizes with setsid, a pid file and a log file"
else
  fail "launcher no longer daemonizes"
fi
# `start` must never exec: a caller that runs it keeps its own shell. The one
# deliberate exception is `serve`, which a supervisor runs and which owns the
# process on purpose, so it is checked for presence rather than absence.
# The detached child runs exec on purpose, inside the single-quoted script
# handed to bash -c. Only an exec outside that script would replace the caller,
# so the child block is removed before looking.
start_body="$(awk '/^cmd_start\(\)/,/^}/' "$LAUNCHER" |
  awk 'BEGIN{skip=0} /bash -c /{skip=1} skip && /^    . >>/{skip=0; next} skip{next} {print}')"
if printf '%s' "$start_body" | grep -qE '^[[:space:]]*exec '; then
  fail "start replaces the caller with the engine"
else
  pass "start never replaces the caller with the engine"
fi
if grep -q 'serve) cmd_serve' "$LAUNCHER" && grep -q '^cmd_serve()' "$LAUNCHER"; then
  pass "serve runs the engine in the foreground for a supervisor"
else
  fail "serve is missing, so a supervisor has nothing to run"
fi

# Autostart: a host with no init system has nothing to start the engine, and a
# login shell has no exported CF_TOKEN, so both halves have to be remembered.
as_home="$(tmpdir)"
as_hookdir="$(tmpdir)"
mkdir -p "$as_home" "$as_hookdir"
out=$(AIXODIA_HOME="$as_home" AIXODIA_AUTOSTART_DIR="$as_hookdir" GH_FAKE_LOGIN=OWNER \
  PATH="$fakebin:$PATH" bash "$LAUNCHER" autostart on 2>&1)
if [ -r "$as_hookdir/aixodia-autostart.sh" ]; then
  pass "autostart installs a login hook"
else
  fail "autostart on (output=$out)"
fi
perm="$(stat -c '%a' "$as_home/owner.json" 2>/dev/null || echo '')"
if [ "$perm" = "600" ]; then
  pass "the owner file is not readable by other users"
else
  fail "owner file mode is $perm, expected 600"
fi

# The engine has two variables of its own: where its state is, and which address
# it listens on. Those must survive the strip of everything AIXODIA_*, and a
# default bind of every interface is what makes a phone on the Wi-Fi able to
# reach it at all.
setup
bin="$fakebin/aixodia-engine"
make_resident_engine "$bin"
live_url
out_file="$home/out"
run_launcher start >"$out_file" 2>&1
if grep -q '^AIXODIA_BIND=0.0.0.0$' "$home/engine-env" 2>/dev/null &&
   grep -q "^AIXODIA_STATE_DIR=$home/state$" "$home/engine-env" 2>/dev/null; then
  pass "the engine is told its state directory and listens on the LAN"
else
  fail "the engine did not get its bind/state (env=$(tr '\n' ' ' < "$home/engine-env" 2>/dev/null))"
fi
if ! grep -q '^AIXODIA_SKIP_DEPENDENCIES=' "$home/engine-env" 2>/dev/null; then
  pass "the launcher's own settings are not inherited by the engine"
else
  fail "launcher settings leaked into the engine (env=$(tr '\n' ' ' < "$home/engine-env" 2>/dev/null))"
fi
pid="$(cat "$home/pid" 2>/dev/null || true)"
[ -n "$pid" ] && stop_engine "$pid"

# An operator who wants this machine only can say so.
setup
bin="$fakebin/aixodia-engine"
make_resident_engine "$bin"
live_url
AIXODIA_BIND=127.0.0.1 run_launcher start >"$home/out" 2>&1
if grep -q '^AIXODIA_BIND=127.0.0.1$' "$home/engine-env" 2>/dev/null; then
  pass "AIXODIA_BIND selects the address the engine binds"
else
  fail "AIXODIA_BIND was ignored (env=$(tr '\n' ' ' < "$home/engine-env" 2>/dev/null))"
fi
pid="$(cat "$home/pid" 2>/dev/null || true)"
[ -n "$pid" ] && stop_engine "$pid"

# `start` checks for a published build before booting, so a machine that has
# never been updated does not stay on the old one. A running engine is left
# alone: replacing its image is `aixodia update`'s job, not a side effect of a
# second start.
setup
bin="$fakebin/aixodia-engine"
make_resident_engine "$bin"
live_url
out=$(AIXODIA_SKIP_UPDATE=0 run_launcher start 2>&1)
if printf '%s' "$out" | grep -q "already the published build"; then
  pass "start checks for an update before booting the engine"
else
  fail "start did not check for an update (output=$out)"
fi
pid="$(cat "$home/pid" 2>/dev/null || true)"
out=$(AIXODIA_SKIP_UPDATE=0 run_launcher start 2>&1)
if printf '%s' "$out" | grep -q "engine already running (pid $pid)" &&
   ! printf '%s' "$out" | grep -q "already the published build"; then
  pass "a running engine is not updated by a second start"
else
  fail "second start tried to update a running engine (output=$out)"
fi
[ -n "$pid" ] && stop_engine "$pid"

# There is no separate pairing command: `start` mints a local browser code.
setup
bin="$fakebin/aixodia-engine"
make_resident_engine "$bin"
live_url
out=$(run_launcher start 2>&1)
if grep -q "^aixodia: pair this phone: http://.*/auth/connect?code=" <<<"$out"; then
  pass "start prints a one-time pairing link without a separate pair command"
else
  fail "start did not print a pairing link (output=$out)"
fi
if [ -s "$home/state/pair.code" ]; then
  pass "start writes the pairing code where the engine spends it"
else
  fail "no pairing code was written"
fi
if ! grep -q "aixodia pair" "$LAUNCHER"; then
  pass "the launcher no longer mentions a separate pair command"
else
  fail "the launcher still asks for 'aixodia pair'"
fi
pid="$(cat "$home/pid" 2>/dev/null || true)"
out=$(run_launcher start 2>&1)
if grep -Fq "fake publish called for $home/state" <<<"$out"; then
  pass "a second start checks the discovery pointer for the running engine's state directory"
else
  fail "a second start checked the wrong discovery pointer (output=$out)"
fi
[ -n "$pid" ] && stop_engine "$pid"

# The owner is a decision, not a side effect: once recorded, a different active
# gh account must not silently take the machine over.
setup
bin="$fakebin/aixodia-engine"
make_engine "$bin"
mkdir -p "$home/state"
printf '{"login":"first","allowed":""}\n' > "$home/state/owner.json"
out=$(GH_FAKE_LOGIN=second run_launcher start 2>&1)
if grep -q '"login":"first"' "$home/state/owner.json"; then
  pass "an existing owner is kept"
else
  fail "the owner was replaced (file=$(cat "$home/state/owner.json" 2>/dev/null), output=$out)"
fi

out=$(AIXODIA_HOME="$as_home" AIXODIA_AUTOSTART_DIR="$as_hookdir" bash "$LAUNCHER" autostart 2>&1)
if printf '%s' "$out" | grep -q 'autostart is on'; then
  pass "autostart reports its state"
else
  fail "autostart status (output=$out)"
fi
out=$(AIXODIA_HOME="$as_home" AIXODIA_AUTOSTART_DIR="$as_hookdir" bash "$LAUNCHER" autostart off 2>&1)
if [ ! -e "$as_hookdir/aixodia-autostart.sh" ]; then
  pass "autostart off removes the hook"
else
  fail "autostart off (output=$out)"
fi

# A gateway is a choice written down, not an argument the engine must remember:
# the same file survives a restart and the running engine is asked to re-read it.
setup
bin="$fakebin/aixodia-engine"
make_engine "$bin"
out=$(run_launcher gateway quick 2>&1); rc=$?
if [ "$rc" -eq 0 ] && grep -q '"mode":"quick"' "$home/state/gateway.json"; then
  pass "a quick gateway is written for a non-interactive caller"
else
  fail "gateway quick (rc=$rc, out=$out, file=$(cat "$home/state/gateway.json" 2>/dev/null))"
fi

printf 'tok-from-file\n' > "$home/token"
out=$(run_launcher gateway named --hostname engine.example.com --token-file "$home/token" 2>&1); rc=$?
file="$home/state/gateway.json"
if [ "$rc" -eq 0 ] && grep -q '"mode":"named"' "$file" &&
  grep -q '"token":"tok-from-file"' "$file" && grep -q '"hostname":"engine.example.com"' "$file"; then
  pass "a named gateway records the hostname and the token it was given"
else
  fail "gateway named (rc=$rc, out=$out, file=$(cat "$file" 2>/dev/null))"
fi
if [ "$(stat -c %a "$file" 2>/dev/null)" = "600" ]; then
  pass "the gateway file keeps the tunnel token private"
else
  fail "gateway file mode is $(stat -c %a "$file" 2>/dev/null)"
fi

out=$(run_launcher gateway named --hostname engine.example.com 2>&1); rc=$?
if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -q "needs --token"; then
  pass "a named gateway without a token is refused"
else
  fail "named without token (rc=$rc, out=$out)"
fi

out=$(run_launcher gateway 2>&1); rc=$?
if [ "$rc" -ne 0 ] && printf '%s' "$out" | grep -q "needs a terminal"; then
  pass "the picker refuses to guess when there is no terminal"
else
  fail "gateway picker without a tty (rc=$rc, out=$out)"
fi

out=$(run_launcher gateway lan 2>&1); rc=$?
if [ "$rc" -eq 0 ] && grep -q '"mode":"lan"' "$home/state/gateway.json"; then
  pass "the LAN mode is written back as the default"
else
  fail "gateway lan (rc=$rc, out=$out, file=$(cat "$home/state/gateway.json" 2>/dev/null))"
fi

# The pairing link follows the gateway: a tunnel start prints the public
# address, not the LAN one, and waits for the engine to write it.
setup
bin="$fakebin/aixodia-engine"
make_resident_engine "$bin"
live_url
mkdir -p "$home/state"
printf '{"mode":"quick"}\n' > "$home/state/gateway.json"
out=$(ENGINE_GATEWAY_URL="https://unit-test-words.trycloudflare.com" AIXODIA_TUNNEL_WAIT=3 \
  run_launcher start 2>&1)
if grep -q "^aixodia: pair this phone: https://unit-test-words.trycloudflare.com/auth/connect?code=" <<<"$out"; then
  pass "a tunnel start prints the public pairing link"
else
  fail "tunnel pairing link (output=$(tr '\n' ' ' <<<"$out"))"
fi
pid="$(cat "$home/pid" 2>/dev/null || true)"
[ -n "$pid" ] && stop_engine "$pid"

# A non-root install puts both files in ~/.local/bin, which is not on PATH on a
# bare image. The launcher must still find the engine it was installed with, or
# `ssh host aixodia status`, cron and a unit file are all told to reinstall a
# binary that sits next to the script.
setup
# A name no host can already have, so the only copy that can answer is the one
# beside the launcher: PATH is left exactly as the test process has it, which
# never contains this binary.
sibling="ax-only-beside-the-launcher"
make_resident_engine "$fakebin/$sibling"
cp "$LAUNCHER" "$fakebin/aixodia"
chmod +x "$fakebin/aixodia"
out=$(GH_FAKE_LOGIN=OWNER AIXODIA_HOME="$home/state" AIXODIA_ENGINE_BIN="$sibling" \
  AIXODIA_LOCAL_URL="file://$home/hz" AIXODIA_START_WAIT=3 AIXODIA_SKIP_UPDATE=1 \
  ENGINE_PID_FILE="$home/pid" ENGINE_HEALTH_FILE="$home/hz/healthz" \
  ENGINE_CWD_FILE="$home/cwd" ENGINE_HOME_FILE="$home/engine-home" \
  ENGINE_ENV_FILE="$home/engine-env" ENGINE_STOP_FILE="$home/stopped" \
  bash "$fakebin/aixodia" start 2>&1)
rc=$?
# The stub is a shell script, so the launcher's /proc check never says it is an
# engine; what this pins is only that the binary was found and launched instead
# of the launcher dying on "not found".
if printf '%s' "$out" | grep -q "starting in the background" &&
  ! printf '%s' "$out" | grep -q "engine binary"; then
  pass "the engine beside the launcher is found without PATH"
else
  fail "sibling engine resolution (rc=$rc, output=$(tr '\n' ' ' <<<"$out"))"
fi
pid="$(cat "$home/pid" 2>/dev/null || true)"
if [ -n "$pid" ]; then
  kill "$pid" 2>/dev/null || true
  wait_gone "$pid" >/dev/null 2>&1 || fail "the sibling stub outlived the test"
fi

echo
if [ "$fails" -eq 0 ]; then
  echo "all launcher tests passed"
else
  echo "$fails launcher test(s) failed"
  exit 1
fi
