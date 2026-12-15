//! The launcher, in the binary: `start`, `stop`, `status`, `logs`,
//! `gateway`, `autostart`, `update` and `publish` as subcommands of the one
//! executable, so an install is a single file. `serve` (and no argument)
//! runs the engine in this process for a supervisor to own; `__supervise`
//! is the hidden supervisor `start` spawns to own the detached engine and
//! restart it into an installed update that could not swap in place.
//!
//! This is a faithful port of the former shell launcher: same state files,
//! same messages, same env stripping before the engine is spawned. The
//! owner is still the GitHub account `gh` is signed in as, recorded by
//! `start` into `owner.json`.

use std::fs;
use std::io::{IsTerminal, Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

// --- configuration (the former launcher's environment) ---------------------

struct Cfg {
    home: PathBuf,
    pid_file_name: String,
    log_file_name: String,
    log_max_kb: u64,
    start_wait_s: u64,
    bind: String,
    local_url: String,
}

fn env_or(name: &str, fallback: &str) -> String {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => v,
        _ => fallback.to_string(),
    }
}

fn home_dir() -> PathBuf {
    if let Ok(h) = std::env::var("AIXODIA_HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    match std::env::var_os("HOME") {
        Some(h) if !h.is_empty() => PathBuf::from(h).join(".aixodia"),
        _ => PathBuf::from(".aixodia"),
    }
}

fn state_dir() -> PathBuf {
    match std::env::var("AIXODIA_STATE_DIR") {
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => home_dir(),
    }
}

fn cfg() -> Cfg {
    Cfg {
        home: home_dir(),
        pid_file_name: env_or("AIXODIA_PID_FILE", "aixodia.pid"),
        log_file_name: env_or("AIXODIA_LOG_FILE", "engine.log"),
        log_max_kb: env_or("AIXODIA_LOG_MAX_KB", "8192").parse().unwrap_or(8192),
        start_wait_s: env_or("AIXODIA_START_WAIT", "30").parse().unwrap_or(30),
        bind: env_or("AIXODIA_BIND", "0.0.0.0"),
        local_url: env_or("AIXODIA_LOCAL_URL", "http://127.0.0.1:8787"),
    }
}

fn pid_path(c: &Cfg) -> PathBuf {
    c.home.join(&c.pid_file_name)
}

fn log_path(c: &Cfg) -> PathBuf {
    c.home.join(&c.log_file_name)
}

fn env_file(c: &Cfg) -> PathBuf {
    match std::env::var("AIXODIA_ENV_FILE") {
        Ok(v) if !v.is_empty() => PathBuf::from(v),
        _ => c.home.join("cf.env"),
    }
}

fn die(msg: &str) -> ! {
    eprintln!("aixodia: {msg}");
    std::process::exit(1);
}

fn interactive() -> bool {
    std::io::stdin().is_terminal() && std::io::stdout().is_terminal()
}

// --- cf.env (the token file autostart remembers) ----------------------------

/// One variable from the env file, without sourcing it.
fn read_var(c: &Cfg, name: &str) -> Option<String> {
    let text = fs::read_to_string(env_file(c)).ok()?;
    let mut found = None;
    for raw in text.lines() {
        let line = raw.trim();
        let line = line.strip_prefix("export ").unwrap_or(line).trim_start();
        if let Some(v) = line.strip_prefix(&format!("{name}=")) {
            found = Some(
                v.trim()
                    .trim_matches(|ch| ch == '"' || ch == '\'')
                    .to_string(),
            );
        }
    }
    found.filter(|v| !v.is_empty())
}

/// One variable in the env file, with the rest of the file left as it is.
fn set_var(c: &Cfg, name: &str, value: &str) {
    let file = env_file(c);
    let dir = file.parent().unwrap_or_else(|| Path::new("."));
    if fs::create_dir_all(dir).is_err() {
        die(&format!("cannot create {}", dir.display()));
    }
    let mut kept: Vec<String> = Vec::new();
    if let Ok(text) = fs::read_to_string(&file) {
        for raw in text.lines() {
            let trimmed = raw.trim_start();
            let body = trimmed.strip_prefix("export ").unwrap_or(trimmed);
            if !body.starts_with(&format!("{name}=")) {
                kept.push(raw.to_string());
            }
        }
    }
    kept.push(format!("{name}={value}"));
    write_atomic_600(&file, &format!("{}\n", kept.join("\n")));
}

fn write_atomic_600(path: &Path, content: &str) {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".into());
    let tmp = dir.join(format!(".{file_name}.{}", std::process::id()));
    let made = (|| -> std::io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(content.as_bytes())?;
        fs::rename(&tmp, path)
    })();
    if made.is_err() {
        let _ = fs::remove_file(&tmp);
        die(&format!("cannot write {}", path.display()));
    }
}

fn load_env(c: &Cfg) {
    if std::env::var("CF_TOKEN")
        .map(|v| v.is_empty())
        .unwrap_or(true)
    {
        if let Some(v) = read_var(c, "CF_TOKEN") {
            std::env::set_var("CF_TOKEN", v);
        }
    }
}

// --- locating the engine (this binary) --------------------------------------

fn current_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("aixodia-engine"))
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    if name.contains('/') {
        let p = PathBuf::from(name);
        return is_executable(&p).then_some(p);
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(p: &Path) -> bool {
    fs::metadata(p)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// The engine binary this launcher runs. In the merged binary that is this
/// executable itself, unless AIXODIA_ENGINE_BIN says otherwise (tests).
fn engine_path() -> PathBuf {
    if let Ok(want) = std::env::var("AIXODIA_ENGINE_BIN") {
        if !want.is_empty() {
            if let Some(p) = find_in_path(&want) {
                return p;
            }
            let here = current_exe();
            if let Some(dir) = here.parent() {
                let sibling = dir.join(&want);
                if is_executable(&sibling) {
                    return sibling;
                }
            }
            die(&format!(
                "engine binary '{want}' not found — reinstall with the install script"
            ));
        }
    }
    current_exe()
}

// --- health, pids ------------------------------------------------------------

fn http_get(url: &str, bearer: Option<&str>) -> Option<String> {
    use std::net::{TcpStream, ToSocketAddrs};
    let rest = url.strip_prefix("http://")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let addr = hostport.to_socket_addrs().ok()?.next()?;
    let mut now = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).ok()?;
    now.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    now.set_write_timeout(Some(Duration::from_secs(5))).ok()?;
    let mut req = format!("GET {path} HTTP/1.0\r\nHost: {hostport}\r\nConnection: close\r\n");
    if let Some(t) = bearer {
        req.push_str(&format!("Authorization: Bearer {t}\r\n"));
    }
    req.push_str("\r\n");
    now.write_all(req.as_bytes()).ok()?;
    let mut raw = String::new();
    now.read_to_string(&mut raw).ok()?;
    let status = raw.lines().next().unwrap_or("");
    if !status.contains(" 200") {
        return None;
    }
    let body = raw
        .split("\r\n\r\n")
        .nth(1)
        .or_else(|| raw.split("\n\n").nth(1))?;
    Some(body.to_string())
}

fn healthz(c: &Cfg) -> Option<String> {
    let base = c.local_url.trim_end_matches('/');
    if let Some(path) = base.strip_prefix("file://") {
        return fs::read_to_string(path).ok();
    }
    http_get(&format!("{base}/healthz"), None)
}

fn parse_pid(body: &str) -> Option<i32> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    v.get("pid")?.as_u64().map(|n| n as i32)
}

