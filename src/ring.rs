//! Omarchy Circle: this person's machines, which all let each other in over SSH
//! with pinned host keys (`omarchy circle`). How they're connected is Circle's
//! business. Reach only asks it for a connection, and listens on no network:
//! `ssh <machine> reach accept` hands the connection to the
//! Reach running there through a socket only its own user can open.

use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

use rustix::fs::{FlockOperation, OFlags, fcntl_setfl, flock};

/// Firewalls limit how fast one address may open SSH connections (Omarchy's
/// refuses the sixth within 30 seconds), and everything else on Circle shares
/// that limit, so a machine where Reach isn't answering is tried this often.
const RETRY_EVERY: Duration = Duration::from_secs(15);
/// Reaching a machine and logging in to it takes longer than a TCP connect.
const SSH_CONNECT_SECONDS: u32 = 5;
/// Remote SSH commands wrap `reach accept` in POSIX `sh -c` with common macOS
/// install directories appended to `PATH` so non-interactive SSH sessions (which
/// skip login profiles like `~/.zprofile` and work across bash/zsh/fish) still
/// find Homebrew, Cargo, `/usr/local/bin`, or `Reach.app` installs.
const ACCEPT_CMD: &str = "/bin/sh -c 'PATH=\"${PATH:+$PATH:}/opt/homebrew/bin:/usr/local/bin:$HOME/.cargo/bin:/Applications/Reach.app/Contents/MacOS\" exec reach accept'";
const ACCEPT_CHECK_CMD: &str = "/bin/sh -c 'PATH=\"${PATH:+$PATH:}/opt/homebrew/bin:/usr/local/bin:$HOME/.cargo/bin:/Applications/Reach.app/Contents/MacOS\" exec reach accept --check'";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Ring {
    /// This machine's name in the ring.
    pub name: String,
    /// Its host key, which is what makes it the same machine under any name.
    pub key: String,
    pub machines: Vec<Machine>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Machine {
    pub name: String,
    pub key: String,
    /// Its .local name on its own network, if it has one.
    pub lan_host: Option<String>,
}

impl Ring {
    pub fn find(&self, key: &str) -> Option<&Machine> {
        self.machines.iter().find(|m| m.key == key)
    }

    /// The key of the machine called `name`, this one included.
    pub fn key_of(&self, name: &str) -> Option<&str> {
        self.all().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, key)| key)
    }

    /// What the machine with `key` is called now, this one included.
    pub fn name_of(&self, key: &str) -> Option<&str> {
        self.all().find(|(_, k)| *k == key).map(|(name, _)| name)
    }

    fn all(&self) -> impl Iterator<Item = (&str, &str)> {
        let others = self.machines.iter().map(|m| (m.name.as_str(), m.key.as_str()));
        std::iter::once((self.name.as_str(), self.key.as_str())).chain(others)
    }
}

/// What Reach needs from Circle.
pub trait Carrier: Send + Sync {
    fn ring(&self) -> Option<Ring>;
    fn listen(&self) -> io::Result<UnixListener>;
    fn connect(&self, machine: &str) -> io::Result<Tunnel>;
    fn retry_every(&self) -> Duration;
    fn head_start(&self) -> Duration {
        Duration::from_secs(6)
    }
    /// Whether an unarranged machine should proactively dial Circle peers so an
    /// arrangement created on another machine can sync over the connection.
    fn dial_unarranged(&self) -> bool {
        false
    }
}

/// The Circle on this machine.
pub struct Circle;

impl Carrier for Circle {
    fn ring(&self) -> Option<Ring> {
        load()
    }
    fn listen(&self) -> io::Result<UnixListener> {
        listen_at(&socket_path())
    }
    fn connect(&self, machine: &str) -> io::Result<Tunnel> {
        tunnel(ssh(machine, ACCEPT_CMD))
    }
    fn retry_every(&self) -> Duration {
        RETRY_EVERY
    }
    fn head_start(&self) -> Duration {
        // On macOS, Remote Login (sshd) is typically off, so wait briefly rather than
        // 6s before dialing out to the Omarchy peer.
        #[cfg(target_os = "macos")]
        {
            Duration::from_secs(1)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Duration::from_secs(6)
        }
    }
    fn dial_unarranged(&self) -> bool {
        // On macOS with Remote Login off, Omarchy cannot dial in first, so an
        // unarranged Mac dials its Circle peers to receive the saved arrangement.
        cfg!(target_os = "macos")
    }
}

/// Circle keeps its files here whatever XDG_CONFIG_HOME says, since machines
/// coming in over SSH don't know a session's variables.
fn config_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(".config/omarchy")
}

/// Where Circle lists the machines.
pub fn path() -> PathBuf {
    config_dir().join("circle.json")
}

/// The ring this machine is in, if there's another machine in it.
pub fn load() -> Option<Ring> {
    parse(&std::fs::read_to_string(path()).ok()?)
}

pub fn parse(json: &str) -> Option<Ring> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let text = |v: &serde_json::Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let (name, key) = (text(&value["self"]["name"])?, text(&value["self"]["host_key"])?);
    let machines: Vec<Machine> = value["peers"]
        .as_object()?
        .iter()
        .filter(|(name, peer)| valid_name(name) && peer["removed"].as_bool() != Some(true))
        .filter_map(|(name, peer)| {
            Some(Machine {
                name: name.clone(),
                key: text(&peer["host_key"])?,
                lan_host: text(&peer["lan_host"]).filter(|h| h.ends_with(".local")),
            })
        })
        .collect();
    (!machines.is_empty()).then_some(Ring { name, key, machines })
}

/// Ring names go on ssh's command line, so nothing that reads as an option.
fn valid_name(name: &str) -> bool {
    name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn socket_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        // Always place sockets inside a Reach-owned subdirectory so we never
        // alter permissions on a caller-provided shared XDG_RUNTIME_DIR.
        let dir = match std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            Some(xdg) => PathBuf::from(xdg).join("reach"),
            None => PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
                .join("Library/Caches/org.omarchy.reach"),
        };
        dir.join("reach.sock")
    }
    #[cfg(not(target_os = "macos"))]
    {
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(format!("/run/user/{}", rustix::process::getuid().as_raw())));
        dir.join("reach.sock")
    }
}

fn ensure_runtime_dir(path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        #[cfg(target_os = "macos")]
        {
            // Only tighten permissions on our own dedicated directory, never on a parent XDG_RUNTIME_DIR.
            let owned = dir.file_name().is_some_and(|n| n == "reach" || n == "org.omarchy.reach");
            if owned {
                let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
            }
        }
    }
    Ok(())
}

/// Held for as long as Reach runs, so there's only ever one.
pub fn only_one() -> Result<File, String> {
    let lock_path = socket_path().with_extension("lock");
    ensure_runtime_dir(&lock_path).map_err(|e| e.to_string())?;
    let lock = File::create(&lock_path).map_err(|e| e.to_string())?;
    flock(&lock, FlockOperation::NonBlockingLockExclusive).map_err(|_| "Reach is already running")?;
    Ok(lock)
}

