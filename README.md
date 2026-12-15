# AIxodia

The AIxodia engine: serves the operator surface (files, screen, terminal, logs,
backup) on this machine's **LAN address**, with no Cloudflare account and no
third-party dependency. Whoever owns the engine is the GitHub account `gh` is
signed in as; `aixodia start` prints a one-time link for the browser. The app
signs in with GitHub and discovers the engine through the same account.

A phone on another network can still reach it: `aixodia gateway quick` gives the
engine a public `trycloudflare.com` address without an account, and
`aixodia gateway named` uses a tunnel the operator created in Cloudflare. A LAN
install runs neither and is a complete install.

## Remote filesystem API

The engine exposes a root-level Linux file manager over the authenticated API.
It operates with the operating-system permissions of the engine process; when the
engine runs as root, these endpoints can access the whole host filesystem. Treat
the pairing link as a root password: whoever holds a valid session can read,
replace or delete system files.

All requests carry the session cookie `aixodia_session` (set by the pairing
exchange) or `Authorization: Bearer <github-login>` naming an allowed owner, and
absolute Linux paths.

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
curl -fsSL https://aixodia.pages.dev/install | bash
```

Installs to `/usr/local/bin`: `aixodia-engine` and `aixodia`. Linux x86_64 and
arm64. `cloudflared` is also fetched when absent: the LAN engine does not need
it, but `aixodia gateway` uses it for quick and named tunnels.

The script itself lives in this repo as `install`, and the Pages URL above is
a published copy of it (the `pages-install` workflow deploys it on every push
to `main` that changes the file). The GitHub raw URL works as a fallback and
always serves the tip of `main`:

```bash
curl -fsSL https://raw.githubusercontent.com/Tulipskun/aixodia-engine/main/install | bash
```

Updating replaces the published binary without stopping or restarting the
running engine. The engine swaps its executable image in place with `execve`,
so the pid, working directory, standard streams and active session all stay
intact.

## Run

```bash
aixodia start     # record the GitHub owner (from gh) and start the engine
aixodia gateway   # pick lan, quick (trycloudflare.com) or named (your hostname)
```

`aixodia start` checks for the GitHub CLI, offers to install it into
`~/.local/bin` when it is missing, and runs `gh auth login` when nothing is
signed in. The account it finds becomes the engine's owner, written once to
`~/.aixodia/owner.json` (mode 600). An existing owner is never replaced by
whichever account happens to be active later; set `AIXODIA_OWNER` to change it
deliberately, and `AIXODIA_ALLOWED_USERS=alice,bob` to let others in. A missing
`gh` is not fatal: the engine still starts, `/healthz` still answers, and only
sign-in is closed.

**The engine always runs detached.** `aixodia start` launches `aixodia-engine`
with `setsid` in its own session with no controlling terminal, records its pid
in `~/.aixodia/aixodia.pid` and appends its output to `~/.aixodia/engine.log`
(rotated to `engine.log.1` once it passes 8 MB), then returns the prompt.
The terminal is never the engine's controlling tty, so closing the shell or
Ctrl-C in it does not stop the engine; use `aixodia stop`.

```bash
aixodia status      # read the running engine's health
aixodia logs        # fetch recent engine logs from its local API
aixodia start       # mint another single-use link (5 minutes, one browser)
aixodia publish     # check and update the GitHub pointer on demand
aixodia gateway     # choose lan / quick / named, and show the public address
aixodia stop        # send SIGTERM to the running engine
aixodia update      # update the running engine in place
```

`status`, `logs`, `stop`, `gateway` and `update` are control commands; none
starts a second engine.
`stop` sends SIGTERM to the process reported by the local `/healthz` endpoint,
falling back to `~/.aixodia/aixodia.pid` when the engine is not answering; the
pid is checked against `/proc` first, so a recycled pid is never signalled.
`start` checks for a published build first and installs it when the engine is
not yet running, then starts the engine. `logs` reads the engine's local
`/api/logs` endpoint, or `engine.log` when the engine is not answering.

### Public addresses

A LAN install publishes the machine's own address. To reach the engine from
another network, choose a gateway:

```bash
aixodia gateway                     # interactive picker
aixodia gateway lan                 # back to the LAN only
aixodia gateway quick               # account-less trycloudflare.com address
aixodia gateway named \
  --hostname engine.example.com \
  --token-file ~/.cloudflared/tunnel-token
