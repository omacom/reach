use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::core::Layout;
use crate::info;
use crate::ring::Ring;

/// The row of machines, left to right, and when it was last changed. Machines are
/// their host keys, so a renamed one keeps its place. This is also the config file.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Arrangement {
    /// Unix milliseconds. The newest arrangement wins when machines compare theirs.
    #[serde(default, rename = "arranged")]
    pub stamp: u64,
    #[serde(default)]
    pub screens: Vec<String>,
}

impl Arrangement {
    pub fn new(screens: Vec<String>) -> Arrangement {
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        Arrangement { stamp, screens }
    }

    /// Whether this arrangement should replace `other`: it's newer, and ties
    /// are broken by the machines themselves so every machine picks the same.
    pub fn supersedes(&self, other: &Arrangement) -> bool {
        (self.stamp, &self.screens) > (other.stamp, &other.screens)
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    /// The row as it stands: the machines of `arrangement` that are in the Circle.
    pub layout: Layout,
    /// The row as it was set. It can hold a machine this one hasn't heard of yet, or
    /// one that has left the Circle.
    pub arrangement: Arrangement,
    ring: Option<Ring>,
}

impl Config {
    pub fn path() -> PathBuf {
        if let Some(path) = std::env::var_os("REACH_CONFIG").filter(|v| !v.is_empty()) {
            return PathBuf::from(path);
        }
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config"));
        base.join("reach").join("config.toml")
    }

    /// Load the config; a missing file is an empty one (no arrangement yet).
    pub fn load() -> Result<Config, String> {
        Ok(Config::new(read(&Self::path())?, crate::ring::load()))
    }

    pub fn new(arrangement: Arrangement, ring: Option<Ring>) -> Config {
        let me = ring.as_ref().map(|r| r.key.clone()).unwrap_or_default();
        let known = |key: &&String| ring.as_ref().is_some_and(|r| r.name_of(key).is_some());
        let screens = arrangement.screens.iter().filter(known).cloned().collect();
        Config { layout: Layout { screens, me }, arrangement, ring }
    }

    /// This config with `arrangement` in place of its own.
    pub fn with_arrangement(&self, arrangement: Arrangement) -> Config {
        Config::new(arrangement, self.ring.clone())
    }

    /// A new row of the machines called `names`.
    pub fn arrange(&self, names: &[String]) -> Result<Config, String> {
        let mut screens: Vec<String> = vec![];
        for name in names {
            let ring = self.ring.as_ref().ok_or("add a machine to your Circle first: `omarchy circle add <machine>`")?;
            let key = ring.key_of(name).ok_or_else(|| format!("`{name}` isn't in your Circle"))?;
            if screens.iter().any(|s| s == key) {
                return Err(format!("`{name}` is listed twice"));
            }
            screens.push(key.to_string());
        }
        // Past the row it replaces, which can come from a machine whose clock is ahead.
        let mut arrangement = Arrangement::new(screens);
        arrangement.stamp = arrangement.stamp.max(self.arrangement.stamp.saturating_add(1));
        let config = self.with_arrangement(arrangement);
        if names.len() == 1 {
            return Err("a row needs at least two machines (or none, to turn it off)".into());
        }
        if !names.is_empty() && !config.is_arranged() {
            return Err(format!("this machine (`{}`) isn't in the row; add it", config.my_name()));
        }
        Ok(config)
    }

    pub fn in_circle(&self, key: &str) -> bool {
        self.ring.as_ref().is_some_and(|r| r.find(key).is_some())
    }

    /// What the machine with `key` is called now.
    pub fn name(&self, key: &str) -> String {
        self.ring.as_ref().and_then(|r| r.name_of(key)).unwrap_or(key).to_string()
    }

    /// What this machine is called.
    pub fn my_name(&self) -> String {
        self.ring.as_ref().map(|r| r.name.clone()).unwrap_or_else(hostname)
    }

    /// What the machines in the row are called, left to right.
    pub fn row(&self) -> Vec<String> {
        self.layout.screens.iter().map(|key| self.name(key)).collect()
    }

    pub fn describe(&self) -> String {
        let row = self.row();
        if row.is_empty() { "none".into() } else { row.join(" | ") }
    }

    /// Whether this machine has a place in the row.
    pub fn is_arranged(&self) -> bool {
        self.layout.screens.contains(&self.layout.me)
    }

    /// The keys of the other machines in the row.
    pub fn peers(&self) -> impl Iterator<Item = &str> {
        self.layout.screens.iter().map(String::as_str).filter(|s| *s != self.layout.me)
    }
}

/// The arrangement in the file at `path`. One that doesn't parse, or from before machines
/// were keys, counts as none, for the next arrangement to replace.
fn read(path: &Path) -> Result<Arrangement, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(toml::from_str(&text).unwrap_or_else(|e| {
            info!("ignoring {}: {e}", path.display());
            Arrangement::default()
        })),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Arrangement::default()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// How `save_arrangement` treats an arrangement already in the file.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Save {
    /// Write it whatever is there (`reach arrange`: the person asked for it).
    Always,
    /// Write it only over an older one (taking one from another machine, which
    /// mustn't undo a newer `reach arrange` that landed meanwhile).
    IfNewer,
}

