# Packages and installation

One binary for everything: `skytender agent …` on every node, `skytender server …` on the management server.
Rolling it out to your machines is covered in [docs/ROLLOUT.md](../docs/ROLLOUT.md).

## Building packages

Everything at once on the Mac (macOS `.pkg`, Arch via Lima, Debian directly with `build-local.sh`, Arch and Debian each for both architectures):

```bash
./build-all.sh              # or only some parts: ./build-all.sh macos debian
```

`cargo clean` wipes the `target/` directory first so everything is built from scratch. Existing packages of the same version are skipped; `-f` rebuilds them. If one part fails, the others keep going; at the end the script prints a summary and verifies every `.sha256` in `dist/`. The individual scripts' environment variables still apply (e.g. `SKYTENDER_NOTARIZE=0` to skip notarization).

Layout: `packaging/debian/` (static binary, `.deb`, maintainer scripts), `packaging/arch/` (PKGBUILD), `packaging/macos/` (`.pkg` with the choices Agent and Server, launchd) and `packaging/systemd/` (units, sysusers, tmpfiles; shared by `.deb` and Arch).

| Target | Command | Output |
|---|---|---|
| Linux, static (musl) | `packaging/debian/build-static.sh [x86_64\|aarch64]` – Arch: `pacman -S musl rust-musl`, Debian: `apt install musl-tools` + `rustup target add x86_64-unknown-linux-musl`; **macOS:** `brew install zig cargo-zigbuild` + `rustup target add x86_64-unknown-linux-musl` | `target/x86_64-unknown-linux-musl/release/skytender` (runs on any distribution) |
| Debian/Ubuntu | `packaging/debian/build-local.sh [amd64\|arm64]` – builds the binary with `build-static.sh` and packages it, for both architectures if none is given (Linux and macOS); `build-local.sh <binary>` packages a prebuilt one | `dist/skytender_<ver>-1_<arch>.deb` |
| Debian, in Lima | `packaging/debian/build-lima.sh [amd64] [arm64]` – in the Lima instance `debian` (Debian 13, aarch64) | `dist/skytender_<ver>-1_{amd64,arm64}.deb` |
| Arch/EndeavourOS | `packaging/arch/build.sh` on an Arch machine (makepkg, builds from the source tree, runs the tests) | `dist/skytender-<ver>-1-<arch>.pkg.tar.zst` |
| Arch, on the Mac | `packaging/arch/build-lima.sh [x86_64] [aarch64]` – in the Lima instance `archlinux` (Arch Linux ARM) | `dist/skytender-<ver>-1-{x86_64,aarch64}.pkg.tar.zst` |
| macOS | `packaging/macos/build-pkg.sh` (Apple Silicon, arm64 only) | `dist/skytender-<ver>.pkg` and the installer app `dist/skytender-installer-<ver>.dmg` |

All scripts except `packaging/arch/build.sh` write a `.sha256` next to the package.

### Release on GitHub

```bash
./github-release.sh --dry-run    # check first
./github-release.sh
```

The script lists the packages in `dist/` (with a `.sha256`) by version, lets you pick a version and packages (default: the highest revision per platform and architecture) and verifies them: checksums; for the macOS package the installer and binary signatures, notarization and `--version`, for the installer app also that it carries the same package; for Arch and Debian the package metadata. It then creates the tag `v<version>` (clean, pushed state; Cargo.toml and a dated CHANGELOG entry must match) and creates the release as a draft. It's only published once GitHub reports the same SHA-256 for every file. The notes come from the CHANGELOG, plus a table of packages.

### Debian package

Both `.deb` packages (amd64 and arm64) can be built entirely on the Mac with a single command:

```bash
packaging/debian/build-local.sh
```