aixodia gateway status              # current mode and public address
```

`quick` and `named` start cloudflared under the engine, which keeps it running,
updates the discovery pointer when its address changes, and stops it with the
engine. A quick tunnel's hostname changes on every start; a named tunnel's
hostname is the one configured in Cloudflare. The token may also be passed with
`--token` or `AIXODIA_TUNNEL_TOKEN`, and the hostname with
`AIXODIA_TUNNEL_HOSTNAME`. Changing the choice signals a running engine to
reload; no restart is needed.

`update` sends SIGUSR1
to the running process; the engine waits for active work to finish, installs
the published build and execs the new image in the same process. Its output
keeps going to the log file it opened at start.

Local state lives in `~/.aixodia/`: the SQLite state database `aixodia-local.db`,
`aixodia-logs.db`, `uploads/`, `owner.json`, `session.secret`, `pair.code`,
`gateway.json` (the chosen mode and any named-tunnel token, mode 600),
`gateway.url` (the address a live tunnel printed), the engine pid
file `aixodia.pid`, the engine log `engine.log` (plus one rotated generation,
`engine.log.1`), and the optional display settings file `screen.conf`.
Everything the engine stores is in that directory; nothing is fetched from a
remote account.

## Configuration

The engine reads a few optional variables:

| Variable | Default | Purpose |
|---|---|---|
| `AIXODIA_BIND` | `0.0.0.0` (set by the launcher) | Address the engine listens on; `127.0.0.1` keeps it on this machine |
| `AIXODIA_STATE_DIR` | `~/.aixodia` | Moves one engine's state elsewhere; the launcher exports it |
| `AIXODIA_OWNER` | — | Force the owner login instead of reading `gh` |
| `AIXODIA_ALLOWED_USERS` | — | Extra logins allowed in, comma-separated |
| `AIXODIA_PAIR_REPO` | `<owner>/aixodia-pair` | Private `owner/name` repository the engine publishes to |
| `AIXODIA_CLOUDFLARED` | `cloudflared` | cloudflared binary used by `aixodia gateway` |
| `AIXODIA_TUNNEL_WAIT` | `60` | Seconds `aixodia start` waits for a tunnel address |
| `AIXODIA_LOG` | `info` | `tracing` filter for the engine log |
| `CF_TOKEN` | — | Optional; only for the P2P/backup paths that use Cloudflare |

A name for the machine is chosen from its hostname on the first start and
recorded in the state directory, not asked for. `/healthz` reports it as
`instance`.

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

## Pairing and the owner guard

There are exactly two credentials, and both are decided by this machine:

* **A pairing link.** `aixodia start` writes a random code and a five-minute
  expiry into `~/.aixodia/pair.code` and prints
  `<address>/auth/connect?code=<code>` — the LAN address by default, or the
  public tunnel address when a gateway is configured. Opening it spends the code
  and sets a signed session cookie lasting thirty days. A code works once; a
  second attempt after it has been spent is refused. There is no separate
  pairing command: each `aixodia start` prints a fresh link, even when the engine
  is already running. The code and expiry stay on the engine.
* **The session cookie** that exchange sets, on every request afterwards.

`/healthz`, `/auth/connect`, `/auth/token` and a socket dial carrying a
handler-minted ticket are the only unauthenticated routes. `/auth/token` trades
the GitHub token an app signed in with for this engine's session, so the phone
does not have to be standing at the terminal to pair. Everything else — files, settings, logs,
backup, devices, terminal, screen, `/room` — answers only the owner. A browser
that asks for HTML without a session gets a sign-in page that says which login
to use and to start the engine to print a link; anything else gets
`401 {"error":"unauthorized","code":"PAIR_REQUIRED"}`.

A bearer is accepted too, and holds either of the two things this engine mints:
the signed session value `/auth/token` answers with — which is what every app
transport sends — or a bare login, which is what the CLI presents. The session
is checked exactly like the cookie (signature, expiry, allowlist); a bare login
is compared as a login, not verified as a token, so an offline LAN never has to
call GitHub to answer. **A bare login is refused while a tunnel is up**: on the
internet it is public knowledge, not proof, so a public engine accepts only a
signed session or a GitHub token verified with GitHub.

## Finding this engine from the app

The engine uses `gh` to create a private `<owner>/aixodia-pair` repository if
needed. Its `AIXODIA_RENDEZVOUS` variable is a pointer with just two fields:
`base` (the LAN or public tunnel URL) and `engine` (the machine name).

The engine checks the pointer at boot and on gateway address events, including
a new Quick Tunnel URL and a fallback to LAN. It writes only when the pointer
is missing or differs; old values with pairing fields are replaced once.
There is no periodic GitHub polling or writing. Run `aixodia publish` or
`aixodia start` to check again on demand, for example after a LAN IP change.

The app signs in with GitHub, asks GitHub who it is, reads
`<that login>/aixodia-pair` once for discovery, and dials the engine directly.
It uses the saved URL for normal reconnects. If a Quick Tunnel URL rotates,
discover the engine again from the app's sign-in flow. Browser pairing with the
printed link works independently of GitHub discovery.

The machine's own state (settings, backup config, MCP upstream and device list,
handover note) lives in `aixodia-local.db` in that same directory: the engine no
longer reads Workers KV or D1 to boot.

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

The engine is Rust. Cargo sits at the repository root and each crate is a
directory at the root: `aixodia-io`, `aixodia-room`, `aixodia-engine` and the
rest. The `aixodia-engine` binary is built by
`.github/workflows/release.yml` and published to the rolling `engine-latest`
release, which is what `install` downloads.

## Terminal transport

There is no P2P/WebRTC/TURN path. The terminal is a normal WebSocket over the
same Cloudflare Named Tunnel as the API, with a short-lived single-use ticket
instead of putting the long-lived API token in a WebView URL. Shell ownership
stays in the engine and, with tmux, survives an engine restart.
