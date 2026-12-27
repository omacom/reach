mod clip;
mod config;
mod core;
mod events;
#[cfg(target_os = "linux")]
mod hypr;
mod log;
#[cfg(target_os = "macos")]
mod macos;
mod nearby;
mod net;
mod proto;
mod ring;
mod watch;
#[cfg(target_os = "linux")]
mod wl;

use std::process::ExitCode;

use config::Config;

#[cfg(target_os = "linux")]
const USAGE: &str = "\
Reach: one keyboard and mouse across your Omarchy machines.

Move the cursor off the edge of the screen and it carries on onto the next
machine, with the keyboard and clipboard following along.

Usage:
  reach                    Run (started for you at login)
  reach arrange A B C      Put your machines in a row, left to right, on all of them
  reach arrange            Clear the arrangement on all of them
  reach status [--json]    Show the arrangement
  reach check              Check the arrangement, the network and Hyprland support
  reach help               Show this help

Arrange your machines from the Reach panel, or with `reach arrange`. Reach
running on each machine hands the newest arrangement to the others.

Config: ~/.config/reach/config.toml (REACH_CONFIG overrides)
Release: hold left Ctrl+Shift+Alt+Super to pull input back to this machine
Debug logging: REACH_DEBUG=1 reach
";

#[cfg(target_os = "macos")]
const USAGE: &str = "\
Reach: one keyboard and mouse across your macOS and Omarchy machines.

Move the cursor off the edge of the screen and it carries on onto the next
machine, with the keyboard and clipboard following along.

Usage:
  reach                                Run in the foreground
  reach join USER@HOST [opts]          Join an Omarchy machine's Circle over SSH
  reach arrange A B C                  Put your machines in a row, left to right
  reach arrange                        Clear the arrangement on all machines
  reach status [--json]                Show the arrangement
  reach check                          Check arrangement, Circle connectivity, and macOS permissions
  reach permissions                    Prompt macOS Accessibility & Input Monitoring settings
  reach service install|uninstall|status  Manage the macOS login LaunchAgent
  reach help                           Show this help

Config: ~/.config/reach/config.toml (REACH_CONFIG overrides)
Release: hold left Ctrl+Shift+Alt+Cmd to pull input back to this machine
Debug logging: REACH_DEBUG=1 reach
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str);
    let config = match command {
        None | Some("run" | "check" | "status" | "arrange") => match Config::load() {
            Ok(config) => Some(config),
            Err(e) => {
                eprintln!("reach: {e}");
                // 78 = the config can't be read: the unit doesn't restart-loop on it.
                return ExitCode::from(78);
            }
        },
        _ => None,
    };
    let result = match command {
        None | Some("run") => platform_run(config.unwrap()),
        Some("check") => check(&config.unwrap()),
        Some("status") => status(&config.unwrap(), args.get(1).map(String::as_str) == Some("--json")),
        // Run over SSH by the other machines in this Circle, not by hand.
        Some("accept") => ring::accept(args.get(1).map(String::as_str) == Some("--check")),
        Some("arrange") => arrange(&config.unwrap(), &args[1..]),
        Some("join") => ring::join(&args[1..]),
        Some("permissions") => platform_permissions(),
        Some("service") => service(&args[1..]),
        Some("-V" | "--version" | "version") => {
            println!("reach {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("-h" | "--help" | "help") => {
            print!("{USAGE}");
            Ok(())
        }
        Some(other) => {
            eprint!("reach: unknown command `{other}`\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("reach: {e}");
            ExitCode::FAILURE
        }
    }
}

fn platform_run(config: Config) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        wl::run(config)
    }
    #[cfg(target_os = "macos")]
    {
        macos::run(config)
    }
}

fn platform_check(config: &Config) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        wl::check(config)
    }
    #[cfg(target_os = "macos")]
    {
        macos::check(config)
    }
}

fn platform_permissions() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        macos::request_permissions()
    }
    #[cfg(not(target_os = "macos"))]
    {
        println!("no extra desktop permissions needed on this platform");
        Ok(())
    }
}