/// Listen for machines arriving through `reach accept`.
fn listen_at(path: &Path) -> io::Result<UnixListener> {
    ensure_runtime_dir(path)?;
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

fn ssh(machine: &str, command: &str) -> Command {
    let mut ssh = Command::new("ssh");
    ssh.arg("-F").arg(config_dir().join("circle").join("ssh_config"));
    for option in [
        "BatchMode=yes",
        // A connection of its own, so nothing else sharing one slows input down.
        "ControlMaster=no",
        "ControlPath=none",
        "IPQoS=ef",
    ] {
        ssh.args(["-o", option]);
    }
    ssh.arg("-o").arg(format!("ConnectTimeout={SSH_CONNECT_SECONDS}"));
    ssh.args(["-T", "--", machine, command]);
    ssh
}

/// A connection to Reach on another machine, and the ssh carrying it.
pub struct Tunnel {
    pub stream: UnixStream,
    child: Option<Child>,
}

fn tunnel(mut command: Command) -> io::Result<Tunnel> {
    let (ours, theirs) = UnixStream::pair()?;
    let input = OwnedFd::from(theirs.try_clone()?);
    let child = command.stdin(input).stdout(OwnedFd::from(theirs)).stderr(Stdio::piped()).spawn()?;
    Ok(Tunnel { stream: ours, child: Some(child) })
}

impl Tunnel {
    /// A connection with no ssh behind it.
    #[cfg(test)]
    pub fn direct(stream: UnixStream) -> Tunnel {
        Tunnel { stream, child: None }
    }

    /// Leave ssh running until the connection closes, then clean up after it.
    pub fn keep(self) -> UnixStream {
        if let Some(mut child) = self.child {
            thread::spawn(move || {
                if let Some(mut stderr) = child.stderr.take() {
                    let _ = io::copy(&mut stderr, &mut io::sink());
                }
                let _ = child.wait();
            });
        }
        self.stream
    }

    /// Give up on it, with ssh's own reason if it had one.
    pub fn fail(self, error: io::Error) -> io::Error {
        let _ = self.stream.shutdown(Shutdown::Both);
        let Some(mut child) = self.child else { return error };
        // When ssh has already quit, killing it does nothing and its reason is there to read.
        let _ = child.kill();
        let _ = child.wait();
        let mut said = vec![];
        if let Some(mut stderr) = child.stderr.take() {
            // Only what's there: a ProxyCommand that outlives ssh keeps this open.
            let _ = fcntl_setfl(&stderr, OFlags::NONBLOCK);
            let _ = stderr.read_to_end(&mut said);
        }
        match String::from_utf8_lossy(&said).lines().rev().map(str::trim).find(|l| !l.is_empty()) {
            Some(reason) => io::Error::other(reason.to_string()),
            None => error,
        }
    }
}

/// Whether Reach answers on another machine, without connecting to it for real.
pub fn check(machine: &str) -> Result<(), String> {
    let out = ssh(machine, ACCEPT_CHECK_CMD).stdin(Stdio::null()).output().map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr);
    Err(said.lines().rev().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no answer").to_string())
}

/// `reach accept`, run over SSH by another machine: join its connection to the
/// Reach running here.
pub fn accept(check: bool) -> Result<(), String> {
    let stream = UnixStream::connect(socket_path()).map_err(|_| "Reach isn't running there".to_string())?;
    if check {
        return Ok(());
    }
    // Straight to the file descriptors: Rust's stdout holds back anything without a newline.
    let input = File::from(io::stdin().as_fd().try_clone_to_owned().map_err(|e| e.to_string())?);
    let output = File::from(io::stdout().as_fd().try_clone_to_owned().map_err(|e| e.to_string())?);
    let incoming = stream.try_clone().map_err(|e| e.to_string())?;
    thread::spawn(move || {
        let _ = pump(input, &incoming);
        let _ = incoming.shutdown(Shutdown::Both);
    });
    // Either side hanging up is how these end.
    let _ = pump(&stream, output);
    Ok(())
}

fn pump(mut from: impl Read, mut to: impl Write) -> io::Result<()> {
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(n) => to.write_all(&buffer[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn join(_args: &[String]) -> Result<(), String> {
    Err("`reach join` is for macOS; on Omarchy use `omarchy circle add <machine>`".into())
}

/// Join an Omarchy machine's Circle over SSH from macOS without requiring
/// `omarchy-circle` locally or Remote Login (`sshd`) on macOS.
///
/// Usage: `reach join <user@host> [--name <local-name>] [--peer-name <remote-name>] [--identity <ssh-key>] [--lan-host <peer.local>]`
#[cfg(target_os = "macos")]
pub fn join(args: &[String]) -> Result<(), String> {
    let mut target: Option<String> = None;
    let mut local_name: Option<String> = None;
    let mut peer_name_override: Option<String> = None;
    let mut identity: Option<String> = None;
    let mut peer_lan_override: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--name" => {
                i += 1;
                local_name = Some(args.get(i).ok_or("--name requires a value")?.clone());
            }
            "--peer-name" => {
                i += 1;
                peer_name_override = Some(args.get(i).ok_or("--peer-name requires a value")?.clone());
            }
            "-i" | "--identity" => {
                i += 1;
                identity = Some(args.get(i).ok_or("--identity requires a path")?.clone());
            }
            "--lan-host" => {
                i += 1;
                peer_lan_override = Some(args.get(i).ok_or("--lan-host requires a value")?.clone());
            }
            "-h" | "--help" => {
                println!(
                    "Usage: reach join <user@host> [--name <local-name>] [--peer-name <remote-name>] [--identity <key>] [--lan-host <peer.local>]"
                );
                return Ok(());
            }
            arg if arg.starts_with('-') => {
                return Err(format!("unknown option `{arg}` for `reach join`"));
            }
            arg => {
                if target.is_some() {
                    return Err(format!("unexpected extra argument `{arg}` for `reach join`"));
                }
                target = Some(arg.to_string());
            }
        }
        i += 1;
    }

    let target = target.ok_or(
        "usage: reach join <user@host> [--name <local-name>] [--peer-name <remote-name>] [--identity <key>]",
    )?;
    if target.is_empty() || target.starts_with('-') || target.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!("invalid SSH target `{target}`"));
    }

    // Validate all user-supplied flags locally BEFORE running any remote SSH command.
    let validated_peer_override = match peer_name_override {
        Some(ref n) => Some(sanitize_ring_name(n)?),
        None => None,
    };
    if let Some(ref lan) = peer_lan_override {
        validate_ssh_hostname(lan)?;
    }
    if let Some(ref id) = identity {
        validate_ssh_path(id)?;
    }

    // Resolve effective SSH hostname, user, and port via `ssh -G` so SSH aliases
    // and non-default `Port` entries in ~/.ssh/config work seamlessly.
    let resolved_ssh = resolve_ssh_target(&target, identity.as_deref())?;
    let effective_host = validate_ssh_hostname(&resolved_ssh.hostname)?;
    let effective_port = validate_ssh_port(resolved_ssh.port)?;
    let explicit_user = match target.split_once('@') {
        Some((u, _)) if !u.is_empty() => Some(validate_ssh_user(u)?),
        _ => resolved_ssh
            .user
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(validate_ssh_user)
            .transpose()?,
    };

    let existing_local = std::fs::read_to_string(path())
        .ok()
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());

    let local_mdns = local_mdns_hostname();
    let my_name = match local_name {
        Some(n) => sanitize_ring_name(&n)?,
        None => existing_local
            .as_ref()
            .and_then(|v| v["self"]["name"].as_str())
            .filter(|s| valid_name(s))
            .map(str::to_string)
            .unwrap_or_else(|| default_ring_name(&local_mdns)),
    };

    if let Some(ref peer_ov) = validated_peer_override
        && my_name.eq_ignore_ascii_case(peer_ov)
    {
        return Err(format!(
            "local name `{my_name}` matches peer name `{peer_ov}`; pass a distinct `--name`"
        ));
    }

    let my_ssh_user = std::env::var("USER")
        .ok()
        .and_then(|u| validate_ssh_user(&u).ok())
        .unwrap_or_else(|| "mac".into());

    let circle_dir = config_dir().join("circle");
    std::fs::create_dir_all(&circle_dir).map_err(|e| format!("{}: {e}", circle_dir.display()))?;
    std::fs::set_permissions(&circle_dir, std::fs::Permissions::from_mode(0o700))
        .map_err(|e| format!("{}: {e}", circle_dir.display()))?;

    let key_path = circle_dir.join("id_ed25519");
    let pub_path = circle_dir.join("id_ed25519.pub");
    if !key_path.exists() || !pub_path.exists() {
        let status = Command::new("ssh-keygen")
            .args(["-t", "ed25519", "-N", "", "-C", &format!("omarchy-circle-{my_name}"), "-f"])
            .arg(&key_path)
            .stdout(Stdio::null())
            .status()
            .map_err(|e| format!("failed to run ssh-keygen: {e}"))?;
        if !status.success() {
            return Err("ssh-keygen failed while creating ~/.config/omarchy/circle/id_ed25519".into());
        }
        let _ = std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600));
    }

    let my_pub_full = std::fs::read_to_string(&pub_path)
        .map_err(|e| format!("{}: {e}", pub_path.display()))?
        .trim()
        .to_string();
    let my_pub_key = normalize_ssh_pubkey(&my_pub_full)
        .ok_or_else(|| format!("invalid public key in {}", pub_path.display()))?;
    // Preserve an existing local Circle self.host_key so rejoining never breaks
    // existing Circle memberships or saved arrangements.
    let my_key = existing_local
        .as_ref()
        .and_then(|v| v["self"]["host_key"].as_str())
        .map(str::trim)
        .filter(|s| normalize_ssh_pubkey(s).is_some())
        .map(str::to_string)
        .unwrap_or_else(|| my_pub_key.clone());

    let my_lan_host = format!("{local_mdns}.local");

    // Bootstrap the remote Omarchy peer in a single SSH invocation:
    // - acquires advisory flock on ~/.config/omarchy/.circle.lock
    // - appends our Circle pubkey to remote ~/.ssh/authorized_keys (preserving restricted keys)
    // - preserves all existing self fields & refuses duplicate/conflicting names or renaming
    // - writes a valid Omarchy Circle peer entry (with ssh_user + ssh_pubkey)
    // - returns remote peer name, verbatim host_key, and SSH host key as JSON.
    let remote_cmd = build_join_remote_command(
        &my_name,
        &my_key,
        &my_pub_full,
        &my_lan_host,
        &my_ssh_user,
        validated_peer_override.as_deref().unwrap_or(""),
    )?;

    let mut cmd = Command::new("ssh");
    // Respect the user's configured SSH host verification policy (no accept-new override).
    cmd.args(["-o", "ConnectTimeout=10"]);
    if let Some(ref id_path) = identity {
        cmd.arg("-i").arg(id_path);
    }
    cmd.args(["--", &target, &remote_cmd]);
    // Inherit stdin & stderr so interactive host-key or password prompts work naturally.
    let out = cmd
        .stdin(Stdio::inherit())
        .stderr(Stdio::inherit())
        .stdout(Stdio::piped())
        .output()
        .map_err(|e| format!("failed to run ssh: {e}"))?;
    if !out.status.success() {
        return Err(format!("ssh join to `{target}` failed (exit {})", out.status));
    }

    let remote_stdout = String::from_utf8_lossy(&out.stdout);
    let info_line = remote_stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .ok_or_else(|| format!("unexpected output from `{target}` during join"))?;
    let remote: serde_json::Value =
        serde_json::from_str(info_line).map_err(|e| format!("invalid join metadata from `{target}`: {e}"))?;

    let peer_name_raw = remote["peer_name"]
        .as_str()
        .ok_or("remote did not report peer_name")?;
    let peer_name = sanitize_ring_name(peer_name_raw)?;
    if my_name.eq_ignore_ascii_case(&peer_name) {
        return Err(format!(
            "local name `{my_name}` matches remote machine `{peer_name}`; re-run with `--name <unique>`"
        ));
    }

    // Store remote's verbatim `self.host_key` (including any comment) so Hello key
    // comparison matches exactly, while stripping comments only for known_hosts.
    let peer_key_verbatim = remote["peer_key"]
        .as_str()
        .map(|s| s.trim_matches(|c| c == '\r' || c == '\n'))
        .filter(|s| normalize_ssh_pubkey(s).is_some())
        .ok_or("remote did not report valid peer_key")?
        .to_string();
    let ssh_host_key = remote["ssh_host_key"]
        .as_str()
        .and_then(normalize_ssh_pubkey)
        .ok_or("remote did not report valid ssh_host_key")?;

    let peer_user = match explicit_user {
        Some(u) => u,
        None => {
            let remote_u = remote["peer_user"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or("could not determine remote SSH user; specify `user@host`")?;
            validate_ssh_user(remote_u)?
        }
    };

    let peer_lan_host = match peer_lan_override {
        Some(h) => h,
        None if effective_host.ends_with(".local") => effective_host.clone(),
        None => {
            let h = remote["peer_hostname"]
                .as_str()
                .and_then(|s| s.split('.').next())
                .filter(|s| !s.is_empty())
                .unwrap_or(&peer_name);
            let candidate = format!("{h}.local");
            validate_ssh_hostname(&candidate).unwrap_or_else(|_| format!("{peer_name}.local"))
        }
    };

    // Serialize local Circle file updates under ~/.config/omarchy/.circle.lock.
    let lock_path = config_dir().join(".circle.lock");
    std::fs::create_dir_all(config_dir()).map_err(|e| format!("{}: {e}", config_dir().display()))?;
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;
    flock(&lock_file, FlockOperation::LockExclusive)
        .map_err(|e| format!("{}: {e}", lock_path.display()))?;

    let local_update = (|| -> Result<(), String> {
        // 1. Update ~/.config/omarchy/circle.json first (refuses duplicate peer names cleanly)
        upsert_local_circle_json(
            &path(),
            &my_name,
            &my_key,
            &peer_name,
            &peer_key_verbatim,
            &peer_lan_host,
            &peer_user,
            effective_port,
        )?;

        // 2. Update ~/.config/omarchy/circle/known_hosts (0600)
        let known_hosts_path = circle_dir.join("known_hosts");
        let kh_host = format_known_hosts_entry(&effective_host, effective_port);
        upsert_known_host(&known_hosts_path, &kh_host, &ssh_host_key)?;
        if peer_lan_host != effective_host {
            let kh_lan = format_known_hosts_entry(&peer_lan_host, effective_port);
            upsert_known_host(&known_hosts_path, &kh_lan, &ssh_host_key)?;
        }

        // 3. Update ~/.config/omarchy/circle/ssh_config (0600)
        let ssh_config_path = circle_dir.join("ssh_config");
        upsert_ssh_config_peer(
            &ssh_config_path,
            &peer_name,
            &effective_host,
            effective_port,
            &peer_user,
            &key_path,
            &known_hosts_path,
        )?;
        Ok(())
    })();
    let _ = flock(&lock_file, FlockOperation::Unlock);
    local_update?;

    let port_note = if effective_port == 22 {
        String::new()
    } else {
        format!(":{effective_port}")
    };
    println!("joined Circle as `{my_name}` with peer `{peer_name}` ({peer_user}@{effective_host}{port_note})");
    match check(&peer_name) {
        Ok(()) => println!("{peer_name}: Reach is running there"),
        Err(e) => println!("{peer_name}: SSH Circle link verified, Reach status: {e}"),
    }
    println!("next: arrange your machines left to right with `reach arrange {my_name} {peer_name}`");
    Ok(())
}

