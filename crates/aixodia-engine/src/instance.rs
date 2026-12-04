//! Which engine this is, when several machines share one public domain.
//!
//! Each machine runs its own engine on `127.0.0.1:8787`, behind its own Named
//! Tunnel. What they cannot share is the Workers KV namespace: `daemon/url` and
//! `tunnel_token` are single keys, so the second machine to start would publish
//! over the first one and both would dial the same tunnel.
//!
//! The engine therefore names itself, and names itself the same way every time
//! it starts on that machine: by the hostname the machine already has. Nothing
//! has to be configured — `CF_TOKEN` remains the only variable an install
//! needs — and two machines can never share a name unless their hostnames are
//! the same. The hostname is preferred because on a managed host it is the
//! server's own identifier (a panel sets it from the server uuid), while
//! `/etc/machine-id` there is commonly a per-boot tmpfs; the machine id is the
//! name for a host whose hostname cannot be a path segment.
//!
//! The name is the host and nothing else: an install reads `CF_TOKEN` and no
//! other variable, so there is nothing here for a person to type.
//!
//! The name is all this module decides. The tunnel and the hostname behind it
//! are made by [`crate::provision`] on the first start, so a fresh host needs
//! `CF_TOKEN` and nothing a person has to type.
//!
//! The name is recorded in the state directory the first time it is chosen.
//! `/etc/machine-id` is not always a file on a disk: on a container host it is
//! commonly a per-boot tmpfs, so deriving the name again after a restart would
//! strand the tunnel and the KV keys of the previous boot under a name nothing
//! answers to. The state directory is the thing that survives a reboot, so the
//! first name is written there and believed from then on.
//!
//! The tunnel and the public hostname are created under a second, separate
//! label: a digest of the hardware the host runs on and this name. Neither half
//! is enough alone — a hostname is easy to repeat, and DMI is identical for
//! every container on one physical host — so the tunnel is named by both.

use std::path::Path;

use anyhow::anyhow;

/// The prefix every per-machine key lives under, and the path segment the
/// gateway resolves.
pub const KEY_ROOT: &str = "instances";

/// The KV keys belonging to this machine.
#[derive(Clone, Debug)]
pub struct Keys {
    name: String,
}

impl Keys {
    /// The keys of this machine, named from its machine identity.
    pub fn for_this_machine() -> anyhow::Result<Self> {
        Ok(Self {
            name: machine_name()?,
        })
    }

    /// The name this machine is known by, in KV and in the public path.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The key this machine reads and writes for `base`.
    pub fn key(&self, base: &str) -> String {
        format!("{KEY_ROOT}/{}/{base}", self.name)
    }
}

/// The name this machine was given on its first start, beside the engine's
/// other state.
const NAME_FILE: &str = "instance.name";

/// The name of this machine, as it appears in a KV key and a public URL.
pub fn machine_name() -> anyhow::Result<String> {
    let dir = aixodia_state::state_dir();
    if let Some(name) = recorded_name(&dir) {
        return Ok(name);
    }
    let name = host_name()?;
    remember_name(&dir, &name);
    Ok(name)
}

/// The hostname itself, or the machine id when the hostname cannot be a path
/// segment. The name is not hashed or prefixed: a host that calls itself
/// `25a8b2a0-e16f-4215-9b9e-76dbd6d7e28f` is addressed by that name, which is
/// what makes it recognisable in a URL and in the panel.
fn host_name() -> anyhow::Result<String> {
    for path in ["/proc/sys/kernel/hostname", "/etc/machine-id"] {
        if let Some(name) = read_first_line(path) {
            if aixodia_state::valid_instance_name(&name) {
                return Ok(name);
            }
        }
    }
    Err(anyhow!(
        "this machine has no hostname and no /etc/machine-id usable as a name"
    ))
}

/// The name written down by an earlier start, if it is still a usable one.
fn recorded_name(dir: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(dir.join(NAME_FILE)).ok()?;
    let name = raw.lines().next().unwrap_or_default().trim().to_string();
    aixodia_state::valid_instance_name(&name).then_some(name)
}

/// Records the name for the next start. A failure is reported but not fatal:
/// the tunnel this process is about to provision is the urgent thing, and a
/// read-only state directory has already been complained about elsewhere.
fn remember_name(dir: &Path, name: &str) {
    if let Err(err) = std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(dir.join(NAME_FILE), format!("{name}\n")))
    {
        tracing::warn!(
            "instance: cannot record the name in {}: {err}",
            dir.join(NAME_FILE).display()
        );
    }
}