`build-static.sh` uses `musl-gcc` on Linux and `cargo-zigbuild` otherwise; `SKYTENDER_LINUX_BUILD=musl-gcc|zigbuild` forces one. Without an architecture it builds for the host on Linux and for `x86_64` on macOS; ARM machines get their binary with `build-static.sh aarch64`. Without an argument `build-local.sh` builds both architectures, with `amd64` or `arm64` only that one; the binary is built by `build-static.sh` in each case. When given a binary, it reads the architecture from it, and an `amd64`/`arm64` argument must match.

### Debian packages in Lima

```bash
packaging/debian/build-lima.sh           # amd64 and arm64
```

- Requires a Lima instance `debian` (Debian, aarch64) that mounts the home directory (Lima default). `SKYTENDER_LIMA_INSTANCE` picks a different instance.
- On the first run the script installs `build-essential`, `rustup`, `rsync`, `file`, `curl` and `xz-utils` in the VM via apt, zig from ziglang.org (version `SKYTENDER_ZIG_VERSION`, default 0.17.1, SHA-256 verified against the official index) into `~/.local`, and `cargo-zigbuild` via `cargo install`. Debian 13 doesn't package either of them.
- Both architectures are built with `cargo-zigbuild` as a static musl binary, exactly as on the Mac. `dpkg-deb --info` checks each package, and the `.sha256` comes along.
- The `target/` directory is kept in the VM, so later runs build incrementally.
- If a package of the same version already exists in `dist/`, it's skipped; `-f` rebuilds it.
- The package version is `<ver>-<revision>`; the Debian revision defaults to `1`. A rebuild of the same software version (changed units, scripts) gets `SKYTENDER_DEB_REVISION=2`; this applies to both `build-local.sh` and `build-lima.sh`.

### Arch packages on the Mac (Lima)

```bash
packaging/arch/build-lima.sh            # x86_64 and aarch64
```

- Requires a running or stopped Lima instance `archlinux` with Arch Linux ARM (aarch64) that mounts the home directory (Lima default). `SKYTENDER_LIMA_INSTANCE` picks a different instance.
- On the first run the script installs missing tools in the VM (`base-devel`, `rustup`, `zig`, `cargo-zigbuild`, `rsync`) and the runtime dependencies `restic` and `rclone`, which `makepkg` checks for.
- **aarch64** is built natively by `makepkg`, including the tests. **x86_64** is cross-built with `cargo-zigbuild` against glibc, using a separate `makepkg.conf` (`CARCH=x86_64`, no tests and no `strip`; Cargo already strips the binary).
- If a package of the same version already exists in `dist/`, the script skips that architecture and builds the rest; `-f` rebuilds it.

### macOS signing and notarization

Use an App Store Connect **team API key** for notarization. The Developer ID certificates
for signing stay in the keychain. Keep the private key and the build settings outside the
repository so all worktrees share them.

1. Save the downloaded `AuthKey_<KEY_ID>.p8` in `~/.private_keys/`.
2. Copy the [example](macos/notary.env.example) once and edit the copy. Replace the key ID
   and issuer ID from App Store Connect. The key path uses the key ID in the filename.
   The issuer ID is a UUID, separate from the signing team ID.

```bash
mkdir -p "$HOME/.config/skytender"
cp -n packaging/macos/notary.env.example "$HOME/.config/skytender/notary.env"
chmod 600 "$HOME/.config/skytender/notary.env"
${EDITOR:-vi} "$HOME/.config/skytender/notary.env"
```

Check access without uploading a build, then build the packages.

```bash
(
    source "$HOME/.config/skytender/notary.env"
    chmod 600 "$SKYTENDER_NOTARY_KEY"
    xcrun notarytool history --key "$SKYTENDER_NOTARY_KEY" \
        --key-id "$SKYTENDER_NOTARY_KEY_ID" --issuer "$SKYTENDER_NOTARY_ISSUER"
)
packaging/macos/build-pkg.sh
```