#[cfg(target_os = "macos")]
#[derive(Debug, PartialEq, Eq)]
struct ResolvedSshTarget {
    hostname: String,
    user: Option<String>,
    port: u16,
}

#[cfg(target_os = "macos")]
fn resolve_ssh_target(target: &str, identity: Option<&str>) -> Result<ResolvedSshTarget, String> {
    let mut cmd = Command::new("ssh");
    cmd.arg("-G");
    if let Some(id) = identity {
        cmd.arg("-i").arg(id);
    }
    cmd.args(["--", target]);
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("failed to run `ssh -G {target}`: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("`ssh -G {target}` failed: {}", stderr.trim()));
    }
    parse_ssh_g_output(&String::from_utf8_lossy(&out.stdout), target)
}

#[cfg(target_os = "macos")]
fn parse_ssh_g_output(stdout: &str, fallback_target: &str) -> Result<ResolvedSshTarget, String> {
    let mut hostname: Option<String> = None;
    let mut user: Option<String> = None;
    let mut port: u16 = 22;

    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        let Some(val) = parts.next() else { continue };
        match key {
            "hostname" if hostname.is_none() => hostname = Some(val.to_string()),
            "user" if user.is_none() => user = Some(val.to_string()),
            "port" => {
                if let Ok(p) = val.parse::<u16>() {
                    port = p;
                }
            }
            _ => {}
        }
    }

    let hostname = hostname.unwrap_or_else(|| {
        fallback_target
            .split_once('@')
            .map(|(_, h)| h)
            .unwrap_or(fallback_target)
            .to_string()
    });
    Ok(ResolvedSshTarget { hostname, user, port })
}

