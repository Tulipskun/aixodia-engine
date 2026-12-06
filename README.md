# AIxodia

The AIxodia engine: serves the chat API on `127.0.0.1:8787`, puts a Cloudflare
Named Tunnel in front of it, and publishes its stable endpoint through Workers KV.

## Remote filesystem API

The engine exposes a root-level Linux file manager over the existing authenticated
API. It operates with the operating-system permissions of the engine process;
when the engine runs as root, these endpoints can access the whole host filesystem.
Treat the engine token as a root password: anyone holding it can read, replace or
delete system files.

All requests use `Authorization: Bearer $CF_TOKEN` and absolute Linux paths.

| Method | Endpoint | Purpose |
|---|---|---|
| GET | `/api/files?path=/` | List a directory and file metadata |
| GET | `/api/files/download?path=/path/file` | Stream a file to the client |
| POST | `/api/files/upload?path=/target/dir&name=file.bin` | Stream a file into a directory |
| POST | `/api/files/upload?path=/target/dir&name=file.bin&overwrite=true` | Replace an existing file |
| POST | `/api/files/mkdir` | Create a directory; JSON body: `{"path":"/target/new-dir"}` |
| POST | `/api/files/rename` | Move or rename; JSON body: `{"from":"/old","to":"/new"}` |
| PUT | `/api/files/permissions` | Change Unix mode; JSON body: `{"path":"/file","mode":493}` (493 = 0755) |
| DELETE | `/api/files?path=/target` | Delete a file or empty directory |
| DELETE | `/api/files?path=/target&recursive=true` | Recursively delete a directory |

Uploads and downloads stream data instead of buffering complete files in memory.
Uploads are written to a temporary file and published only after the transfer
finishes. Existing files are not overwritten unless `overwrite=true` is sent.
The API does not restrict paths to HOME; `/`, `/content`, `/tmp`, and other
mounted filesystems are available subject to Linux permissions.

## Install / update

```bash
curl -fsSL https://raw.githubusercontent.com/Tulipskun/aixodia-engine/main/install.sh | bash
```

Installs to `/usr/local/bin`: `aixodia-engine`, `aixodia`, and `cloudflared` (if it
is not already on your PATH). Linux x86_64 and arm64.

Updating replaces the published binary without stopping or restarting the
running engine. The engine swaps its executable image in place with `execve`,
so the pid, working directory, standard streams and active session all stay
intact.

## Run

```bash
export CF_TOKEN=xxxxx              # Cloudflare API token with D1 + Workers KV access
aixodia start                       # start the engine detached, then return
```

**The engine always runs detached.** `aixodia start` launches `aixodia-engine`
with `setsid` in its own session with no controlling terminal, records its pid
in `~/.aixodia/aixodia.pid` and appends its output to `~/.aixodia/engine.log`
(rotated to `engine.log.1` once it passes 8 MB), then returns the prompt.
The terminal is never the engine's controlling tty, so closing the shell or
Ctrl-C in it does not stop the engine; use `aixodia stop`.

```bash
aixodia status      # read the running engine's health
aixodia logs        # fetch recent engine logs from its local API
aixodia stop        # send SIGTERM to the running engine
aixodia update      # update the running engine in place
```

`status`, `logs`, `stop` and `update` are control commands; none starts a
second engine. Start only one engine per account unless multiple active tunnels
are intentionally required, because each active instance shares the same KV
endpoint keys.
`stop` sends SIGTERM to the process reported by the local `/healthz` endpoint,
falling back to `~/.aixodia/aixodia.pid` when the engine is not answering; the
pid is checked against `/proc` first, so a recycled pid is never signalled.
`logs` reads the engine's local `/api/logs` endpoint, or `engine.log` when the
engine is not answering. `update` sends SIGUSR1
to the running process; the engine waits for active chats to finish, installs
the published build and execs the new image in the same process. Its output
keeps going to the log file it opened at start.

The engine checks for a published build every ten minutes, and `aixodia update`
queues one immediately. Either way the swap happens only while no chat is in
flight: a request that arrives mid-chat stays queued and is applied as soon as
the chat ends. The update is an in-place exec, not a background restart, so the
pid never changes.

Local state lives in `~/.aixodia/`: `aixodia-logs.db`, `uploads/`, the
cloudflared child-process pid file, the engine pid file `aixodia.pid`, the
engine log `engine.log` (plus one rotated generation, `engine.log.1`), and the
optional display settings file `screen.conf`.
Chat history and settings are in D1; providers and their
API keys are in Workers KV.