The build scripts load `~/.config/skytender/notary.env` as Bash automatically. Only use
a file you control. If any of `SKYTENDER_NOTARY_KEY` (path to the .p8 file),
`SKYTENDER_NOTARY_KEY_ID` or `SKYTENDER_NOTARY_ISSUER` is set in the environment,
provide all three there. This skips the local file, e.g. in CI.

Notarization is on by default. Use `SKYTENDER_NOTARIZE=0 packaging/macos/build-pkg.sh`
to skip it and build locally, including ad hoc builds without a Developer ID.

If there's exactly one "Developer ID Application" identity in the keychain, the script uses
it automatically; otherwise set `SKYTENDER_SIGN_APP="Developer ID Application: <Name> (<TEAMID>)"`.
With notarization enabled, the package build stops if the application identity is missing
or Apple rejects the submission. For rejected submissions it prints Apple's log.

- The binary is signed with the **hardened runtime** and a timestamp, and notarized. With this stable signature macOS keeps Full Disk Access across updates.
- **Package downloaded (e.g. from a GitHub release):** on double-click Gatekeeper checks the signature of the `.pkg`, not of the binary. If there's a "Developer ID Installer" identity in the keychain, the script signs the package with it, notarizes it and staples the ticket (`stapler`). With several identities, set `SKYTENDER_SIGN_PKG="Developer ID Installer: …"`.
- **Without an installer certificate** the `.pkg` stays unsigned. Gatekeeper then blocks a downloaded package ("Apple could not verify …"). You can still install it with `sudo installer -pkg skytender-<ver>.pkg -target /`: the command-line `installer` doesn't run a Gatekeeper check.

### macOS installer package

`build-pkg.sh` builds a product archive with `productbuild`, signed and notarized like above. It is
for Terminal and remote installation, and the [installer app](#macos-installer-app) installs with it.
Its pages, background (the Skytender mark) and choices live in `packaging/macos/resources/`; after
changing the mark, regenerate `background.tiff` with
`packaging/macos/resources/render-background.sh` (headless Chrome).

**`skytender-<ver>.pkg`** has three component packages, one per choice on the Installation Type
page (scripts in `packaging/macos/scripts/{core,agent,server}/`):

| Choice | Component | Default | Scripts |
|---|---|---|---|
| Skytender command | `skytender-core.pkg` (`de.skytender.pkg`): command, docs, `uninstall.sh`, server plist template | always | stop agent and server before the update; migrate a cbackup installation; start agent and server again where they are set up (`server prepare` hands earlier root-run server data to `_skytender`) |
| Agent | `skytender-agent.pkg` (`de.skytender.agent.pkg`): agent plist | on, off when updating a Mac that only runs the server | `agent init` if there's no `agent.toml`, start, show the pairing code |
| Server | `skytender-server.pkg` (`de.skytender.server.pkg`): no files | off; ticked and greyed out on a Mac that is a server | dialogs in the logged-in user's session (role, fleet name, fleet bundle via file dialog, passphrase, active server's address), then `skytender server setup`; the admin password is shown in a dialog and kept out of `/var/log/install.log` |

**Command line:** `sudo installer -pkg …` uses the default choices and never shows dialogs, so
it installs the command and the agent; set up a server afterwards with `sudo skytender server
setup`. Other choices come from a choice file, e.g. a Mac without the agent:

```bash
cat > no-agent.xml <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><array><dict>
  <key>choiceIdentifier</key><string>agent</string>
  <key>choiceAttribute</key><string>selected</string>
  <key>attributeSetting</key><integer>0</integer>
</dict></array></plist>
EOF
sudo installer -pkg skytender-<ver>.pkg -target / -applyChoiceChangesXML no-agent.xml
```

To remove agent or server: `sudo /usr/local/share/skytender/uninstall.sh [--agent | --server] [--purge]`.

To see which choices a package would use on this Mac:
`installer -pkg skytender-<ver>.pkg -target / -showChoicesXML`.

### macOS installer app