#[cfg(target_os = "macos")]
fn local_mdns_hostname() -> String {
    if let Ok(out) = Command::new("scutil").args(["--get", "LocalHostName"]).output()
        && out.status.success()
    {
        let name = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !name.is_empty() && validate_ssh_hostname(&name).is_ok() {
            return name;
        }
    }
    let raw = crate::config::hostname();
    let first = raw.split('.').next().unwrap_or(&raw).trim();
    if first.is_empty() { "mac".into() } else { first.to_string() }
}

#[cfg(target_os = "macos")]
fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(target_os = "macos")]
fn build_join_remote_command(
    my_name: &str,
    my_key: &str,
    my_pub_full: &str,
    my_lan_host: &str,
    my_ssh_user: &str,
    peer_override: &str,
) -> Result<String, String> {
    const REMOTE_PY: &str = r##"import binascii, fcntl, json, os, socket, sys
args = json.loads(binascii.unhexlify(sys.argv[2]).decode("utf-8"))
my_name = args["my_name"]
my_key = args["my_key"]
my_pub_full = args["my_pub_full"]
my_lan_host = args["my_lan_host"]
my_ssh_user = args["my_ssh_user"]
peer_override = args["peer_override"]

KEY_PREFIXES = ("ssh-", "ecdsa-", "sk-")

def norm_key(text):
    parts = text.strip().split()
    return f"{parts[0]} {parts[1]}" if len(parts) >= 2 and parts[0].startswith(KEY_PREFIXES) else ""

def extract_authorized_key(line):
    s = line.strip()
    if not s or s.startswith("#"):
        return ""
    # Skip optional leading OpenSSH key options (may include quoted spaces/escapes)
    # until a key-type token appears at the start of a whitespace-delimited field.
    i, n = 0, len(s)
    while i < n:
        while i < n and s[i].isspace():
            i += 1
        if i >= n:
            return ""
        rest = s[i:]
        parts = rest.split()
        if len(parts) >= 2 and parts[0].startswith(KEY_PREFIXES):
            return f"{parts[0]} {parts[1]}"
        # Advance past one option token, honoring double quotes and backslash escapes.
        in_quote = False
        while i < n:
            ch = s[i]
            if ch == "\\" and in_quote and i + 1 < n:
                i += 2
                continue
            if ch == '"':
                in_quote = not in_quote
            elif ch.isspace() and not in_quote:
                break
            i += 1
    return ""

ssh_host_key = ""
for p in ("/etc/ssh/ssh_host_ed25519_key.pub", "/etc/ssh/ssh_host_ecdsa_key.pub", "/etc/ssh/ssh_host_rsa_key.pub"):
    if os.path.exists(p):
        with open(p, "r", encoding="utf-8") as f:
            ssh_host_key = norm_key(f.read())
        if ssh_host_key:
            break
if not ssh_host_key:
    sys.stderr.write("reach join: could not read /etc/ssh/ssh_host_ed25519_key.pub on remote host\n")
    sys.exit(1)

cfg_dir = os.path.expanduser("~/.config/omarchy")
os.makedirs(cfg_dir, mode=0o755, exist_ok=True)
lock_path = os.path.join(cfg_dir, ".circle.lock")
lock_fd = open(lock_path, "a+", encoding="utf-8")
fcntl.flock(lock_fd.fileno(), fcntl.LOCK_EX)
try:
    circle_path = os.path.join(cfg_dir, "circle.json")
    doc = {}
    if os.path.exists(circle_path):
        try:
            with open(circle_path, "r", encoding="utf-8") as f:
                loaded = json.load(f)
                if isinstance(loaded, dict):
                    doc = loaded
        except Exception:
            doc = {}

    hostname = socket.gethostname().split(".")[0] or "omarchy"
    # Preserve ALL existing fields in doc["self"] (identity_file, identity_agent, ssh_pubkey, etc.)
    self_obj = dict(doc["self"]) if isinstance(doc.get("self"), dict) else {}
    existing_self_name = self_obj.get("name") if isinstance(self_obj.get("name"), str) and self_obj.get("name") else ""
    if existing_self_name:
        if peer_override and peer_override.lower() != existing_self_name.lower():
            sys.stderr.write(
                f"reach join: remote machine is already named '{existing_self_name}' in its Circle; "
                f"omit --peer-name or pass --peer-name {existing_self_name}\n"
            )
            sys.exit(1)
        peer_name = existing_self_name
    else:
        peer_name = peer_override or hostname
        self_obj["name"] = peer_name

    existing_self_key = self_obj.get("host_key") if isinstance(self_obj.get("host_key"), str) and self_obj.get("host_key") else ""
    peer_key = existing_self_key or ssh_host_key
    if not existing_self_key:
        self_obj["host_key"] = peer_key

    if my_name.lower() == peer_name.lower():
        sys.stderr.write(
            f"reach join: local name '{my_name}' matches remote machine name '{peer_name}'; "
            f"re-run with --name <unique-name>\n"
        )
        sys.exit(1)

    peers = dict(doc["peers"]) if isinstance(doc.get("peers"), dict) else {}
    target_peer_key = my_name
    my_norm = norm_key(my_key)
    for k, v in peers.items():
        if not isinstance(v, dict) or v.get("removed") is True:
            continue
        if k.lower() == my_name.lower():
            existing_hk = v.get("host_key") if isinstance(v.get("host_key"), str) else ""
            if existing_hk and existing_hk != my_key and norm_key(existing_hk) != my_norm:
                sys.stderr.write(
                    f"reach join: remote Circle already has a different machine named '{k}'; "
                    f"re-run with --name <unique-name>\n"
                )
                sys.exit(1)
            target_peer_key = k
            break

    # Authorize SSH pubkey only after all Circle validation checks succeed.
    ssh_dir = os.path.expanduser("~/.ssh")
    os.makedirs(ssh_dir, mode=0o700, exist_ok=True)
    auth_path = os.path.join(ssh_dir, "authorized_keys")
    existing_lines = []
    if os.path.exists(auth_path):
        with open(auth_path, "r", encoding="utf-8") as f:
            existing_lines = f.read().splitlines()
    pub_norm = norm_key(my_pub_full)
    if not any(extract_authorized_key(line) == pub_norm for line in existing_lines):
        with open(auth_path, "a", encoding="utf-8") as f:
            if existing_lines and existing_lines[-1] != "":
                f.write("\n")
            f.write(my_pub_full + "\n")
    os.chmod(auth_path, 0o600)

    # Preserve any existing fields on rejoin and populate Omarchy Circle required fields.
    peer_entry = dict(peers[target_peer_key]) if isinstance(peers.get(target_peer_key), dict) else {}
    peer_entry["host_key"] = my_key
    peer_entry["ssh_user"] = my_ssh_user
    peer_entry["ssh_pubkey"] = my_pub_full
    peer_entry["via"] = "lan"
    peer_entry["lan_host"] = my_lan_host
    peer_entry["removed"] = False
    peers[target_peer_key] = peer_entry

    doc["self"] = self_obj
    doc["peers"] = peers
    tmp_path = circle_path + f".{os.getpid()}.tmp"
    with open(tmp_path, "w", encoding="utf-8") as f:
        json.dump(doc, f, indent=2)
        f.write("\n")
    os.replace(tmp_path, circle_path)

    print(json.dumps({
        "peer_name": peer_name,
        "peer_key": peer_key,
        "ssh_host_key": ssh_host_key,
        "peer_hostname": hostname,
        "peer_user": os.environ.get("USER") or "",
    }))
finally:
    fcntl.flock(lock_fd.fileno(), fcntl.LOCK_UN)
    lock_fd.close()
"##;

    let payload = serde_json::json!({
        "my_name": my_name,
        "my_key": my_key,
        "my_pub_full": my_pub_full,
        "my_lan_host": my_lan_host,
        "my_ssh_user": my_ssh_user,
        "peer_override": peer_override,
    });
    let payload_json = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
    let script_hex = hex_encode(REMOTE_PY.as_bytes());
    let args_hex = hex_encode(payload_json.as_bytes());
    Ok(format!(
        "python3 -c 'import binascii,sys; exec(binascii.unhexlify(sys.argv[1]).decode(\"utf-8\"))' {script_hex} {args_hex}"
    ))
}

