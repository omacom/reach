# Reach

One keyboard and mouse across your Omarchy and macOS machines. Push the cursor off the edge of one screen and it carries on onto the next machine. Your keyboard and clipboard follow along.

## Setup

### Omarchy (Linux)

Reach comes with Omarchy and works between the machines in your Circle. Put them in the order they sit on your desk, on any one of them, and the others follow:

```sh
omarchy circle add laptop
reach arrange laptop desktop
```

### macOS (Apple Silicon)

Install Reach using one of these methods:

- **Homebrew Cask** (recommended — installs `/Applications/Reach.app` and adds `reach` to `PATH` automatically):
  ```sh
  brew install omacom/mac/reach
  ```
- **Direct `.dmg` download**: drag `Reach.app` into `/Applications`, then either invoke `/Applications/Reach.app/Contents/MacOS/reach` directly or symlink it onto your `PATH`:
  ```sh
  sudo ln -sf /Applications/Reach.app/Contents/MacOS/reach /usr/local/bin/reach
  ```
- **From source**: install into `~/.cargo/bin` (on `PATH`) with `cargo install --path .`, or build locally with `cargo build --release` and run `./target/release/reach`.

> **Gatekeeper note**: Official tagged GitHub Release `.dmg` builds are Apple Developer ID signed and notarized, so they launch directly under default Gatekeeper settings. If you test a locally built ad-hoc `.dmg` from `packaging/macos/build-dmg.sh` transferred across machines, clear the quarantine attribute once before first launch:
> ```sh
> xattr -dr com.apple.quarantine /Applications/Reach.app
> ```

1. **Join your Omarchy machine's Circle** (no macOS Remote Login / `sshd` needed):
   ```sh
   reach join <user>@<omarchy-host>
   ```
2. **Arrange your machines left to right** (on either machine — the other syncs automatically):
   ```sh
   reach arrange <mac-name> <omarchy-name>
   ```
3. **Grant macOS Accessibility & Input Monitoring permissions**:
   ```sh
   reach permissions
   reach check
   ```
   > **Login agent permissions**: `reach service install` runs as a macOS `Aqua` LaunchAgent and does **not** inherit permissions granted to Terminal. Even if `reach check` passes in Terminal, make sure **Accessibility** and **Input Monitoring** are granted directly to `/Applications/Reach.app` (or the installed source binary) in *System Settings -> Privacy & Security* — e.g. by running `/Applications/Reach.app/Contents/MacOS/reach permissions` or adding `Reach.app` manually.
4. **Run at login** (or run `reach` in the foreground):
   ```sh
   reach service install
   reach service status
   ```
   If you use `REACH_CONFIG` or `XDG_CONFIG_HOME`, `reach service install` persists them into the LaunchAgent plist automatically.

## Using it

- Move the cursor off a screen edge that has a machine next to it, and keep going. Walk it back the same way.
- Text, images (including macOS TIFF screenshots converted to PNG), and copied files' paths come along on the clipboard. Passwords copied from a password manager stay where they are.
- Stuck? Hold left **Ctrl + Shift + Alt + Super/Cmd** to pull input back to the machine whose keyboard you're using.

`reach check` shows which edge leads where, Circle connectivity, and platform readiness. `reach arrange` with no names clears the row.

## Good to know

- Everything goes through Circle's SSH (`IPQoS=ef`). Reach opens no network port of its own, and macOS does **not** need Remote Login (`sshd`) turned on for keyboard, mouse, all clipboards up to 64 KiB both ways (text, file paths, small images), or large clipboards up to 64 MiB from **macOS -> Omarchy** (which use Omarchy's `sshd` on Reach's dedicated clipboard channel). Large clipboards (`> 64 KiB`) from **Omarchy -> macOS** require bidirectional Circle SSH: enable macOS Remote Login (`sshd`), authorize Omarchy's Circle SSH public key in macOS `~/.ssh/authorized_keys`, register the Mac's `sshd` host key with Omarchy via `omarchy circle add`, and ensure `reach` is on macOS's non-interactive SSH `PATH` (for stock Linux `reach 0.1.2` peers calling `reach accept`, add `export PATH="/opt/homebrew/bin:/Applications/Reach.app/Contents/MacOS:$HOME/.cargo/bin:$PATH"` to `~/.zshenv` or `/etc/zshenv`).
- Machines sit in one row, left to right.
- Supports Omarchy (Hyprland / Wayland) and macOS (Apple Silicon CoreGraphics + AppKit).

## Building & Packaging

```sh
cargo build --release
cargo test
```

On macOS, build `Reach.app` and a `.dmg` with `packaging/macos/build-app.sh` and `packaging/macos/build-dmg.sh`.

Run with `REACH_DEBUG=1` for detailed logs. The code's comments explain how it works, starting in `src/wl.rs`, `src/macos/mod.rs`, and `src/core.rs`.

## License

[MIT](LICENSE)