`packaging/macos/build-app.sh` (called at the end of `build-pkg.sh`) builds **Skytender Installer**,
a SwiftUI app in `packaging/macos/installer/`, and packs it into
`dist/skytender-installer-<ver>.dmg`, signed, notarized and stapled like the packages. It installs,
updates and removes agent and server ([use](../docs/ROLLOUT.md#the-installer-app)).

| Target | Runs as | Task |
|---|---|---|
| `SkytenderInstaller` | user | the windows; reads the state of the Mac, reads the fleet bundle, asks for the administrator password |
| `SetupHelper` | root | carries out the steps and reports back over a Unix socket |
| `SetupKit` | – | state, plan (which steps lead to the choice), protocol; tested |

- The app carries `skytender-<ver>.pkg` and `uninstall.sh`, and uses them: installing runs
  `installer` with the Agent choice, removing runs `uninstall.sh`, and the server is set up with
  `skytender server setup`. There is no second implementation of these steps.
- The helper accepts only a fixed list of steps, no paths or commands. It copies both files to a
  directory only root can write and compares their SHA-256 with the values compiled into it.
- The bundle's passphrase and a new admin password go only over the socket and never into a file,
  an argument list or the log.

```bash
swift test --package-path packaging/macos/installer --scratch-path target/macos-installer/test
packaging/macos/build-app.sh --no-dmg       # only the app, needs dist/skytender-<ver>.pkg
# Try it without changing anything: the helper runs without root and only logs its commands
SKYTENDER_SETUP_SIMULATE=1 "target/macos-installer/Skytender Installer.app/Contents/MacOS/SkytenderInstaller"
```

`SKYTENDER_SETUP_STATE` (JSON with all fields of `MacState`) simulates another Mac and
`SKYTENDER_SETUP_FAIL=<message>` a failing server setup. After changing the mark, regenerate the
icon with `packaging/macos/installer/render-icon.swift`.

## What the packages do

| | Linux (.deb / Arch) | macOS (.pkg) |
|---|---|---|
| Binary | `/usr/bin/skytender` | `/usr/local/bin/skytender` |
| Agent | set up (`/etc/skytender/agent.toml`, node ID) and started (`skytender-agent.service`, root) | choice "Agent" (on by default): set up (`/Library/Application Support/skytender/agent.toml`) and started (`de.skytender.agent`, root) |
| Pairing code | shown in the install output; `sudo skytender agent pairing-code` | same |
| Server | unit `skytender-server.service` as system user **`skytender`** (created by the package), off until `sudo skytender server setup` | choice "Server" (off by default) asks in dialogs and runs `server setup`; or later `sudo skytender server setup`. It creates the system user **`_skytender`** (alias `skytender`) and installs the launchd job ([details](../docs/ROLLOUT.md#server-or-standby-on-a-mac)) |
| Upgrade | restarts running services | stops and restarts the agent and the server where they are set up (the server's plist in `/Library/LaunchDaemons` is replaced); [details](../docs/ROLLOUT.md#updates-on-a-mac) |
| Removal | stops services; **configuration, repo passwords and data are kept** | Skytender Installer (switch off Agent, Server or both) or `sudo /usr/local/share/skytender/uninstall.sh [--agent \| --server] [--purge]`; data is kept unless purged, and the command goes once neither agent nor server is left ([details](../docs/ROLLOUT.md#removing-agent-or-server-from-a-mac)) |

### Upgrading from cbackup

Skytender was called cbackup up to version 0.4.0. Install the new package over the old one
(`apt install ./skytender_….deb`, `pacman -U skytender-….pkg.tar.zst`, or the `.pkg` on macOS).
It removes the `cbackup` package and its services, moves `/etc/cbackup`, `/var/lib/cbackup` and
`/var/lib/cbackup-server` (macOS: `/Library/Application Support/cbackup*` and
`/Library/Logs/cbackup`) to the new names, fixes the paths in `agent.toml` and starts the
agent, plus the server if one was set up on that machine. Pairings, repo passwords and the
server database are kept. The wire protocol is unchanged, so old and new agents and servers
work together and the machines can be updated one at a time.

Afterwards:

- macOS: grant Full Disk Access to `/usr/local/bin/skytender` and remove the old `cbackup` entry.
- Linux: the old system user is no longer needed (`sudo userdel cbackup`).
- Rename any `CBACKUP_*` environment variables (e.g. in your shell profile for the build scripts) to `SKYTENDER_*`.

## Setting up the server

```bash
sudo skytender server setup --name home      # Linux and macOS
```

`setup` makes sure the system user exists (macOS: creates `_skytender`), creates the fleet in
the data directory, gives the directory to that user and starts the service (systemd or launchd)
at every boot. On a machine that is already set up it only restarts the server. On a Mac the
installer's **Server** choice runs it for you (see [macOS installer package](#macos-installer-package)).

- **Web UI:** `https://<server>:8443`. The certificate comes from your own fleet CA: import `/ca.pem` as trusted or accept the warning once.
- **Server API for a standby:** port 8444 (mTLS, fleet certificates only).
- **Certificates** are renewed by the server itself: agent and server certificates 60 days, the web certificate 30 days before expiry.
- **After setup**, create a fleet bundle and an emergency kit (Settings) and keep them offline.

### Standby (second server)

```bash
sudo skytender server setup --import fleet.stbundle --standby <active-server>:8444
```

If the active server fails: standby UI → Settings → **Promote**. If the old server comes back, it demotes itself. **Migration:** `setup --import` without `--standby` on the new machine (epoch + 1), then shut down the old one.

## Requirements on every node

**restic ≥ 0.17** and **rclone** with the remotes of the targets in use: easiest is the central rclone.conf uploaded under Targets in the web UI, which the server distributes to every node; otherwise configured for the root user or as `rclone.conf` next to `agent.toml`.
- Debian 12 and Ubuntu 24.04 ship versions that are too old; where to get newer ones is in [docs/ROLLOUT.md](../docs/ROLLOUT.md).
- kDrive (and other OAuth remotes with a refresh token): with the central rclone.conf the server renews the token and hands the nodes only the valid access token. Only a node with its own local rclone configuration needs its own token (`rclone config reconnect kdrive:`).

## Usage

| Command | Purpose |
|---|---|
| `skytender agent check` | check configuration, restic/rclone (minimum version), repos and next scheduled runs |
| `skytender agent status` | running jobs with progress, plan status, power, blockers |
| `skytender agent run-now <plan> [--wait]` / `--all` | back up now (ignores laptop conditions) |
| `skytender agent jobs [-n 20] [--plan p] [--json]` | history with upload throughput and retries |
| `skytender agent snapshots <target>` / `ls <target> <snapshot> [path]` | snapshots and their contents |
| `skytender agent restore <target> <snapshot> <path>… [--to DIR] [--overwrite never]` | restore (default: new directory under `/var/tmp/skytender-restore`) |
| `skytender agent run-now prune:<target>` / `check:` / `verify:` | manual maintenance |
| `skytender agent pairing-code` / `unpair` | pair / unpair (stop the agent first) |
| `skytender agent events [--since N]` / `reload` | event buffer / reload configuration |
| `sudo skytender server setup [--import F [--standby H:8444]]` | make this machine a server (or standby) and start it |
| `skytender server init` / `run` / `set-password` | create a fleet by hand, run the server, change the admin password |
| `skytender server export-bundle --out F [--no-db]` / `import-bundle F [--standby H:8444] [--ca-only]` | migration, standby, rebuild from the agents |
| `skytender server promote` | make a standby/demoted server active (stop the server first) |
| `skytender server emergency-kit --out F` / `skytender kit open F [--out DIR]` | create the emergency kit / open it without a server |

The CLI reads passphrases for the bundle and kit from `SKYTENDER_PASSPHRASE` or stdin.