fn is_engine_pid(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    let matches_name = |name: &str| {
        let stem = name.strip_suffix(" (deleted)").unwrap_or(name);
        stem.rsplit('/').next() == Some("aixodia-engine")
            || stem.rsplit('/').next() == Some("aixodia")
    };
    if let Ok(exe) = fs::read_link(format!("/proc/{pid}/exe")) {
        if matches_name(&exe.to_string_lossy()) {
            return true;
        }
    }
    if let Ok(cmdline) = fs::read(format!("/proc/{pid}/cmdline")) {
        for field in cmdline.split(|b| *b == 0) {
            if matches_name(&String::from_utf8_lossy(field)) {
                return true;
            }
        }
    }
    false
}

fn pid_alive(pid: i32) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let Some(close) = stat.rfind(')') else {
        return false;
    };
    stat[close + 2..].split_whitespace().next() != Some("Z")
}

fn raw_pid(c: &Cfg) -> Option<i32> {
    let text = fs::read_to_string(pid_path(c)).ok()?;
    let first = text.lines().next()?.trim();
    let digits: String = first.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    digits.parse().ok()
}

fn pidfile_pid(c: &Cfg) -> Option<i32> {
    raw_pid(c).filter(|p| is_engine_pid(*p))
}

fn live_pid(c: &Cfg) -> Option<i32> {
    let body = healthz(c)?;
    parse_pid(&body).filter(|p| is_engine_pid(*p))
}

fn rotate_log(c: &Cfg) {
    let file = log_path(c);
    let Ok(meta) = fs::metadata(&file) else {
        return;
    };
    let limit = c.log_max_kb * 1024;
    if meta.len() <= limit {
        return;
    }
    let rotated = file.with_extension("log.1");
    if fs::rename(&file, &rotated).is_err() {
        die(&format!("cannot rotate {}", file.display()));
    }
    println!(
        "aixodia: rotated {} ({} bytes) to {}",
        file.display(),
        meta.len(),
        rotated.display()
    );
}

// --- can the engine load at all? ---------------------------------------------

fn command_output(program: &str, args: &[&str]) -> String {
    match Command::new(program).args(args).output() {
        Ok(out) => {
            let mut s = String::from_utf8_lossy(&out.stdout).to_string();
            s.push_str(&String::from_utf8_lossy(&out.stderr));
            s
        }
        Err(_) => String::new(),
    }
}

fn glibc_versions(text: &str) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for tok in text.split(|ch: char| !(ch.is_ascii_digit() || ch == '.')) {
        if tok.contains('.') {
            let mut it = tok.split('.');
            if let (Some(a), Some(b)) = (it.next(), it.next()) {
                if let (Ok(maj), Ok(min)) = (a.parse(), b.parse()) {
                    out.push((maj, min));
                }
            }
        }
    }
    out
}

fn check_engine_loads(engine: &Path) {
    let ldd = command_output("ldd", &[&engine.to_string_lossy()]);
    if !ldd.contains("not found") {
        return;
    }
    let needed = {
        let mut v = glibc_versions(&command_output(
            "objdump",
            &["-T", &engine.to_string_lossy()],
        ));
        v.extend(glibc_versions(&command_output(
            "readelf",
            &["-sW", &engine.to_string_lossy()],
        )));
        v.into_iter().max()
    };
    let host_text = {
        let a = command_output("ldd", &["--version"]);
        if a.is_empty() {
            command_output("getconf", &["GNU_LIBC_VERSION"])
        } else {
            a
        }
    };
    let host = glibc_versions(&host_text).into_iter().next();
    match (needed, host) {
        (Some(n), Some(h)) if n > h => {
            eprintln!(
                "aixodia: this build needs glibc {}.{} and this host has {}.{}",
                n.0, n.1, h.0, h.1
            );
            eprintln!("aixodia: no package fixes that — rebuild the engine on this machine, or install the build for this host");
        }
        _ => eprintln!("aixodia: the engine could not load a shared library it needs"),
    }
}

fn require_prerequisites(c: &Cfg) -> PathBuf {
    load_env(c);
    let engine = engine_path();
    if fs::create_dir_all(&c.home).is_err() {
        die(&format!("cannot create {}", c.home.display()));
    }
    check_engine_loads(&engine);
    engine
}

// --- the owner (gh) ------------------------------------------------------------

fn owner_file() -> PathBuf {
    state_dir().join("owner.json")
}

fn gh_login() -> Option<String> {
    find_in_path("gh")?;
    let api = Command::new("gh")
        .args(["api", "user", "--jq", ".login"])
        .output()
        .ok()?;
    let login = String::from_utf8_lossy(&api.stdout).trim().to_string();
    if !login.is_empty() {
        return Some(login);
    }
    let status = Command::new("gh")
        .arg("auth")
        .arg("status")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    let mut text = String::from_utf8_lossy(&status.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&status.stderr));
    for line in text.lines() {
        if let Some(pos) = line.find("account ") {
            let rest = &line[pos + "account ".len()..];
            let name: String = rest
                .chars()
                .take_while(|ch| !ch.is_whitespace() && *ch != '(')
                .collect();
            if !name.is_empty() {
                return Some(name);
            }
        }
    }
    None
}

fn gh_has_repo_scope() -> bool {
    let Ok(out) = Command::new("gh")
        .args(["auth", "status"])
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    text.to_lowercase().contains("token scopes") && text.contains("'repo'")
}