/// Write `arrangement` into the config file at `path`. Returns whether it was
/// written. Writers take a lock beside the file and write through their own
/// temporary file, so two saving at once (`reach arrange` and the daemon) can't
/// lose or mix each other's.
pub fn save_arrangement(path: &Path, arrangement: &Arrangement, mode: Save) -> Result<bool, String> {
    use rustix::fs::{FlockOperation, flock};

    let fail = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| fail(&e))?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("toml.lock"))
        .map_err(|e| fail(&e))?;
    // The daemon tries again later instead of waiting, since it has input to pass on.
    let wait = if mode == Save::IfNewer { FlockOperation::NonBlockingLockExclusive } else { FlockOperation::LockExclusive };
    flock(&lock, wait).map_err(|e| fail(&e))?;

    if mode == Save::IfNewer && !arrangement.supersedes(&read(path)?) {
        let _ = flock(&lock, FlockOperation::Unlock);
        return Ok(false);
    }
    let mut out = String::from("# Reach: your machines from left to right, by SSH host key. Set from the Circle panel\n");
    out.push_str("# or with `reach arrange`, and kept in step across your machines.\n");
    out.push_str(&toml::to_string(arrangement).map_err(|e| fail(&e))?);
    // Write to a temporary file of our own and rename, so a reader never sees half a file.
    let tmp = path.with_extension(format!("toml.{}.tmp", std::process::id()));
    let written = std::fs::write(&tmp, out).and_then(|_| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    let _ = flock(&lock, FlockOperation::Unlock);
    written.map(|_| true).map_err(|e| fail(&e))
}

pub fn hostname() -> String {
    rustix::system::uname().nodename().to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Circle seen from the first machine, each written as name=key.
    fn ring(machines: &[&str]) -> Option<Ring> {
        let mut all = machines.iter().map(|m| m.split_once('=').unwrap());
        let (name, key) = all.next().unwrap();
        let peers: Vec<String> = all.map(|(n, k)| format!(r#""{n}": {{"host_key": "{k}"}}"#)).collect();
        crate::ring::parse(&format!(
            r#"{{"self": {{"name": "{name}", "host_key": "{key}"}}, "peers": {{{}}}}}"#,
            peers.join(",")
        ))
    }

    fn row(stamp: u64, keys: &[&str]) -> Arrangement {
        Arrangement { stamp, screens: keys.iter().map(|k| k.to_string()).collect() }
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn a_renamed_machine_keeps_its_place() {
        let c = Config::new(row(1, &["L", "D"]), ring(&["studio=D", "laptop=L"]));
        assert!(c.is_arranged());
        assert_eq!(c.peers().collect::<Vec<_>>(), ["L"]);
        assert_eq!(c.describe(), "laptop | studio");
    }

    #[test]
    fn a_machine_outside_the_circle_is_out_of_the_way_but_not_forgotten() {
        let c = Config::new(row(1, &["L", "X", "D"]), ring(&["desk=D", "laptop=L"]));
        assert_eq!(c.layout.neighbor("D", crate::core::Side::Left), Some("L"));
        // Heard of it by now.
        let c = Config::new(c.arrangement, ring(&["desk=D", "laptop=L", "mini=X"]));
        assert_eq!(c.describe(), "laptop | mini | desk");
        // This machine has no Circle.
        let c = Config::new(c.arrangement, None);
        assert!(!c.is_arranged());
        assert_eq!(c.describe(), "none");
    }

    #[test]
    fn arranges_only_machines_in_the_circle() {
        let c = Config::new(row(0, &[]), ring(&["desk=D", "desk.lab=B", "laptop=L"]));
        assert_eq!(c.arrange(&names(&["laptop", "Desk", "desk.lab"])).unwrap().layout.screens, ["L", "D", "B"]);
        assert_eq!(c.arrange(&[]).unwrap().describe(), "none");
        for bad in [&["laptop", "stranger"][..], &["desk", "desk"], &["desk"], &["laptop", "desk.lab"]] {
            assert!(c.arrange(&names(bad)).is_err(), "{bad:?}");
        }
        assert!(Config::new(row(0, &[]), None).arrange(&names(&["laptop", "desk"])).is_err());
    }

    #[test]
    fn newest_arrangement_wins_and_ties_agree() {
        let (old, new) = (row(1, &["A", "B"]), row(2, &["B", "A"]));
        assert!(new.supersedes(&old));
        assert!(!old.supersedes(&new));
        assert!(!new.supersedes(&new));
        let tie = row(2, &["C", "A"]);
        assert!(tie.supersedes(&new) != new.supersedes(&tie));
        assert!(old.supersedes(&Arrangement::default()));
    }

    #[test]
    fn saves_newer_rows_and_replaces_files_it_cant_use() {
        let dir = std::env::temp_dir().join(format!("reach-config-test-{}", std::process::id()));
        let path = dir.join("config.toml");

        let first = row(42, &["ssh-ed25519 AAAA+/=", "B"]);
        assert!(save_arrangement(&path, &first, Save::Always).unwrap());
        assert_eq!(read(&path).unwrap(), first);
        // Taking one from another machine never overwrites a newer one.
        assert!(!save_arrangement(&path, &row(41, &["Z", "A"]), Save::IfNewer).unwrap());
        assert!(save_arrangement(&path, &row(43, &["B", "A"]), Save::IfNewer).unwrap());
        assert_eq!(read(&path).unwrap(), row(43, &["B", "A"]));

        for old in ["screens = [", "name = \"desk\"\nscreens = [\"desk\", \"laptop\"]\n[addresses]\nlaptop = \"x\""] {
            std::fs::write(&path, old).unwrap();
            assert!(!Config::new(read(&path).unwrap(), ring(&["desk=D", "laptop=L"])).is_arranged());
            assert!(save_arrangement(&path, &first, Save::IfNewer).unwrap());
            assert_eq!(read(&path).unwrap(), first);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