fn arrange(config: &Config, names: &[String]) -> Result<(), String> {
    let config = config.arrange(names)?;
    config::save_arrangement(&Config::path(), &config.arrangement, config::Save::Always)?;
    if names.is_empty() {
        println!("cleared the row");
    } else {
        println!("arranged: {}", config.describe());
    }
    Ok(())
}

fn status(config: &Config, json: bool) -> Result<(), String> {
    if json {
        let value = serde_json::json!({
            "me": config.my_name(),
            "screens": config.row(),
            "arranged": config.arrangement.stamp,
        });
        println!("{value}");
        return Ok(());
    }
    println!(
        "this machine: {}{}",
        config.my_name(),
        if config.is_arranged() { "" } else { " (not in the row)" }
    );
    println!("row: {}", config.describe());
    Ok(())
}

fn check(config: &Config) -> Result<(), String> {
    let layout = &config.layout;
    println!("this machine: {}", config.my_name());
    if config.is_arranged() {
        println!("row: {}", config.describe());
    } else {
        println!("not arranged yet: set the row in the Reach panel, or run `reach arrange` with your machines left to right");
    }
    for side in layout.my_edges() {
        println!("{side:?} edge leads to {}", config.name(layout.neighbor(&layout.me, side).unwrap()));
    }
    let circle = nearby::query();
    match &circle.name {
        Some(name) => {
            let near = circle.peers.iter().filter(|p| p.nearby).count();
            println!("circle: in it as {name}, with {} other machines ({near} close by)", circle.peers.len());
        }
        None => {
            #[cfg(target_os = "macos")]
            println!("circle: no other machines yet; join an Omarchy machine with `reach join <user@host>`");
            #[cfg(not(target_os = "macos"))]
            println!("circle: no other machines yet; add one with `omarchy circle add <machine>`");
        }
    }
    for peer in config.peers() {
        let name = config.name(peer);
        match ring::check(&name) {
            Ok(()) => println!("{name}: Reach is running there"),
            Err(e) => println!("{name}: {e}"),
        }
    }
    platform_check(config)?;
    println!("all good");
    Ok(())
}

#[cfg(target_os = "macos")]
fn service(args: &[String]) -> Result<(), String> {
    use std::path::PathBuf;
    use std::process::Command;

    const LABEL: &str = "org.omarchy.reach";

    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    let agents_dir = home.join("Library/LaunchAgents");
    let plist_path = agents_dir.join(format!("{LABEL}.plist"));
    let log_dir = home.join("Library/Logs/Reach");
    let log_path = log_dir.join("reach.log");
    let uid = rustix::process::getuid().as_raw();
    let domain = format!("gui/{uid}");
    let target = format!("{domain}/{LABEL}");

    match args.first().map(String::as_str) {
        Some("install") => {
            let app_bin = PathBuf::from("/Applications/Reach.app/Contents/MacOS/reach");
            let bin = if app_bin.exists() {
                app_bin
            } else {
                std::env::current_exe().map_err(|e| e.to_string())?
            };
            std::fs::create_dir_all(&agents_dir).map_err(|e| format!("{}: {e}", agents_dir.display()))?;
            std::fs::create_dir_all(&log_dir).map_err(|e| format!("{}: {e}", log_dir.display()))?;

            let env_vars: Vec<(String, String)> = ["REACH_CONFIG", "XDG_CONFIG_HOME"]
                .into_iter()
                .filter_map(|k| {
                    std::env::var(k)
                        .ok()
                        .filter(|v| !v.is_empty())
                        .map(|v| (k.to_string(), v))
                })
                .collect();
            let plist = render_launchd_plist(LABEL, &bin, &log_path, &env_vars);
            std::fs::write(&plist_path, plist).map_err(|e| format!("{}: {e}", plist_path.display()))?;

            // Reload cleanly if already loaded.
            let _ = Command::new("launchctl").args(["bootout", &target]).output();
            let out = Command::new("launchctl")
                .args(["bootstrap", &domain])
                .arg(&plist_path)
                .output()
                .map_err(|e| format!("failed to run launchctl: {e}"))?;
            if !out.status.success() {
                let err = String::from_utf8_lossy(&out.stderr);
                return Err(format!("launchctl bootstrap failed: {}", err.trim()));
            }
            println!("installed and started LaunchAgent: {}", plist_path.display());
            println!("executable: {}", bin.display());
            println!("logs: {}", log_path.display());
            println!(
                "note: macOS LaunchAgents do not inherit Terminal permissions — grant Accessibility & Input Monitoring directly to {} (or Reach.app) in System Settings -> Privacy & Security",
                bin.display()
            );
            Ok(())
        }
        Some("uninstall") => {
            let _ = Command::new("launchctl").args(["bootout", &target]).output();
            match std::fs::remove_file(&plist_path) {
                Ok(()) => println!("removed LaunchAgent: {}", plist_path.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    println!("LaunchAgent was not installed ({})", plist_path.display());
                }
                Err(e) => return Err(format!("{}: {e}", plist_path.display())),
            }
            Ok(())
        }
        Some("status") => {
            println!("plist: {} ({})", plist_path.display(), if plist_path.exists() { "installed" } else { "not installed" });
            let out = Command::new("launchctl")
                .args(["print", &target])
                .output()
                .map_err(|e| format!("failed to run launchctl: {e}"))?;
            if out.status.success() {
                let text = String::from_utf8_lossy(&out.stdout);
                for line in text.lines() {
                    let trimmed = line.trim();
                    if trimmed.starts_with("state =")
                        || trimmed.starts_with("pid =")
                        || trimmed.starts_with("program =")
                        || trimmed.starts_with("last exit code =")
                    {
                        println!("  {trimmed}");
                    }
                }
            } else {
                println!("  state = not loaded");
            }
            Ok(())
        }
        _ => Err("usage: reach service <install|uninstall|status>".into()),
    }
}