## Configuration

`CF_TOKEN` is the only application configuration environment variable. A name
for the machine is chosen from its hostname on the first start and recorded in
the state directory, not asked for — see
[Many machines, one public domain](#many-machines-one-public-domain).
The operating system's `HOME` and `PATH` are used only for the local state
directory and executable discovery. Runtime settings are read from Cloudflare
Workers KV; relational and durable application data lives in D1.

`~/.aixodia/screen.conf` holds settings for this machine. A line `fps=8` sets
the default frame-rate ceiling (clamped to 1–60). A phone that sends its own
rate overrides it until the engine restarts.

On Screen startup and when you click **Browser**, the engine looks for an
installed browser on its `PATH`. Chromium takes priority if present; the list
also includes Chrome, Firefox, Brave, Edge, Vivaldi and Opera. To choose a
browser, add `browser=google-chrome` or an absolute path such as
`browser=/opt/my-browser/start` to `screen.conf`, then restart the engine.
The value is one executable; use a wrapper if it needs custom arguments.
The browser must be able to open a native Wayland window in Screen's compositor.
Recognized Chromium and Firefox variants use their own Screen profiles in
`~/.aixodia/browser-profiles/`. Existing `chromium` installations keep their
current profile.

Chat history, settings, run logs and handover state live in **D1**
(`chat_sessions`, `chat_turns`, `system_state`, `runs`, `run_events`). Provider
configuration remains in Workers KV namespace `aixodia-providers`, key
`providers`. Named Tunnel configuration and discovery live in Workers KV
namespace `AIXODIA_CONFIG`:

| Key | Purpose | Writes |
|---|---|---|
| `tunnel_token` | Cloudflare Named Tunnel connector token | Written on first start |
| `tunnel_url` | Stable public HTTPS hostname | Written on first start |
| `daemon/url` | Engine endpoint discovered by the phone | Only when changed |
| `auth/worker_url` | Auth Worker HTTPS base URL used to verify user tokens | Operator-managed |
| `auth/sync_secret` | Shared secret for Engine/Auth Worker token synchronization | Operator-managed, secret |
| `access/team_domain` | Cloudflare Access team domain | Operator-managed |
| `access/app_aud` | Cloudflare Access application audience tag(s), comma-separated | Operator-managed |
| `client/allowed_origins` | Browser CORS origins, comma-separated | Operator-managed |
| `client/allowed_users` | Allowed GitHub login names, comma-separated | Operator-managed |
| `mcp/upstream` | MCP upstream HTTPS URL; defaults to the built-in upstream when absent | Operator-managed |
| `runtime/tmux_enabled` | Enable tmux terminal sessions (`true`/ `false`); defaults to enabled | Operator-managed |

Create `AIXODIA_CONFIG` in Cloudflare Workers KV before starting the engine and
add the authentication keys the sign-in flow needs. The machine's own
`tunnel_token` and `tunnel_url` are **made on first start**: the engine asks for
a tunnel named after the machine, creates it when it is absent, points its
ingress at `127.0.0.1:8787`, publishes `<name>.<domain>` as a proxied CNAME to
the tunnel, and writes the two keys. Every step is a query before it is a write,
so a machine that already has them changes nothing. It reads both at startup,
starts `cloudflared tunnel run`, waits for an edge registration, and only then
publishes `daemon/url`. There is no `daemon/heartbeat` key or
heartbeat task. `daemon/url` is compared with its stored value before a write,
so ordinary restarts do not write it again. `CF_TOKEN` needs D1 Edit and Workers
KV read/write access; the Android client needs Workers KV read access.

## Many machines, one public domain

Every machine runs its own engine on `127.0.0.1:8787` behind its own Named
Tunnel — the port never changes and no configuration beyond `CF_TOKEN` is
needed. What they share is the Workers KV namespace, which holds single keys:
the second machine to start would otherwise publish `daemon/url` over the first
one's, and both would read the same `tunnel_token`.

So each engine names itself. The name is the hostname the machine already has,
recorded in the state directory on the first start and believed from then on:
stable across reboots, engine updates and the per-boot `/etc/machine-id` a
container host writes, and different on every machine whose hostname differs.
The tunnel and the hostname it publishes are named by a digest of the hardware
(the readable DMI vendor, model and board) and that name, because a hostname can
repeat and the hardware alone is the same for every container on one host.
All of its keys live under the machine name:

| Key | Purpose |
|---|---|
| `instances/<machine>/tunnel_token` | This machine's Named Tunnel connector token |
| `instances/<machine>/tunnel_url` | This machine's public HTTPS hostname |
| `instances/<machine>/daemon/url` | The live endpoint, published when it changes |

`/healthz` reports the name as `instance`, so an operator can see which machine
answered and which keys belong to it. `auth/*`, `access/*`, `client/*` and
`mcp/upstream` stay shared: they describe the deployment, not one machine.

The deployment's domain is `aixodia.dpdns.org`. So a fresh host needs
`CF_TOKEN` and nothing else: it registers itself under a name nothing else can
have.

One hostname serves them all through the `aixodia-engine-gateway` Worker, which
lives with the other Workers in [Tulipskun/aixodia-workers](https://github.com/Tulipskun/aixodia-workers)
(`engine-gateway/`): it resolves `https://<host>/<machine>/…` to that machine's
tunnel and strips the segment, so each engine keeps serving its usual paths. See
that repository's `engine-gateway/README.md` for the `engines` row a machine
needs in D1, the Access service token and the per-machine tunnel steps.

`AIXODIA_STATE_DIR` optionally moves an engine's local state (pid, log database,
schema version, terminal sockets, self-update state) out of `$HOME/.aixodia`; an
ordinary install never sets it.

## File manager

The authenticated `/api/files` API exposes the Linux filesystem from the engine's
process permissions. When the engine runs as root, the file manager has root
access. Directory listings include file type, size, modification time, mode,
uid and gid. Uploads and downloads stream through disk and network buffers;
large files are not held in memory.

- `GET /api/files?path=/` lists one directory.
- `GET /api/files/download?path=/absolute/file` streams a file.
- `POST /api/files/upload?path=/absolute/dir&name=file` streams an upload.
- `POST /api/files/mkdir` with `{"path":"/absolute/new-folder"}`.
- `POST /api/files/rename` with `{"from":"/old/path","to":"/new/path"}`.
- `PUT /api/files/permissions` with `{"path":"/absolute/file","mode":493}` (octal 0755).
- `DELETE /api/files?path=/absolute/file` removes a file; add `recursive=true` to remove a directory tree.

All routes use the same bearer token as the rest of the engine API. Paths are
absolute paths on the Linux host. Recursive deletion is explicit; the filesystem
root itself cannot be deleted or renamed.

## Runs and terminal

Chat is a run, not a request that dies with the phone. The phone creates one
with `POST /v1/runs`, receives `id` immediately, and reads numbered events from
`GET /v1/runs/{id}/events?after=<seq>` (SSE, replay first, live afterwards).
Closing the app does not stop the worker. `POST /v1/runs/{id}/cancel` stops a
turn. Tools run without asking for confirmation. Every event is in
D1 before it can be missed; a restart marks unfinished runs `interrupted` rather
than pretending a goroutine survived.

Terminals use a dedicated WebSocket at `/terminal`, not the old shared relay
socket. The phone asks `POST /v1/terminals/ticket` for a single-use, 90-second
ticket, then the WebView's xterm.js opens `/terminal?ticket=...&id=...`. Output
is replayed from a 4 MiB ring and the shell is kept in tmux (`aix-<id>`, private
`socket aixodia`) when tmux is installed and `runtime/tmux_enabled` is not `false`.
`GET /v1/terminals` lists live and surviving sessions; `DELETE
/v1/terminals/{id}` ends one. The old `/ws` relay remains for compatibility with
the previous app build; this build's chat and terminal no longer use it.

## Development

```bash
cargo build --workspace
cargo test --workspace
cargo fmt --check
cargo clippy --workspace --all-targets
bash aixodia_test.sh   # launcher
```

The engine is Rust. Cargo sits at the repository root; the code is under
`crates/`. The `aixodia-engine` binary is built by
`.github/workflows/release.yml` and published to the rolling `engine-latest`
release, which is what `install.sh` downloads.

## Terminal transport

There is no P2P/WebRTC/TURN path. The terminal is a normal WebSocket over the
same Cloudflare Named Tunnel as the API, with a short-lived single-use ticket
instead of putting the long-lived API token in a WebView URL. Shell ownership
stays in the engine and, with tmux, survives an engine restart.
