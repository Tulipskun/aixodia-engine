//! The `gateway` command and the gateway choice files it reads/writes.

use super::cmds::print_usage;
use super::*;

// --- gateway choice files ------------------------------------------------------

pub(crate) fn gateway_file() -> PathBuf {
    state_dir().join("gateway.json")
}

pub(crate) fn gateway_url_file() -> PathBuf {
    state_dir().join("gateway.url")
}

pub(crate) fn gateway_mode() -> String {
    let Ok(text) = fs::read_to_string(gateway_file()) else {
        return "lan".to_string();
    };
    serde_json::from_str::<serde_json::Value>(&text)
        .ok()
        .and_then(|v| v.get("mode").and_then(|m| m.as_str()).map(str::to_string))
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "lan".to_string())
}

pub(crate) fn write_gateway_config(mode: &str, token: &str, hostname: &str) {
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

pub(crate) fn wait_gateway_url() -> Option<String> {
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

pub(crate) fn reload_gateway(c: &Cfg) {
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

pub(crate) fn lan_ip() -> Option<String> {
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

/// Whether a gateway choice is already on disk. An existing `gateway.json`
/// with a recognised mode counts; anything else is first-run territory.
pub(crate) fn gateway_chosen() -> bool {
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

pub(crate) fn parse_gateway_args(args: &[String]) -> (String, String, String) {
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

pub(crate) fn gateway_status(c: &Cfg) -> i32 {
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

pub(crate) fn apply_gateway(c: &Cfg, mode: &str, token: &str, hostname: &str) -> i32 {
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

pub(crate) fn cmd_gateway(c: &Cfg, args: &[String]) -> i32 {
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

pub(crate) fn print_running_hint(c: &Cfg) {
    if live_pid(c).is_none() {
        println!("aixodia: the engine is not running");
    }
}

pub(crate) fn read_token_file(path: &str) -> String {
    match fs::read_to_string(path) {
        Ok(text) => text.replace(['\r', '\n'], ""),
        Err(_) => die(&format!("cannot read {path}")),
    }
}

pub(crate) fn pick_gateway() -> String {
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

pub(crate) fn read_hidden_prompt(prompt: &str) -> String {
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