#[cfg(target_os = "macos")]
fn render_launchd_plist(
    label: &str,
    bin: &std::path::Path,
    log_path: &std::path::Path,
    env_vars: &[(String, String)],
) -> String {
    let esc = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    };
    let bin_s = esc(&bin.to_string_lossy());
    let log_s = esc(&log_path.to_string_lossy());
    let env_block = if env_vars.is_empty() {
        String::new()
    } else {
        let mut entries = String::from("    <key>EnvironmentVariables</key>\n    <dict>\n");
        for (k, v) in env_vars {
            entries.push_str(&format!(
                "        <key>{}</key>\n        <string>{}</string>\n",
                esc(k),
                esc(v)
            ));
        }
        entries.push_str("    </dict>\n");
        entries
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{bin_s}</string>
    </array>
{env_block}    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ThrottleInterval</key>
    <integer>3</integer>
    <key>StandardOutPath</key>
    <string>{log_s}</string>
    <key>StandardErrorPath</key>
    <string>{log_s}</string>
</dict>
</plist>
"#
    )
}

#[cfg(all(test, target_os = "macos"))]
mod macos_service_tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn launchd_plist_persists_config_env_overrides() {
        let plain = render_launchd_plist(
            "org.omarchy.reach",
            Path::new("/Applications/Reach.app/Contents/MacOS/reach"),
            Path::new("/Users/test/Library/Logs/Reach/reach.log"),
            &[],
        );
        assert!(!plain.contains("EnvironmentVariables"));
        assert!(plain.contains("<string>Aqua</string>"));

        let with_env = render_launchd_plist(
            "org.omarchy.reach",
            Path::new("/Applications/Reach.app/Contents/MacOS/reach"),
            Path::new("/Users/test/Library/Logs/Reach/reach.log"),
            &[
                ("REACH_CONFIG".into(), "/tmp/a&b/reach.toml".into()),
                ("XDG_CONFIG_HOME".into(), "/tmp/cfg".into()),
            ],
        );
        assert!(with_env.contains("<key>EnvironmentVariables</key>"));
        assert!(with_env.contains("<key>REACH_CONFIG</key>"));
        assert!(with_env.contains("<string>/tmp/a&amp;b/reach.toml</string>"));
        assert!(with_env.contains("<key>XDG_CONFIG_HOME</key>"));
        assert!(with_env.contains("<string>/tmp/cfg</string>"));
    }
}

#[cfg(not(target_os = "macos"))]
fn service(_args: &[String]) -> Result<(), String> {
    Err("`reach service` is for macOS LaunchAgents; on Linux use `systemctl --user enable --now reach`".into())
}