#[cfg(target_os = "macos")]
fn normalize_ssh_pubkey(text: &str) -> Option<String> {
    let mut parts = text.split_whitespace();
    let alg = parts.next()?;
    let b64 = parts.next()?;
    if !alg.starts_with("ssh-") && !alg.starts_with("ecdsa-") && !alg.starts_with("sk-") {
        return None;
    }
    Some(format!("{alg} {b64}"))
}

#[cfg(target_os = "macos")]
fn sanitize_ring_name(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if valid_name(trimmed) {
        Ok(trimmed.to_string())
    } else {
        Err(format!("invalid Circle machine name `{trimmed}` (use ASCII letters, digits, '.', '_', '-')"))
    }
}

#[cfg(target_os = "macos")]
fn validate_ssh_user(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty()
        || s.starts_with('-')
        || !s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return Err(format!("invalid SSH username `{raw}`"));
    }
    Ok(s.to_string())
}

#[cfg(target_os = "macos")]
fn validate_ssh_hostname(raw: &str) -> Result<String, String> {
    let s = raw.trim();
    if s.is_empty()
        || s.starts_with('-')
        || !s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '_'))
    {
        return Err(format!("invalid SSH hostname `{raw}`"));
    }
    Ok(s.to_string())
}

#[cfg(target_os = "macos")]
fn validate_ssh_port(port: u16) -> Result<u16, String> {
    if port == 0 {
        return Err("invalid SSH port 0".into());
    }
    Ok(port)
}

#[cfg(target_os = "macos")]
fn validate_ssh_path(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw.chars().any(|c| matches!(c, '\r' | '\n' | '"') || c.is_control()) {
        return Err(format!("invalid SSH file path `{raw}`"));
    }
    Ok(raw.to_string())
}