fn gh_login_with_repo() -> bool {
    Command::new("gh")
        .args([
            "auth",
            "login",
            "--hostname",
            "github.com",
            "--git-protocol",
            "https",
            "--web",
            "--scopes",
            "repo",
        ])
        .stdin(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Installs the GitHub CLI into ~/.local/bin from the official release.
/// Only ever called after the user has agreed, or under AIXODIA_ASSUME_YES=1.
fn existing_owner_login() -> Option<String> {
    let text = fs::read_to_string(owner_file()).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get("login")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn read_line_prompt(prompt: &str) -> String {
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    line.trim().to_string()
}

fn ensure_owner() {
    let file = owner_file();
    let allowed = env_or("AIXODIA_ALLOWED_USERS", "");
    let want = env_or("AIXODIA_OWNER", "");
    let login: Option<String> = if want.is_empty() {
        if existing_owner_login().is_some() {
            if find_in_path("gh").is_some() && !gh_has_repo_scope() && interactive() {
                eprintln!("aixodia: gh is not signed in with the repo scope");
                let _ = gh_login_with_repo();
            }
            return;
        }
        // First run: gh, its login and the repo scope are prerequisites.
        // Missing any of them is fatal — with the remedy printed — rather
        // than starting an engine nobody can sign in to or publish for.
        // (An already-recorded owner took the early return above and is
        // not re-gated here.)
        if find_in_path("gh").is_none() {
            die("gh is not installed — install it first (e.g. sudo apt install gh, or see https://cli.github.com), then run 'aixodia start' again");
        }
        let Some(found_login) = gh_login() else {
            die("gh is not signed in — run 'gh auth login --hostname github.com --git-protocol https --web --scopes repo', then run 'aixodia start' again");
        };
        if !gh_has_repo_scope() {
            die(&format!("gh is signed in as {found_login} without the repo scope — run 'gh auth refresh -s repo', then run 'aixodia start' again"));
        }
        Some(found_login)
    } else {
        Some(want)
    };

    let Some(login) = login else {
        eprintln!("aixodia: no GitHub owner recorded; the engine starts but nobody can sign in");
        return;
    };
    if let Some(parent) = file.parent() {
        if fs::create_dir_all(parent).is_err() {
            die(&format!("cannot create {}", parent.display()));
        }
    }
    let body = serde_json::json!({"login": login, "allowed": allowed}).to_string();
    write_atomic_600(&file, &format!("{body}\n"));
    let shown_allowed = if allowed.is_empty() {
        format!("just {login}")
    } else {
        allowed
    };
    println!("aixodia: owner {login} (allowed: {shown_allowed})");
}

// --- update check before a fresh start ---------------------------------------

fn maybe_update(c: &Cfg, engine: &Path) {
    if std::env::var("AIXODIA_SKIP_UPDATE").as_deref() == Ok("1") {
        return;
    }
    if live_pid(c).is_some() {
        return;
    }
    match Command::new(engine).arg("__update").status() {
        Ok(s) if s.success() => {}
        Ok(s) => eprintln!(
            "aixodia: update check skipped ({}); starting the installed build",
            s.code().unwrap_or(1)
        ),
        Err(e) => eprintln!("aixodia: update check skipped ({e}); starting the installed build"),
    }
}

// --- gateway choice files ------------------------------------------------------

fn gateway_file() -> PathBuf {
    state_dir().join("gateway.json")
}

fn gateway_url_file() -> PathBuf {
    state_dir().join("gateway.url")
}

fn gateway_mode() -> String {
    let Ok(text) = fs::read_to_string(gateway_file()) else {
        return "lan".to_string();
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("mode").and_then(|m| m.as_str()).map(str::to_string))
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "lan".to_string())
}

fn write_gateway_config(mode: &str, token: &str, hostname: &str) {
    let file = gateway_file();
    if let Some(parent) = file.parent() {
        if fs::create_dir_all(parent).is_err() {
            die(&format!("cannot create {}", parent.display()));
        }
    }
    let body = match mode {
        "lan" | "quick" => serde_json::json!({"mode": mode}).to_string(),
        "named" => {
            serde_json::json!({"mode": mode, "token": token, "hostname": hostname}).to_string()
        }
        other => die(&format!("unknown gateway mode '{other}'")),
    };
    write_atomic_600(&file, &format!("{body}\n"));
}

fn wait_gateway_url() -> Option<String> {
    let file = gateway_url_file();
    let limit: u64 = env_or("AIXODIA_TUNNEL_WAIT", "60").parse().unwrap_or(60);
    for _ in 0..(limit * 5) {
        if let Ok(text) = fs::read_to_string(&file) {
            if let Some(first) = text.lines().next() {
                if !first.is_empty() {
                    return Some(first.to_string());
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    None
}

fn reload_gateway(c: &Cfg) {
    let Some(pid) = live_pid(c) else {
        println!("aixodia: the choice applies the next time the engine starts");
        return;
    };
    if unsafe { libc::kill(pid, libc::SIGHUP) } == 0 {
        println!("aixodia: asked the running engine (pid {pid}) to reload the gateway");
    } else {
        eprintln!(
            "aixodia: could not signal the running engine; the choice applies at the next start"
        );
    }
}

fn lan_ip() -> Option<String> {
    let route = command_output("ip", &["-4", "route", "get", "1.1.1.1"]);
    for tok in route.split_whitespace() {
        // handled below by index walk
        let _ = tok;
    }
    let fields: Vec<&str> = route.split_whitespace().collect();
    for (i, f) in fields.iter().enumerate() {
        if *f == "src" {
            if let Some(ip) = fields.get(i + 1) {
                return Some((*ip).to_string());
            }
        }
    }
    let hosts = command_output("hostname", &["-I"]);
    hosts.split_whitespace().next().map(str::to_string)
}

fn ensure_cloudflared() -> Option<PathBuf> {
    let wanted = env_or("AIXODIA_CLOUDFLARED", "cloudflared");
    if let Some(p) = find_in_path(&wanted) {
        return Some(p);
    }
    let sibling = current_exe()
        .parent()
        .map(|d| d.join("cloudflared"))
        .filter(|p| is_executable(p));
    if let Some(p) = sibling {
        return Some(p);
    }
    eprintln!("aixodia: cloudflared is not installed — installing it automatically");
    // apt first, when the host has it. No prompt: choosing a tunnel gateway
    // already asked for exactly this.
    let apt_ok = Command::new("sh")
        .args(["-c", "command -v apt-get >/dev/null 2>&1"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if apt_ok {
        let root = unsafe { libc::geteuid() } == 0;
        let mut cmd = if root {
            Command::new("apt-get")
        } else {
            Command::new("sudo")
        };
        if root {
            cmd.args(["install", "-y", "cloudflared"]);
        } else {
            cmd.args(["apt-get", "install", "-y", "cloudflared"]);
        }
        if cmd.status().map(|s| s.success()).unwrap_or(false) {
            if let Some(p) = find_in_path("cloudflared") {
                return Some(p);
            }
        }
        eprintln!("aixodia: apt could not install cloudflared — falling back to curl");
    }
    // Last resort: the official release binary into the binary's own
    // directory when writable, else ~/.local/bin.
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => {
            eprintln!(
                "aixodia: no cloudflared build for linux/{other}; install cloudflared yourself"
            );
            return None;
        }
    };
    let url = format!("https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-{arch}");
    let exe_dir = current_exe()
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let dest_dir = if fs::metadata(&exe_dir).map(|m| m.is_dir()).unwrap_or(false)
        && fs::File::options()
            .create(true)
            .append(true)
            .open(exe_dir.join(".writetest"))
            .is_ok()
    {
        let _ = fs::remove_file(exe_dir.join(".writetest"));
        exe_dir
    } else {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/bin")
    };
    if fs::create_dir_all(&dest_dir).is_err() {
        return None;
    }
    let dest = dest_dir.join("cloudflared");
    let tmp = dest.with_extension("download");
    let dl = Command::new("curl")
        .args(["-fL", "--retry", "3", "-o"])
        .arg(&tmp)
        .arg(&url)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !dl {
        let _ = fs::remove_file(&tmp);
        eprintln!("aixodia: cannot download {url}");
        return None;
    }
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
    if fs::rename(&tmp, &dest).is_err() {
        let _ = fs::remove_file(&tmp);
        return None;
    }
    println!("aixodia: installed cloudflared to {}", dest.display());
    Some(dest)
}

// --- commands ------------------------------------------------------------------

/// Whether a gateway choice is already on disk. An existing `gateway.json`
/// with a recognised mode counts; anything else is first-run territory.
fn gateway_chosen() -> bool {
    let Ok(text) = fs::read_to_string(gateway_file()) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    matches!(
        v.get("mode").and_then(|m| m.as_str()),
        Some("lan" | "quick" | "named")
    )
}

/// Physical terminal rows a visible line of `len` characters occupies at
/// `cols` columns (a line exactly `cols` long is still one row until the
/// next character wraps it).
fn wrapped_rows(len: usize, cols: usize) -> usize {
    if cols == 0 {
        return 1;
    }
    len.div_ceil(cols).max(1)
}

fn terminal_cols() -> usize {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    for fd in [1, 0] {
        if unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0 && ws.ws_col > 0 {
            return ws.ws_col as usize;
        }
    }
    80
}

fn read_byte_timeout(fd: i32, timeout_ms: i32) -> Option<u8> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let ready = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if ready <= 0 {
        return None;
    }
    let mut byte = [0u8; 1];
    let n = unsafe { libc::read(fd, byte.as_mut_ptr() as *mut libc::c_void, 1) };
    (n == 1).then_some(byte[0])
}

fn select_frame(sel: usize) -> (Vec<String>, Vec<String>) {
    let labels = ["Quick Tunnel", "LAN only"];
    let mut plain = vec!["◆  Choose how phones reach this engine".to_string()];
    let mut styled = vec![
        "\x1b[1;38;2;184;227;231m◆\x1b[0m  \x1b[1mChoose how phones reach this engine\x1b[0m"
            .to_string(),
    ];
    for (i, label) in labels.iter().enumerate() {
        let tag = if i == 0 { " (default)" } else { "" };
        if i == sel {
            plain.push(format!("│  ● {label}{tag}"));
            styled.push(format!(
                "\x1b[38;5;244m│\x1b[0m  \x1b[1;38;2;184;227;231m●\x1b[0m \x1b[1m{label}{tag}\x1b[0m"
            ));
        } else {
            plain.push(format!("│  ○ {label}{tag}"));
            styled.push(format!(
                "\x1b[38;5;244m│\x1b[0m  \x1b[38;5;244m○\x1b[0m \x1b[38;5;244m{label}{tag}\x1b[0m"
            ));
        }
    }
    plain.push("└  ↑↓ navigate • Enter to select".to_string());
    styled.push("\x1b[38;5;244m└\x1b[0m  \x1b[2m↑↓ navigate • Enter to select\x1b[0m".to_string());
    (plain, styled)
}

/// Diff-based redraw, like clack's renderer: wrap first, count the wrapped
/// height, skip unchanged frames, and rewrite only from the first changed
/// line downward (erase-down, then the rest).
fn render_select_frame(
    sel: usize,
    cols: usize,
    prev_plain: &mut Vec<String>,
    prev_styled: &mut Vec<String>,
    prev_height: &mut usize,
) {
    let (plain, styled) = select_frame(sel);
    if plain == *prev_plain && styled == *prev_styled {
        return;
    }
    let mut first = 0;
    while first < styled.len()
        && styled[first] == prev_styled.get(first).cloned().unwrap_or_default()
    {
        first += 1;
    }
    let mut out = String::new();
    if *prev_height > 0 {
        let up = prev_height.saturating_sub(1);
        if up > 0 {
            out.push_str(&format!("\x1b[{up}A"));
        }
        out.push('\r');
        let down: usize = plain[..first]
            .iter()
            .map(|l| wrapped_rows(l.chars().count(), cols))
            .sum();
        if down > 0 {
            out.push_str(&format!("\x1b[{down}B"));
        }
    }
    out.push_str("\x1b[J");
    for (j, line) in styled.iter().enumerate().skip(first) {
        out.push_str(line);
        if j + 1 < styled.len() {
            out.push('\n');
        }
    }
    print!("{out}");
    let _ = std::io::stdout().flush();
    *prev_height = plain
        .iter()
        .map(|l| wrapped_rows(l.chars().count(), cols))
        .sum();
    *prev_plain = plain;
    *prev_styled = styled;
}

/// Arrow-key gateway choice (Quick Tunnel default, or LAN), drawn in place
/// in raw mode like the `opencode pair --remote` prompt. No terminal means
/// no menu: the Quick default is taken silently.
fn choose_gateway_arrow() -> String {
    if !interactive() {
        return "quick".to_string();
    }
    let mut orig: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(0, &mut orig) } != 0 {
        return "quick".to_string();
    }
    struct Restore(libc::termios);
    impl Drop for Restore {
        fn drop(&mut self) {
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, &self.0);
            }
            print!("\x1b[?25h");
            let _ = std::io::stdout().flush();
        }
    }
    let _guard = Restore(orig);
    let mut raw = orig;
    unsafe {
        libc::cfmakeraw(&mut raw);
        libc::tcsetattr(0, libc::TCSANOW, &raw);
    }
    let cols = terminal_cols();
    let keys = ["quick", "lan"];
    let mut sel = 0usize;
    let mut prev_plain: Vec<String> = Vec::new();
    let mut prev_styled: Vec<String> = Vec::new();
    let mut prev_height = 0usize;
    print!("\x1b[?25l");
    render_select_frame(
        sel,
        cols,
        &mut prev_plain,
        &mut prev_styled,
        &mut prev_height,
    );
    loop {
        let Some(byte) = read_byte_timeout(0, -1) else {
            continue;
        };
        match byte {
            b'\n' | b'\r' => break,
            b'1' => {
                sel = 0;
                render_select_frame(
                    sel,
                    cols,
                    &mut prev_plain,
                    &mut prev_styled,
                    &mut prev_height,
                );
                break;
            }
            b'2' => {
                sel = 1;
                render_select_frame(
                    sel,
                    cols,
                    &mut prev_plain,
                    &mut prev_styled,
                    &mut prev_height,
                );
                break;
            }
            b'j' | b'J' | b'k' | b'K' => {
                sel = 1 - sel;
                render_select_frame(
                    sel,
                    cols,
                    &mut prev_plain,
                    &mut prev_styled,
                    &mut prev_height,
                );
            }
            0x1b => {
                let b2 = read_byte_timeout(0, 200);
                let b3 = read_byte_timeout(0, 200);
                match (b2, b3) {
                    (Some(b'['), Some(b'A' | b'B')) | (Some(b'O'), Some(b'A' | b'B')) => {
                        sel = 1 - sel;
                        render_select_frame(
                            sel,
                            cols,
                            &mut prev_plain,
                            &mut prev_styled,
                            &mut prev_height,
                        );
                    }
                    _ => die("installation cancelled before downloading anything"),
                }
            }
            0x03 | b'q' | b'Q' => die("installation cancelled before downloading anything"),
            _ => {}
        }
    }
    println!();
    keys[sel].to_string()
}
fn spawn_supervisor(c: &Cfg, engine: &Path, file: &Path) {
    let _ = fs::remove_file(state_dir().join("engine.stop"));
    rotate_log(c);
    println!(
        "aixodia: starting in the background; state {}",
        c.home.display()
    );
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path(c));
    let Ok(log) = log else {
        die(&format!("cannot open {}", log_path(c).display()));
    };
    let err_log = log
        .try_clone()
        .unwrap_or_else(|_| fs::File::open("/dev/null").expect("devnull"));
    let mut sup = Command::new(engine);
    sup.arg("__supervise")
        .env("AIXODIA_PID_FILE", file)
        .env("AIXODIA_LAUNCH_ENGINE", engine)
        .env("AIXODIA_CHILD_STATE", state_dir())
        .env("AIXODIA_CHILD_BIND", &c.bind)
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(err_log);
    unsafe {
        sup.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    if sup.spawn().is_err() {
        die("cannot start the engine supervisor");
    }
}

enum StartWait {
    Running,
    StillBooting,
    Failed,
}

fn wait_for_engine(c: &Cfg) -> StartWait {
    let mut gone = 0u32;
    for _ in 0..(c.start_wait_s * 5) {
        if live_pid(c).is_some() {
            let pid = pidfile_pid(c).or_else(|| raw_pid(c));
            println!(
                "aixodia: engine running (pid {}), log {}",
                pid.unwrap_or(0),
                log_path(c).display()
            );
            return StartWait::Running;
        }
        match raw_pid(c) {
            Some(raw) if !pid_alive(raw) => {
                gone += 1;
                if gone >= 3 {
                    break;
                }
            }
            _ => gone = 0,
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    if let Some(pid) = pidfile_pid(c) {
        println!(
            "aixodia: engine is still booting after {}s (pid {pid}); watch {}",
            c.start_wait_s,
            log_path(c).display()
        );
        return StartWait::StillBooting;
    }
    StartWait::Failed
}

fn report_start_failure(c: &Cfg, engine: &Path, file: &Path) {
    eprintln!("aixodia: engine exited during startup; last log lines:");
    if let Ok(text) = fs::read_to_string(log_path(c)) {
        let lines: Vec<&str> = text.lines().collect();
        let mut tail = lines.iter().skip(lines.len().saturating_sub(20));
        for l in tail.clone() {
            eprintln!("{l}");
        }
        if tail.any(|l| l.contains("error while loading shared libraries") || l.contains("GLIBC_"))
        {
            eprintln!();
            eprintln!(
                "aixodia: the engine could not load a library it needs, so it could not start."
            );
            check_engine_loads(engine);
        }
    }
    let _ = fs::remove_file(file);
}

fn cmd_start(c: &Cfg) -> i32 {
    let engine = require_prerequisites(c);
    maybe_update(c, &engine);
    ensure_owner();
    if !gateway_chosen() {
        let mode = choose_gateway_arrow();
        write_gateway_config(&mode, "", "");
        println!("aixodia: gateway mode {mode}");
    }
    if gateway_mode() != "lan" {
        match ensure_cloudflared() {
            Some(cf) => std::env::set_var("AIXODIA_CLOUDFLARED", &cf),
            None => die("cloudflared is not installed and could not be downloaded — install it manually (e.g. apt install cloudflared) and run 'aixodia start' again"),
        }
    }
    let file = pid_path(c);

    if let Some(pid) = live_pid(c) {
        let _ = fs::write(&file, format!("{pid}\n"));
        println!("aixodia: engine already running (pid {pid})");
        println!("aixodia: log {}", log_path(c).display());
        std::env::set_var("AIXODIA_STATE_DIR", state_dir());
        if crate::publish_once() != 0 {
            eprintln!("aixodia: could not publish the engine address");
        }
        return 0;
    }

    let _ = fs::remove_file(gateway_url_file());
    if let Some(pid) = pidfile_pid(c) {
        println!("aixodia: pid {pid} is an engine but does not answer healthz; stopping it first");
        cmd_stop(c);
    } else {
        let _ = fs::remove_file(&file);
    }

    spawn_supervisor(c, &engine, &file);
    match wait_for_engine(c) {
        StartWait::Running | StartWait::StillBooting => 0,
        StartWait::Failed => {
            report_start_failure(c, &engine, &file);
            1
        }
    }
}

pub(crate) fn supervise() -> i32 {
    let pid_file = PathBuf::from(env_or(
        "AIXODIA_PID_FILE",
        &pid_path(&cfg()).to_string_lossy(),
    ));
    let engine = PathBuf::from(env_or(
        "AIXODIA_LAUNCH_ENGINE",
        &current_exe().to_string_lossy(),
    ));
    let state = PathBuf::from(env_or(
        "AIXODIA_CHILD_STATE",
        &state_dir().to_string_lossy(),
    ));
    let bind = env_or("AIXODIA_CHILD_BIND", "0.0.0.0");
    let passthrough_cf = std::env::var("AIXODIA_CLOUDFLARED").ok();
    let passthrough_repo = std::env::var("AIXODIA_PAIR_REPO").ok();
    if std::env::set_current_dir(&state).is_err() {
        return 1;
    }
    const SECRET_ENV: &[&str] = &[
        "HF_TOKEN",
        "AUTH_WORKER_URL",
        "AUTH_SYNC_SECRET",
        "ACCESS_TEAM_DOMAIN",
        "ACCESS_APP_AUD",
        "ALLOWED_ORIGINS",
        "ALLOWED_GITHUB_USERS",
        "AIXODIA_MCP_UPSTREAM",
        "AIXODIA_DEVICE_TUNNELS",
        "AIXODIA_TMUX",
        "GITHUB_CLIENT_ID",
        "GITHUB_CLIENT_SECRET",
        "GITHUB_REDIRECT_URI",
    ];
    let stop_marker = state.join("engine.stop");
    loop {
        let mut cmd = Command::new(&engine);
        cmd.arg("serve").stdin(Stdio::null());
        for (k, v) in std::env::vars() {
            if k.starts_with("AIXODIA_") || SECRET_ENV.contains(&k.as_str()) {
                continue;
            }
            cmd.env(&k, &v);
        }
        cmd.env("AIXODIA_STATE_DIR", &state);
        cmd.env("AIXODIA_BIND", &bind);
        if let Some(cf) = &passthrough_cf {
            cmd.env("AIXODIA_CLOUDFLARED", cf);
        }
        if let Some(pr) = &passthrough_repo {
            cmd.env("AIXODIA_PAIR_REPO", pr);
        }
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let mut child = match cmd.spawn() {
            Ok(ch) => ch,
            Err(_) => return 1,
        };
        let _ = fs::write(&pid_file, format!("{}\n", child.id()));
        let status = child.wait();
        let code = match status {
            Ok(s) => s.code().unwrap_or_else(|| 128 + s.signal().unwrap_or(1)),
            Err(_) => 1,
        };
        println!("aixodia: engine exited with status {code}");
        if stop_marker.exists() {
            let _ = fs::remove_file(&stop_marker);
            break;
        }
        if code != 75 {
            break;
        }
        println!("aixodia: starting the installed build");
    }
    0
}

fn cmd_stop(c: &Cfg) -> i32 {
    let file = pid_path(c);
    let (pid, source) = match live_pid(c) {
        Some(p) => (Some(p), "healthz"),
        None => (pidfile_pid(c), "pidfile"),
    };
    let Some(pid) = pid else {
        die("engine is not running");
    };
    let _ = fs::write(state_dir().join("engine.stop"), "");
    if unsafe { libc::kill(pid, libc::SIGTERM) } != 0 {
        die(&format!("cannot send SIGTERM to pid {pid}"));
    }
    for _ in 0..100 {
        if !pid_alive(pid) {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if pid_alive(pid) {
        eprintln!("aixodia: pid {pid} (found via {source}) is still alive after SIGTERM");
        return 1;
    }
    let _ = fs::remove_file(&file);
    let _ = fs::remove_file(gateway_url_file());
    println!("aixodia: engine stopped (pid {pid}, found via {source})");
    0
}

fn cmd_status(c: &Cfg) -> i32 {
    if let Some(body) = healthz(c) {
        println!("{}", body.trim_end());
        return 0;
    }
    let file = pid_path(c);
    if file.exists() {
        eprintln!(
            "aixodia: engine is not running; {} names pid {}",
            file.display(),
            raw_pid(c)
                .map(|p| p.to_string())
                .unwrap_or_else(|| "none".into())
        );
    } else {
        eprintln!("aixodia: engine is not running");
    }
    1
}

fn tail_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let skip = lines.len().saturating_sub(n);
    lines[skip..].join("\n")
}

fn cmd_logs(c: &Cfg, arg: Option<&str>) -> i32 {
    let raw = arg.unwrap_or("40");
    if raw.is_empty() || !raw.chars().all(|ch| ch.is_ascii_digit()) {
        die("log limit must be an integer from 1 to 2000");
    }
    let limit: usize = raw.parse().unwrap_or(0);
    if !(1..=2000).contains(&limit) {
        die("log limit must be from 1 to 2000");
    }
    load_env(c);
    let token = std::env::var("CF_TOKEN").unwrap_or_default();
    if !token.is_empty() {
        let url = format!(
            "{}/api/logs?limit={limit}",
            c.local_url.trim_end_matches('/')
        );
        if let Some(body) = http_get(&url, Some(&token)) {
            println!("{}", body.trim_end());
            return 0;
        }
    }
    let path = log_path(c);
    let Ok(text) = fs::read_to_string(&path) else {
        die(&format!(
            "engine is not running and {} is not readable",
            path.display()
        ));
    };
    println!(
        "aixodia: reading {} (log table unavailable)",
        path.display()
    );
    println!("{}", tail_lines(&text, limit));
    0
}

/// Update to the latest published build, like `opencode upgrade`: stop,
/// replace the binary, start again. The pid is allowed to change — state
/// lives on disk (state dir, tmux holders survive), and clients reconnect
/// to the address the restarted engine re-announces. The same-pid exec
/// swap remains available to the engine's own update watcher; the command
/// does not need it. A failed update still restarts the previous build.
fn cmd_update(c: &Cfg) -> i32 {
    let was_running = live_pid(c).is_some();
    if was_running {
        println!("aixodia: updating the running engine (it will restart into the new build)");
        let rc = cmd_stop(c);
        if rc != 0 {
            return rc;
        }
        // Let the supervisor notice the stop marker and exit before the
        // replacement lands; the download itself takes longer than this.
        std::thread::sleep(Duration::from_millis(300));
    }
    let engine = engine_path();
    let updated = match Command::new(&engine).arg("__update").status() {
        Ok(s) if s.success() => true,
        Ok(s) => {
            eprintln!("aixodia: update failed ({})", s.code().unwrap_or(1));
            false
        }
        Err(e) => {
            eprintln!("aixodia: update failed ({e})");
            false
        }
    };
    if was_running {
        println!("aixodia: restarting into the updated build");
        std::env::set_var("AIXODIA_SKIP_UPDATE", "1");
        let rc = cmd_start(c);
        std::env::remove_var("AIXODIA_SKIP_UPDATE");
        return if updated { rc } else { 1 };
    }
    if updated {
        0
    } else {
        1
    }
}
fn parse_gateway_args(args: &[String]) -> (String, String, String) {
    let mut mode = String::new();
    let mut token = env_or("AIXODIA_TUNNEL_TOKEN", "");
    let mut hostname = env_or("AIXODIA_TUNNEL_HOSTNAME", "");
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "lan" | "quick" | "named" | "status" if mode.is_empty() && i == 0 => {
                mode = args[i].clone();
                i += 1;
            }
            "--token" => {
                i += 1;
                if i >= args.len() { die("--token needs a value"); }
                token = args[i].clone();
                i += 1;
            }
            "--token-file" => {
                i += 1;
                if i >= args.len() { die("--token-file needs a path"); }
                token = read_token_file(&args[i]);
                i += 1;
            }
            "--hostname" => {
                i += 1;
                if i >= args.len() { die("--hostname needs a value"); }
                hostname = args[i].clone();
                i += 1;
            }
            s if s.starts_with("--token=") => { token = s["--token=".len()..].to_string(); i += 1; }
            s if s.starts_with("--token-file=") => { token = read_token_file(&s["--token-file=".len()..]); i += 1; }
            s if s.starts_with("--hostname=") => { hostname = s["--hostname=".len()..].to_string(); i += 1; }
            "-h" | "--help" => { print_usage(); std::process::exit(0); }
            other => die(&format!("usage: aixodia gateway [lan|quick|named [--hostname HOST] [--token TOKEN|--token-file FILE]] (got '{other}')")),
        }
    }
    (mode, token, hostname)
}

fn gateway_status(c: &Cfg) -> i32 {
    let current = gateway_mode();
    println!("aixodia: gateway mode {current}");
    if let Ok(text) = fs::read_to_string(gateway_url_file()) {
        if let Some(first) = text.lines().next() {
            if !first.is_empty() {
                println!("aixodia: public address {first}");
                print_running_hint(c);
                return 0;
            }
        }
    }
    if current != "lan" {
        println!("aixodia: no public address yet; the tunnel is not up");
    } else if let Some(ip) = lan_ip() {
        println!("aixodia: phones on this network use http://{ip}:8787");
    }
    print_running_hint(c);
    0
}

fn apply_gateway(c: &Cfg, mode: &str, token: &str, hostname: &str) -> i32 {
    if token.contains('\n')
        || token.contains('\r')
        || hostname.contains('\n')
        || hostname.contains('\r')
    {
        die("the tunnel token and hostname must be a single line");
    }
    if mode != "lan" && ensure_cloudflared().is_none() {
        die("cloudflared is not installed — install it manually and retry");
    }
    if mode == "named" {
        if hostname.is_empty() {
            die("a named tunnel needs --hostname engine.example.com");
        }
        if token.is_empty() {
            die("a named tunnel needs --token, --token-file, or AIXODIA_TUNNEL_TOKEN");
        }
    }

    write_gateway_config(mode, token, hostname);
    println!("aixodia: gateway mode {mode}");
    let running = live_pid(c);
    let _ = fs::remove_file(gateway_url_file());
    reload_gateway(c);

    if mode == "lan" {
        if let Some(ip) = lan_ip() {
            println!("aixodia: phones on this network use http://{ip}:8787");
        }
        return 0;
    }
    if running.is_none() {
        println!("aixodia: start the engine with 'aixodia start' to bring the tunnel up");
        return 0;
    }
    match wait_gateway_url() {
        Some(base) => println!("aixodia: public address {base}"),
        None => eprintln!(
            "aixodia: cloudflared has not printed an address yet; run 'aixodia gateway status'"
        ),
    }
    0
}

fn cmd_gateway(c: &Cfg, args: &[String]) -> i32 {
    let (mut mode, mut token, mut hostname) = parse_gateway_args(args);
    if mode == "status" {
        return gateway_status(c);
    }
    if mode.is_empty() {
        if !interactive() {
            die("no mode given; use 'aixodia gateway lan|quick|named' (the picker needs a terminal)");
        }
        mode = pick_gateway();
        if mode == "named" {
            if hostname.is_empty() {
                hostname = read_line_prompt("hostname (e.g. engine.example.com): ");
            }
            if token.is_empty() {
                token = read_hidden_prompt("tunnel token (hidden; or set AIXODIA_TUNNEL_TOKEN): ");
            }
        }
    }
    apply_gateway(c, &mode, &token, &hostname)
}

fn print_running_hint(c: &Cfg) {
    if live_pid(c).is_none() {
        println!("aixodia: the engine is not running");
    }
}

fn read_token_file(path: &str) -> String {
    match fs::read_to_string(path) {
        Ok(text) => text.replace(['\r', '\n'], ""),
        Err(_) => die(&format!("cannot read {path}")),
    }
}

fn pick_gateway() -> String {
    println!("aixodia: how should phones reach this engine?");
    println!("  1) This network only (LAN)                    [default]");
    println!("  2) Quick tunnel (trycloudflare.com, no account)");
    println!("  3) Named tunnel (your own Cloudflare hostname)");
    let choice = read_line_prompt("choose [1-3]: ");
    match choice.as_str() {
        "" | "1" => "lan".to_string(),
        "2" => "quick".to_string(),
        "3" => "named".to_string(),
        _ => die("no gateway mode chosen"),
    }
}

fn read_hidden_prompt(prompt: &str) -> String {
    // Echo off while the token is typed; restored even on read failure.
    let saved = Command::new("stty")
        .arg("-g")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let _ = Command::new("stty").arg("-echo").status();
    let value = read_line_prompt(prompt);
    if let Some(s) = saved {
        let _ = Command::new("stty").arg(s).status();
    }
    println!();
    value
}

fn autostart_hook() -> PathBuf {
    let dir = env_or("AIXODIA_AUTOSTART_DIR", "/etc/profile.d");
    PathBuf::from(dir).join("aixodia-autostart.sh")
}

fn cmd_autostart(c: &Cfg, action: Option<&str>) -> i32 {
    let hook = autostart_hook();
    match action {
        None | Some("") => {
            if hook.exists() {
                println!("aixodia: autostart is on ({})", hook.display());
            } else {
                println!("aixodia: autostart is off");
            }
            if env_file(c).exists() {
                println!("aixodia: token is remembered in {}", env_file(c).display());
            }
            if owner_file().exists() {
                println!("aixodia: owner is recorded in {}", owner_file().display());
            }
            return 0;
        }
        Some("off") => {
            if let Ok(sv_dir) = std::env::var("AIXODIA_SV_DIR") {
                let svc = PathBuf::from(&sv_dir).join("service/aixodia");
                if svc.exists() {
                    let _ = Command::new("sv").args(["down", "aixodia"]).status();
                    let _ = fs::remove_dir_all(&svc);
                    let _ = fs::remove_dir_all(PathBuf::from(&sv_dir).join("aixodia"));
                    println!("aixodia: runit service removed");
                }
            }
            if fs::remove_file(&hook).is_err() && hook.exists() {
                die(&format!("cannot remove {}", hook.display()));
            }
            println!("aixodia: autostart is off");
            println!("aixodia: the engine keeps running; 'aixodia stop' ends it");
            return 0;
        }
        Some("on") => {}
        Some(other) => die(&format!("usage: aixodia autostart on|off (got '{other}')")),
    }

    ensure_owner();
    if let Ok(token) = std::env::var("CF_TOKEN") {
        if !token.is_empty() {
            set_var(c, "CF_TOKEN", &token);
            println!(
                "aixodia: token saved to {} (mode 600)",
                env_file(c).display()
            );
        }
    }
    if let Ok(sv_dir) = std::env::var("AIXODIA_SV_DIR") {
        if PathBuf::from(&sv_dir).is_dir() && find_in_path("sv").is_some() {
            install_runit_service(&sv_dir);
        }
    }
    if let Some(parent) = hook.parent() {
        if fs::create_dir_all(parent).is_err() {
            die(&format!("cannot create {}", parent.display()));
        }
    }
    let aixodia_path = find_in_path("aixodia")
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "/usr/local/bin/aixodia".to_string());
    let body = format!(
        "# Written by 'aixodia autostart on'. Starts the engine if it is not already up.\n\
         # Silent on purpose: a login should never wait on a dead tunnel, and a shell\n\
         # that opens while the engine is still booting is not made to wait twice.\n\
         if [ -x \"{aixodia_path}\" ]; then\n  \
           if ! aixodia status >/dev/null 2>&1; then\n    \
             aixodia start >/dev/null 2>&1 || true\n  \
           fi\n\
         fi\n"
    );
    if fs::write(&hook, body).is_err() {
        die(&format!("cannot install {}", hook.display()));
    }
    let _ = fs::set_permissions(&hook, fs::Permissions::from_mode(0o644));
    println!("aixodia: autostart is on ({})", hook.display());
    println!("aixodia: the next shell that opens starts the engine if it is not running");
    0
}

fn install_runit_service(sv_dir: &str) {
    let dir = PathBuf::from(sv_dir).join("aixodia");
    let link = PathBuf::from(sv_dir).join("service/aixodia");
    if fs::create_dir_all(&dir).is_err() {
        die(&format!("cannot create {}", dir.display()));
    }
    let aixodia = find_in_path("aixodia")
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "aixodia".into());
    let run = dir.join("run");
    if fs::write(
        &run,
        format!("#!/bin/sh\nexec 2>&1\nexec {aixodia} serve\n"),
    )
    .is_err()
    {
        die(&format!("cannot write {}", run.display()));
    }
    let _ = fs::set_permissions(&run, fs::Permissions::from_mode(0o755));
    if let Some(parent) = link.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::remove_file(&link);
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        if symlink(&dir, &link).is_err() {
            die(&format!("cannot link {}", link.display()));
        }
    }
    let _ = Command::new("sv").args(["up", "aixodia"]).status();
    println!("aixodia: runit service installed at {}", dir.display());
}

/// `serve` preparation, mirroring the shell launcher's cmd_serve: record
/// the owner, enter the home dir, hand the engine its state dir and bind,
/// and write our own pid where `stop`/`status` will look for it.
pub(crate) fn prepare_serve() {
    let c = cfg();
    load_env(&c);
    if fs::create_dir_all(&c.home).is_err() {
        die(&format!("cannot create {}", c.home.display()));
    }
    ensure_owner();
    if std::env::set_current_dir(&c.home).is_err() {
        die(&format!("cannot enter {}", c.home.display()));
    }
    std::env::set_var("AIXODIA_STATE_DIR", state_dir());
    std::env::set_var("AIXODIA_BIND", &c.bind);
    let _ = fs::write(pid_path(&c), format!("{}\n", std::process::id()));
}

const USAGE: &str = "usage: aixodia <command>\n\
\n\
  start          start the engine in the background (records the gh owner first)\n\
  status         print the running engine's health\n\
  logs [n]       print the latest n log-table entries (default 40), or the\n\
                 engine log file when the engine is not answering\n\
  stop           send SIGTERM to the running engine and clear the pid file\n\
  update         update to the latest build and restart into it when running\n\
  publish        update the GitHub discovery pointer if it has changed\n\
  gateway        choose how phones reach the engine: lan, quick, or named\n\
                 (no argument opens a picker; 'gateway status' reports the\n\
                 current mode and public address)\n\
  autostart on   start the engine whenever a shell opens\n\
  autostart off  forget it and remove that hook\n\
  autostart      report whether the hook is installed\n\
  serve          run the engine in this process, for a supervisor to own\n\
\n\
The owner is the GitHub account `gh` is signed in as; `aixodia start` records it.\n\
The engine publishes its address and name into `<owner>/aixodia-pair` so an app\n\
signed in with the same account finds it.\n\
Nothing here needs a Cloudflare account.\n\
'aixodia gateway quick' gives the engine a public trycloudflare.com address\n\
without an account; 'aixodia gateway named --hostname HOST --token-file FILE'\n\
uses a tunnel the operator created in Cloudflare.\n\
AIXODIA_BIND sets the address the engine listens on\n\
(default 0.0.0.0; set 127.0.0.1 for this machine only).\n\
State, pid file (aixodia.pid) and log (engine.log) live in AIXODIA_HOME, by default ~/.aixodia.\n";

fn print_usage() {
    print!("{USAGE}");
}

/// Entry point for launcher subcommands. Returns the process exit code.
pub(crate) fn main() -> i32 {
    let args: Vec<String> = std::env::args().skip(2).collect();
    let c = cfg();
    match std::env::args().nth(1).as_deref() {
        Some("start" | "run" | "up") => cmd_start(&c),
        Some("stop") => cmd_stop(&c),
        Some("status") => cmd_status(&c),
        Some("logs") => cmd_logs(&c, args.first().map(String::as_str)),
        Some("update") => cmd_update(&c),
        Some("gateway") => cmd_gateway(&c, &args),
        Some("autostart") => cmd_autostart(&c, args.first().map(String::as_str)),
        Some("help" | "-h" | "--help") => {
            print_usage();
            0
        }
        Some(other) => {
            eprintln!("aixodia: unknown command '{other}'");
            eprint!("{USAGE}");
            2
        }
        None => {
            print_usage();
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_parses_from_health_json() {
        assert_eq!(parse_pid(r#"{"ok":true,"pid":4242}"#), Some(4242));
        assert_eq!(parse_pid("not json"), None);
        assert_eq!(parse_pid(r#"{"ok":true}"#), None);
    }

    #[test]
    fn glibc_versions_scan_and_compare() {
        let text = "foo GLIBC_2.17 bar GLIBC_2.34 baz GLIBC_2.34";
        assert_eq!(glibc_versions(text).into_iter().max(), Some((2, 34)));
        assert!(glibc_versions("no versions here").is_empty());
    }

    #[test]
    fn tail_keeps_the_last_lines() {
        assert_eq!(tail_lines("a\nb\nc\nd\n", 2), "c\nd");
        assert_eq!(tail_lines("a\nb\n", 5), "a\nb");
        assert_eq!(tail_lines("", 3), "");
    }

    #[test]
    fn wrapped_rows_counts_physical_rows() {
        assert_eq!(wrapped_rows(0, 80), 1);
        assert_eq!(wrapped_rows(80, 80), 1);
        assert_eq!(wrapped_rows(81, 80), 2);
        assert_eq!(wrapped_rows(160, 80), 2);
        assert_eq!(wrapped_rows(161, 80), 3);
        assert_eq!(wrapped_rows(10, 0), 1);
    }

    #[test]
    fn gateway_mode_reads_the_written_choice() {
        let dir =
            std::env::temp_dir().join(format!("aixodia-launcher-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        std::env::set_var("AIXODIA_STATE_DIR", &dir);
        let _ = fs::remove_file(gateway_file());
        assert!(!gateway_chosen());
        write_gateway_config("quick", "", "");
        assert!(gateway_chosen());
        assert_eq!(gateway_mode(), "quick");
        write_gateway_config("named", "tok", "engine.example.com");
        assert_eq!(gateway_mode(), "named");
        let text = fs::read_to_string(gateway_file()).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["token"], "tok");
        assert_eq!(v["hostname"], "engine.example.com");
        let _ = fs::remove_dir_all(&dir);
        std::env::remove_var("AIXODIA_STATE_DIR");
    }
}
