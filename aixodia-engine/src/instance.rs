//! Which engine this is.
//!
//! The engine used to name itself so that several machines could share one
//! public domain: each one claimed a tunnel and a path segment under the
//! deployment's hostname. There is no deployment any more — an engine answers
//! on the LAN address of the machine it runs on — but the name is still worth
//! keeping: it is what `/healthz` reports, what the logs are tagged with, and
//! what the state directory's instance is called.
//!
//! The name is the machine's hostname when that is usable, and the machine id
//! otherwise. Nothing sets it from outside: a name that a second variable could
//! change is a second thing an install can get wrong, and two machines that
//! answered to one name was exactly the failure the name file was added to
//! avoid.
//!
//! `/etc/machine-id` is not always a file on a disk: on a container host it is
//! commonly a per-boot tmpfs. The first name chosen is therefore written down
//! in the state directory, which is the thing that survives a reboot, and
//! believed from then on.

use std::path::Path;

use anyhow::anyhow;

/// The keys belonging to this machine.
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

    /// The name this machine is known by.
    pub fn name(&self) -> &str {
        &self.name
    }
}

/// The name this machine was given on its first start, beside the engine's
/// other state.
const NAME_FILE: &str = "instance.name";

/// The name of this machine.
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
/// segment.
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

/// Records the name for the next start. A failure is reported but not fatal: a
/// read-only state directory has already been complained about elsewhere.
fn remember_name(dir: &Path, name: &str) {
    // Temp + rename: a concurrent reader must never observe a truncated
    // (empty) name file, which reads as "no name recorded" and re-derives a
    // different identity.
    let temp = dir.join(format!(".{NAME_FILE}.{}", std::process::id()));
    let result = std::fs::create_dir_all(dir).and_then(|()| {
        std::fs::write(&temp, format!("{name}\n"))?;
        std::fs::rename(&temp, dir.join(NAME_FILE))
    });
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    if let Err(err) = result {
        tracing::warn!(
            "instance: cannot record the name in {}: {err}",
            dir.join(NAME_FILE).display()
        );
    }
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
    fn a_name_is_a_path_segment_and_never_changes_between_lookups() {
        let _env = crate::env_guard();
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
        assert_eq!(host_name().unwrap(), host, "the hostname is used as it is");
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
        let _env = crate::env_guard();
        std::env::set_var("AIXODIA_INSTANCE", "phone-2");
        let name = machine_name().expect("this machine can name itself");
        std::env::remove_var("AIXODIA_INSTANCE");
        assert_ne!(name, "phone-2", "the name is not settable");
        assert_eq!(name, machine_name().unwrap(), "the name is stable");
    }
}
