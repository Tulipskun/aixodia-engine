//! Can the engine load here at all, and getting cloudflared installed when a tunnel mode needs it.

use super::*;

// --- can the engine load at all? ---------------------------------------------

pub(crate) fn command_output(program: &str, args: &[&str]) -> String {
    match Command::new(program).args(args).output() {
        Ok(out) => {
            let mut s = String::from_utf8_lossy(&out.stdout).to_string();
            s.push_str(&String::from_utf8_lossy(&out.stderr));
            s
        }
        Err(_) => String::new(),
    }
}

pub(crate) fn glibc_versions(text: &str) -> Vec<(u64, u64)> {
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

pub(crate) fn check_engine_loads(engine: &Path) {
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
    let host = glibc_versions(&host_text).into_iter().max();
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

pub(crate) fn require_prerequisites(c: &Cfg) -> PathBuf {
    let engine = engine_path();
    if fs::create_dir_all(&c.home).is_err() {
        die(&format!("cannot create {}", c.home.display()));
    }
    check_engine_loads(&engine);
    engine
}

pub(crate) fn ensure_cloudflared() -> Option<PathBuf> {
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
    let writetest = exe_dir.join(format!(".writetest-{}", std::process::id()));
    let dest_dir = if fs::metadata(&exe_dir).map(|m| m.is_dir()).unwrap_or(false)
        && fs::File::options()
            .create_new(true)
            .write(true)
            .open(&writetest)
            .is_ok()
    {
        let _ = fs::remove_file(&writetest);
        exe_dir
    } else {
        PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".local/bin")
    };
    if fs::create_dir_all(&dest_dir).is_err() {
        return None;
    }
    let dest = dest_dir.join("cloudflared");
    let tmp = dest_dir.join(format!("cloudflared.download-{}", std::process::id()));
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