/// The label this machine's tunnel and public hostname are created under: a
/// digest of the hardware it runs on and the name it was given.
///
/// Neither half is enough alone. A hostname is easy to repeat — a template, a
/// panel that reuses one — and DMI is identical for every container on a
/// physical host. Together they name one engine, and sixteen hex digits are
/// short enough to read in a URL.
pub fn tunnel_label(instance: &str) -> String {
    use sha2::Digest as _;
    let mut digest = sha2::Sha256::new();
    digest.update(hardware_id().as_bytes());
    digest.update(b"\n");
    digest.update(instance.as_bytes());
    let digest = digest.finalize();
    digest
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The readable DMI fields that say which hardware this is, one per line.
///
/// `product_uuid` and the serial numbers are usually readable only by root with
/// `CAP_DAC_OVERRIDE`, which a container often does not have; the vendor, model
/// and board are world-readable and are what is left.
fn hardware_id() -> String {
    ["sys_vendor", "product_name", "board_name", "board_version"]
        .iter()
        .filter_map(|field| read_first_line(&format!("/sys/class/dmi/id/{field}")))
        .collect::<Vec<_>>()
        .join("\n")
}

fn read_first_line(path: &str) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let line = raw.lines().next().unwrap_or_default().trim().to_string();
    (!line.is_empty()).then_some(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_key_is_this_machines_own() {
        let keys = Keys {
            name: "work-1".to_string(),
        };
        assert_eq!(keys.key("tunnel_token"), "instances/work-1/tunnel_token");
        assert_eq!(keys.key("daemon/url"), "instances/work-1/daemon/url");
        assert_eq!(keys.name(), "work-1");
        assert_eq!(keys.key("tunnel_url"), "instances/work-1/tunnel_url");
    }

    #[test]
    fn a_name_is_a_path_segment_and_never_changes_between_lookups() {
        let name = machine_name().expect("this machine can name itself");
        assert!(aixodia_state::valid_instance_name(&name), "{name}");
        assert_eq!(
            name,
            machine_name().expect("stable"),
            "the name must be stable"
        );
    }

    #[test]
    fn the_name_is_the_hostname_itself() {
        let Some(host) = read_first_line("/proc/sys/kernel/hostname") else {
            return; // a host with no hostname falls back to the machine id
        };
        if !aixodia_state::valid_instance_name(&host) {
            return; // an unusable hostname falls back to the machine id
        }
        assert_eq!(
            host_name().unwrap(),
            host,
            "the hostname is used as it is, not hashed or prefixed"
        );
    }

    #[test]
    fn a_tunnel_label_mixes_the_hardware_and_the_name() {
        let label = tunnel_label("work-1");
        assert_eq!(label.len(), 16, "eight bytes, readable in a URL: {label}");
        assert!(label.chars().all(|c| c.is_ascii_hexdigit()), "{label}");
        assert_eq!(label, tunnel_label("work-1"), "stable across starts");
        assert_ne!(label, tunnel_label("work-2"), "the name is part of it");
    }

    #[test]
    fn a_recorded_name_is_believed_and_an_unusable_one_is_not() {
        let dir = std::env::temp_dir().join(format!("aixodia-name-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(dir.join(NAME_FILE));

        assert_eq!(recorded_name(&dir), None, "nothing recorded yet");
        remember_name(&dir, "m-0a1b2c3d");
        assert_eq!(
            recorded_name(&dir).as_deref(),
            Some("m-0a1b2c3d"),
            "the name survives the reboot that rewrote /etc/machine-id"
        );

        std::fs::write(dir.join(NAME_FILE), "not a name\n").unwrap();
        assert_eq!(recorded_name(&dir), None, "a bad record is not believed");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn no_variable_can_rename_this_machine() {
        // An install reads `CF_TOKEN` and nothing else; a name that could be set
        // from outside would be a second variable to get wrong, and two machines
        // pointed at one name is exactly what the name file avoids.
        std::env::set_var("AIXODIA_INSTANCE", "phone-2");
        let name = machine_name().expect("this machine can name itself");
        std::env::remove_var("AIXODIA_INSTANCE");
        assert_ne!(name, "phone-2", "the name is not settable");
        assert_eq!(name, machine_name().unwrap(), "the name is stable");
    }
}