#[cfg(target_os = "macos")]
fn format_known_hosts_entry(host: &str, port: u16) -> String {
    if port == 22 {
        host.to_string()
    } else {
        format!("[{host}]:{port}")
    }
}

#[cfg(target_os = "macos")]
fn default_ring_name(hostname: &str) -> String {
    let base = hostname.strip_suffix(".local").unwrap_or(hostname);
    let base = base.split('.').next().unwrap_or(base);
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    if trimmed.is_empty() {
        "mac".into()
    } else {
        trimmed.to_string()
    }
}

#[cfg(target_os = "macos")]
fn upsert_known_host(path: &Path, host: &str, ssh_host_key: &str) -> Result<(), String> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let mut lines: Vec<String> = existing
        .lines()
        .filter(|line| {
            let first = line.split_whitespace().next().unwrap_or("");
            first != host
        })
        .map(str::to_string)
        .collect();
    lines.push(format!("{host} {ssh_host_key}"));
    let content = format!("{}\n", lines.join("\n"));
    std::fs::write(path, content).map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn upsert_ssh_config_peer(
    path: &Path,
    peer_name: &str,
    host_name: &str,
    port: u16,
    user: &str,
    identity_file: &Path,
    known_hosts_file: &Path,
) -> Result<(), String> {
    sanitize_ring_name(peer_name)?;
    validate_ssh_hostname(host_name)?;
    validate_ssh_port(port)?;
    validate_ssh_user(user)?;
    let id_str = validate_ssh_path(&identity_file.to_string_lossy())?;
    let kh_str = validate_ssh_path(&known_hosts_file.to_string_lossy())?;

    let begin = format!("# BEGIN reach-peer {peer_name}");
    let end = format!("# END reach-peer {peer_name}");
    let existing = std::fs::read_to_string(path).unwrap_or_default();

    let mut kept = Vec::new();
    let mut skipping = false;
    for line in existing.lines() {
        if line.trim() == begin {
            skipping = true;
            continue;
        }
        if skipping {
            if line.trim() == end {
                skipping = false;
            }
            continue;
        }
        kept.push(line.to_string());
    }
    while kept.last().is_some_and(|l| l.trim().is_empty()) {
        kept.pop();
    }

    let port_line = if port == 22 {
        String::new()
    } else {
        format!("\n    Port {port}")
    };
    let stanza = format!(
        "{begin}\nHost {peer_name}\n    HostName {host_name}{port_line}\n    User {user}\n    IdentityFile \"{id_str}\"\n    UserKnownHostsFile \"{kh_str}\"\n    StrictHostKeyChecking yes\n    IdentitiesOnly yes\n{end}",
    );
    if !kept.is_empty() {
        kept.push(String::new());
    }
    kept.push(stanza);

    let content = format!("{}\n", kept.join("\n"));
    std::fs::write(path, content).map_err(|e| format!("{}: {e}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(())
}

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
fn upsert_local_circle_json(
    path: &Path,
    my_name: &str,
    my_key: &str,
    peer_name: &str,
    peer_key: &str,
    peer_lan_host: &str,
    peer_user: &str,
    peer_port: u16,
) -> Result<(), String> {
    if my_name.eq_ignore_ascii_case(peer_name) {
        return Err(format!(
            "local name `{my_name}` matches peer name `{peer_name}`; pass a distinct `--name`"
        ));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let mut doc: serde_json::Value = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .filter(|v: &serde_json::Value| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}));

    // Preserve ALL existing `self` fields (identity_file, identity_agent, existing host_key, etc.).
    let mut self_map = doc
        .get("self")
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();
    if self_map.get("name").and_then(|v| v.as_str()).is_none_or(str::is_empty) {
        self_map.insert("name".into(), serde_json::Value::String(my_name.to_string()));
    }
    if self_map.get("host_key").and_then(|v| v.as_str()).is_none_or(str::is_empty) {
        self_map.insert("host_key".into(), serde_json::Value::String(my_key.to_string()));
    }
    doc["self"] = serde_json::Value::Object(self_map);

    let mut peers_map = doc
        .get("peers")
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();

    let peer_norm = normalize_ssh_pubkey(peer_key);
    let mut target_key = peer_name.to_string();
    for (k, v) in &peers_map {
        if v.get("removed").and_then(|r| r.as_bool()) == Some(true) {
            continue;
        }
        if k.eq_ignore_ascii_case(peer_name) {
            let existing_hk = v.get("host_key").and_then(|h| h.as_str()).unwrap_or("");
            if !existing_hk.is_empty()
                && existing_hk != peer_key
                && normalize_ssh_pubkey(existing_hk) != peer_norm
            {
                return Err(format!(
                    "local Circle already has a different machine named `{k}`"
                ));
            }
            target_key = k.clone();
            break;
        }
    }

    let mut entry = peers_map
        .get(&target_key)
        .and_then(serde_json::Value::as_object)
        .cloned()
        .unwrap_or_default();
    entry.insert("host_key".into(), serde_json::Value::String(peer_key.to_string()));
    entry.insert("ssh_user".into(), serde_json::Value::String(peer_user.to_string()));
    if peer_port != 22 {
        entry.insert("ssh_port".into(), serde_json::Value::Number(peer_port.into()));
    }
    entry.insert("via".into(), serde_json::Value::String("lan".into()));
    entry.insert("lan_host".into(), serde_json::Value::String(peer_lan_host.to_string()));
    entry.insert("removed".into(), serde_json::Value::Bool(false));
    peers_map.insert(target_key, serde_json::Value::Object(entry));
    doc["peers"] = serde_json::Value::Object(peers_map);

    let serialized = serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())? + "\n";
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&tmp, serialized)
        .and_then(|_| std::fs::rename(&tmp, path))
        .map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("{}: {e}", path.display())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_machines_still_in_the_ring() {
        let ring = parse(
            r#"{"self": {"name": "desk", "host_key": "D"}, "peers": {
                "laptop": {"host_key": "L", "via": "tailscale", "lan_host": "laptop.local", "removed": false},
                "server": {"host_key": "S", "via": "ssh", "lan_host": ""},
                "gone": {"host_key": "G", "removed": true, "updated_at": 5},
                "keyless": {"via": "lan"},
                "-oProxyCommand=evil": {"host_key": "E", "via": "lan"}
            }}"#,
        )
        .unwrap();
        assert_eq!(ring.name, "desk");
        let names: Vec<&str> = ring.machines.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["laptop", "server"]);
        assert_eq!(ring.find("L").unwrap().lan_host.as_deref(), Some("laptop.local"));
        assert_eq!(ring.find("S").unwrap().lan_host, None);
        assert_eq!((ring.key_of("LAPTOP"), ring.key_of("desk"), ring.key_of("gone")), (Some("L"), Some("D"), None));
        assert_eq!((ring.name_of("L"), ring.name_of("D"), ring.name_of("G")), (Some("laptop"), Some("desk"), None));
    }

    #[test]
    fn a_ring_of_one_is_no_ring() {
        assert!(parse(r#"{"self": {"name": "desk", "host_key": "D"}, "peers": {}}"#).is_none());
        assert!(parse(r#"{"self": {"name": "desk", "host_key": "D"}, "peers": {"x": {"host_key": "X", "removed": true}}}"#).is_none());
        assert!(parse("not json").is_none());
    }

    #[test]
    fn listens_where_only_this_user_can_connect_and_replaces_a_stale_socket() {
        let path = std::env::temp_dir().join(format!("reach-ring-test-{}.sock", std::process::id()));
        let first = listen_at(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        drop(first);
        listen_at(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_tunnel_carries_bytes_both_ways_and_reports_why_it_failed() {
        let mut echo = tunnel(Command::new("cat")).unwrap().keep();
        echo.write_all(b"hi").unwrap();
        let mut back = [0; 2];
        echo.read_exact(&mut back).unwrap();
        assert_eq!(&back, b"hi");

        let mut sh = Command::new("sh");
        sh.args(["-c", "echo 'Permission denied (publickey).' >&2; sleep 5 >/dev/null <&1 & exit 255"]);
        let mut failed = tunnel(sh).unwrap();
        let error = failed.stream.read_exact(&mut back).unwrap_err();
        assert_eq!(failed.fail(error).to_string(), "Permission denied (publickey).");
    }

    #[test]
    fn accept_remote_command_finds_reach_on_non_interactive_ssh_path() {
        let dir = std::env::temp_dir().join(format!("reach-ssh-path-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let override_bin = dir.join("override");
        let cargo_bin = dir.join(".cargo/bin");
        std::fs::create_dir_all(&override_bin).unwrap();
        std::fs::create_dir_all(&cargo_bin).unwrap();

        let stub_script = "#!/bin/sh\nprintf '%s|%s' \"$PATH\" \"$*\"\n";
        let override_reach = override_bin.join("reach");
        std::fs::write(&override_reach, stub_script).unwrap();
        std::fs::set_permissions(&override_reach, std::fs::Permissions::from_mode(0o755)).unwrap();

        let stub_name = format!("reach-test-stub-{}", std::process::id());
        let cargo_stub = cargo_bin.join(&stub_name);
        std::fs::write(&cargo_stub, stub_script).unwrap();
        std::fs::set_permissions(&cargo_stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let expected_extra_path = format!(
            "/opt/homebrew/bin:/usr/local/bin:{}:/Applications/Reach.app/Contents/MacOS",
            cargo_bin.display()
        );

        for (cmd, expected) in [(ACCEPT_CMD, "accept"), (ACCEPT_CHECK_CMD, "accept --check")] {
            // Non-empty PATH: unmodified command prepends existing PATH (so our temp override
            // wins ahead of any system/Homebrew install) and appends all macOS install dirs.
            let out = Command::new("/bin/sh")
                .args(["-c", cmd])
                .env("HOME", &dir)
                .env("PATH", &override_bin)
                .output()
                .unwrap();
            assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                format!("{}:{expected_extra_path}|{expected}", override_bin.display())
            );

            // Empty PATH: uses a unique stub binary name so an installed Homebrew or /usr/local/bin
            // `reach` can never shadow it, and verifies `${PATH:+$PATH:}` omits a leading `:`.
            let stub_cmd = cmd.replacen("exec reach ", &format!("exec {stub_name} "), 1);
            assert_ne!(stub_cmd, cmd);
            let out = Command::new("/bin/sh")
                .args(["-c", &stub_cmd])
                .env("HOME", &dir)
                .env("PATH", "")
                .output()
                .unwrap();
            assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                format!("{expected_extra_path}|{expected}")
            );
        }

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn join_helpers_preserve_self_validate_inputs_and_handle_ports_and_comments() {
        let dir = std::env::temp_dir().join(format!("reach-join-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let kh = dir.join("known_hosts");
        let kh_entry = format_known_hosts_entry("192.168.1.3", 2222);
        assert_eq!(kh_entry, "[192.168.1.3]:2222");
        upsert_known_host(&kh, &kh_entry, "ssh-ed25519 AAAA1").unwrap();
        upsert_known_host(&kh, &kh_entry, "ssh-ed25519 AAAA2").unwrap();
        let kh_text = std::fs::read_to_string(&kh).unwrap();
        assert_eq!(kh_text.lines().count(), 1);
        assert!(kh_text.contains("[192.168.1.3]:2222 ssh-ed25519 AAAA2"));

        // Rejects SSH directive injection in username / hostname
        assert!(validate_ssh_user("alice\nProxyCommand evil").is_err());
        assert!(validate_ssh_user("-oProxyCommand=evil").is_err());
        assert!(validate_ssh_hostname("host\nForwardAgent yes").is_err());

        let cfg = dir.join("ssh_config");
        upsert_ssh_config_peer(&cfg, "omarchy", "192.168.1.3", 2222, "naeem", &dir.join("id"), &kh).unwrap();
        upsert_ssh_config_peer(&cfg, "omarchy", "192.168.1.9", 2222, "naeem", &dir.join("id"), &kh).unwrap();
        let cfg_text = std::fs::read_to_string(&cfg).unwrap();
        assert_eq!(cfg_text.matches("Host omarchy").count(), 1);
        assert!(cfg_text.contains("HostName 192.168.1.9"));
        assert!(cfg_text.contains("Port 2222"));

        // Pre-seed circle.json with extra self fields; verify join preserves them and
        // preserves remote host_key comments verbatim while rejecting duplicate names.
        let circle = dir.join("circle.json");
        std::fs::write(
            &circle,
            r#"{"self":{"name":"macbook","host_key":"ssh-ed25519 EXISTING","identity_file":"/custom/key","identity_agent":"none"},"peers":{}}"#,
        )
        .unwrap();
        upsert_local_circle_json(
            &circle,
            "macbook",
            "ssh-ed25519 NEWKEY",
            "omarchy",
            "ssh-ed25519 OMAKEY root@omarchy",
            "omarchy.local",
            "naeem",
            2222,
        )
        .unwrap();
        let raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&circle).unwrap()).unwrap();
        assert_eq!(raw["self"]["host_key"], "ssh-ed25519 EXISTING");
        assert_eq!(raw["self"]["identity_file"], "/custom/key");
        assert_eq!(raw["self"]["identity_agent"], "none");
        assert_eq!(raw["peers"]["omarchy"]["host_key"], "ssh-ed25519 OMAKEY root@omarchy");
        assert_eq!(raw["peers"]["omarchy"]["ssh_user"], "naeem");
        assert_eq!(raw["peers"]["omarchy"]["ssh_port"], 2222);

        // Rejects duplicate name with different host key (case-insensitive)
        assert!(upsert_local_circle_json(
            &circle,
            "macbook",
            "ssh-ed25519 EXISTING",
            "OMARCHY",
            "ssh-ed25519 DIFFERENT",
            "omarchy.local",
            "naeem",
            22,
        )
        .is_err());

        // Rejects local name matching peer name
        assert!(upsert_local_circle_json(
            &circle,
            "omarchy",
            "ssh-ed25519 EXISTING",
            "Omarchy",
            "ssh-ed25519 OMAKEY",
            "omarchy.local",
            "naeem",
            22,
        )
        .is_err());

        // ssh -G parser resolves aliases and custom ports
        let resolved = parse_ssh_g_output("user alice\nhostname 10.0.0.5\nport 2200\n", "myalias").unwrap();
        assert_eq!(
            resolved,
            ResolvedSshTarget { hostname: "10.0.0.5".into(), user: Some("alice".into()), port: 2200 }
        );

        // default_ring_name strips DHCP domain suffixes cleanly
        assert_eq!(default_ring_name("Johns-MBP.lan"), "johns-mbp");
        assert_eq!(default_ring_name("Johns-MBP.local"), "johns-mbp");

        let remote_cmd = build_join_remote_command(
            "macbook",
            "ssh-ed25519 AAAA_KEY",
            "ssh-ed25519 AAAA_KEY omarchy-circle-macbook",
            "macbook.local",
            "naeem",
            "",
        )
        .unwrap();
        assert!(!remote_cmd.contains('\n'));
        assert!(remote_cmd.starts_with("python3 -c '"));

        // Verify ensure_runtime_dir does not alter a shared parent directory's permissions
        let shared = dir.join("shared_xdg");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sock = shared.join("reach").join("reach.sock");
        ensure_runtime_dir(&sock).unwrap();
        assert_eq!(std::fs::metadata(&shared).unwrap().permissions().mode() & 0o777, 0o755);
        assert_eq!(std::fs::metadata(shared.join("reach")).unwrap().permissions().mode() & 0o777, 0o700);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn remote_join_script_preserves_self_restrictions_and_blocks_conflicts() {
        let dir = std::env::temp_dir().join(format!("reach-remote-py-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let ssh_dir = dir.join(".ssh");
        let cfg_dir = dir.join(".config/omarchy");
        std::fs::create_dir_all(&ssh_dir).unwrap();
        std::fs::create_dir_all(&cfg_dir).unwrap();

        // Pre-populate a restricted authorized_keys line and an existing Circle with self metadata
        let auth_path = ssh_dir.join("authorized_keys");
        std::fs::write(
            &auth_path,
            "from=\"192.168.1.0/24\",command=\"reach accept\" ssh-ed25519 AAAA_MAC_PUB omarchy-circle-macbook\n",
        )
        .unwrap();
        let circle_path = cfg_dir.join("circle.json");
        std::fs::write(
            &circle_path,
            r#"{
  "self": {
    "name": "omarchy",
    "host_key": "ssh-ed25519 AAAA_OMA root@omarchy",
    "identity_file": "/home/naeem/.ssh/custom_id",
    "identity_agent": "none"
  },
  "peers": {
    "other": {
      "host_key": "ssh-ed25519 AAAA_OTHER",
      "ssh_user": "naeem",
      "via": "lan",
      "lan_host": "other.local",
      "removed": false
    }
  }
}
"#,
        )
        .unwrap();

        let run_py = |cmd_str: &str| {
            Command::new("sh")
                .args(["-c", cmd_str])
                .env("HOME", &dir)
                .env("USER", "naeem")
                .output()
                .unwrap()
        };

        // Note: on macOS /etc/ssh/ssh_host_ed25519_key.pub may or may not exist; skip live exec if absent.
        let has_host_key = ["/etc/ssh/ssh_host_ed25519_key.pub", "/etc/ssh/ssh_host_ecdsa_key.pub", "/etc/ssh/ssh_host_rsa_key.pub"]
            .iter()
            .any(|p| Path::new(p).exists());
        if !has_host_key {
            std::fs::remove_dir_all(&dir).unwrap();
            return;
        }

        // 1. Refuses renaming an existing remote self.name via --peer-name
        let rename_cmd = build_join_remote_command(
            "macbook",
            "ssh-ed25519 AAAA_MAC_PUB",
            "ssh-ed25519 AAAA_MAC_PUB omarchy-circle-macbook",
            "macbook.local",
            "naeem",
            "renamed",
        )
        .unwrap();
        assert!(!run_py(&rename_cmd).status.success());

        // 2. Refuses duplicate name colliding with existing peer "other" (case-insensitive)
        let dup_cmd = build_join_remote_command(
            "OTHER",
            "ssh-ed25519 AAAA_MAC_PUB",
            "ssh-ed25519 AAAA_MAC_PUB omarchy-circle-macbook",
            "macbook.local",
            "naeem",
            "",
        )
        .unwrap();
        assert!(!run_py(&dup_cmd).status.success());

        // 3. Refuses local name matching remote self.name (case-insensitive)
        let self_dup_cmd = build_join_remote_command(
            "Omarchy",
            "ssh-ed25519 AAAA_MAC_PUB",
            "ssh-ed25519 AAAA_MAC_PUB omarchy-circle-macbook",
            "macbook.local",
            "naeem",
            "",
        )
        .unwrap();
        assert!(!run_py(&self_dup_cmd).status.success());

        // 4. Valid join succeeds, preserves self fields & restricted authorized_keys, adds ssh_user/ssh_pubkey
        let ok_cmd = build_join_remote_command(
            "macbook",
            "ssh-ed25519 AAAA_MAC_PUB",
            "ssh-ed25519 AAAA_MAC_PUB omarchy-circle-macbook",
            "macbook.local",
            "naeem",
            "",
        )
        .unwrap();
        let out = run_py(&ok_cmd);
        assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

        let resp: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(resp["peer_name"], "omarchy");
        assert_eq!(resp["peer_key"], "ssh-ed25519 AAAA_OMA root@omarchy");

        // Restricted authorized_keys line must NOT be duplicated!
        let auth_after = std::fs::read_to_string(&auth_path).unwrap();
        assert_eq!(auth_after.lines().count(), 1);
        assert!(auth_after.starts_with("from=\"192.168.1.0/24\",command=\"reach accept\""));

        let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&circle_path).unwrap()).unwrap();
        assert_eq!(saved["self"]["identity_file"], "/home/naeem/.ssh/custom_id");
        assert_eq!(saved["self"]["identity_agent"], "none");
        assert_eq!(saved["peers"]["macbook"]["ssh_user"], "naeem");
        assert_eq!(saved["peers"]["macbook"]["ssh_pubkey"], "ssh-ed25519 AAAA_MAC_PUB omarchy-circle-macbook");
        assert_eq!(saved["peers"]["other"]["host_key"], "ssh-ed25519 AAAA_OTHER");

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
