//! The gh owner: who recorded this machine may serve.

use super::*;

// --- the owner (gh) ------------------------------------------------------------

pub(crate) fn owner_file() -> PathBuf {
    state_dir().join("owner.json")
}

pub(crate) fn gh_login() -> Option<String> {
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

pub(crate) fn gh_has_repo_scope() -> bool {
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

pub(crate) fn gh_login_with_repo() -> bool {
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
pub(crate) fn existing_owner_login() -> Option<String> {
    let text = fs::read_to_string(owner_file()).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get("login")?
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

pub(crate) fn read_line_prompt(prompt: &str) -> String {
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    line.trim().to_string()
}

pub(crate) fn ensure_owner() {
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
