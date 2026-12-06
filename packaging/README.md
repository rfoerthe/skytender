# Packages and installation

One binary for everything: `skytender agent …` on every node, `skytender server …` on the management server.
Rolling it out to your machines is covered in [docs/ROLLOUT.md](../docs/ROLLOUT.md).

## Building packages

Everything at once on the Mac (macOS `.pkg`, Arch via Lima, Debian directly with `build-local.sh`, Arch and Debian each for both architectures):

```bash
./build-all.sh              # or only some parts: ./build-all.sh macos debian
```

`cargo clean` wipes the `target/` directory first so everything is built from scratch. Existing packages of the same version are skipped; `-f` rebuilds them. If one part fails, the others keep going; at the end the script prints a summary and verifies every `.sha256` in `dist/`. The individual scripts' environment variables still apply (e.g. `SKYTENDER_NOTARY_PROFILE=` to skip notarization).

Layout: `packaging/debian/` (static binary, `.deb`, maintainer scripts), `packaging/arch/` (PKGBUILD), `packaging/macos/` (`.pkg`, launchd) and `packaging/systemd/` (units, sysusers, tmpfiles; shared by `.deb` and Arch).

| Target | Command | Output |
|---|---|---|
| Linux, static (musl) | `packaging/debian/build-static.sh [x86_64\|aarch64]` – Arch: `pacman -S musl rust-musl`, Debian: `apt install musl-tools` + `rustup target add x86_64-unknown-linux-musl`; **macOS:** `brew install zig cargo-zigbuild` + `rustup target add x86_64-unknown-linux-musl` | `target/x86_64-unknown-linux-musl/release/skytender` (runs on any distribution) |
| Debian/Ubuntu | `packaging/debian/build-local.sh [amd64\|arm64]` – builds the binary with `build-static.sh` and packages it, for both architectures if none is given (Linux and macOS); `build-local.sh <binary>` packages a prebuilt one | `dist/skytender_<ver>-1_<arch>.deb` |
| Debian, in Lima | `packaging/debian/build-lima.sh [amd64] [arm64]` – in the Lima instance `debian` (Debian 13, aarch64) | `dist/skytender_<ver>-1_{amd64,arm64}.deb` |
| Arch/EndeavourOS | `packaging/arch/build.sh` on an Arch machine (makepkg, builds from the source tree, runs the tests) | `dist/skytender-<ver>-1-<arch>.pkg.tar.zst` |
| Arch, on the Mac | `packaging/arch/build-lima.sh [x86_64] [aarch64]` – in the Lima instance `archlinux` (Arch Linux ARM) | `dist/skytender-<ver>-1-{x86_64,aarch64}.pkg.tar.zst` |
| macOS | `packaging/macos/build-pkg.sh` (universal arm64 + x86_64) | `dist/skytender-<ver>.pkg` |

All scripts except `packaging/arch/build.sh` write a `.sha256` next to the package.

### Release on GitHub

```bash
./github-release.sh --dry-run    # check first
./github-release.sh
```

The script lists the packages in `dist/` (with a `.sha256`) by version, lets you pick a version and packages (default: the highest revision per platform and architecture) and verifies them: checksums; for the macOS package the installer and binary signatures, notarization and `--version`; for Arch and Debian the package metadata. It then creates the tag `v<version>` (clean, pushed state; Cargo.toml and a dated CHANGELOG entry must match) and creates the release as a draft. It's only published once GitHub reports the same SHA-256 for every file. The notes come from the CHANGELOG, plus a table of packages.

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

```bash
xcrun notarytool store-credentials general-notary --apple-id <apple-id> --team-id <TEAMID>   # once
packaging/macos/build-pkg.sh
```

By default the script notarizes with the profile `general-notary`. `SKYTENDER_NOTARY_PROFILE=<profile>`
picks a different profile; `SKYTENDER_NOTARY_PROFILE=` (empty) turns notarization off – that
also lets you build ad hoc without a Developer ID.

If there's exactly one "Developer ID Application" identity in the keychain, the script uses
it automatically; otherwise set `SKYTENDER_SIGN_APP="Developer ID Application: <Name> (<TEAMID>)"`.
It aborts if there's a profile but no identity, and also if Apple rejects the notarization
(printing Apple's log).

- The binary is signed with the **hardened runtime** and a timestamp, and notarized. With this stable signature macOS keeps Full Disk Access across updates.
- **Package downloaded (e.g. from a GitHub release):** on double-click Gatekeeper checks the signature of the `.pkg`, not of the binary. If there's a "Developer ID Installer" identity in the keychain, the script signs the package with it, notarizes it and staples the ticket (`stapler`). With several identities, set `SKYTENDER_SIGN_PKG="Developer ID Installer: …"`.
- **Without an installer certificate** the `.pkg` stays unsigned. Gatekeeper then blocks a downloaded package ("Apple could not verify …"). You can still install it with `sudo installer -pkg skytender-<ver>.pkg -target /`: the command-line `installer` doesn't run a Gatekeeper check.
- **Installer window:** the script wraps the payload with `productbuild`, which adds the Skytender mark as the window's background, a welcome page and a closing page with the next steps (Full Disk Access, pairing, rclone for root). These live in `packaging/macos/resources/`; after changing the mark, regenerate `background.tiff` with `packaging/macos/resources/render-background.sh` (headless Chrome).

## What the packages do

| | Linux (.deb / Arch) | macOS (.pkg) |
|---|---|---|
| Binary | `/usr/bin/skytender` | `/usr/local/bin/skytender` |
| Agent | set up (`/etc/skytender/agent.toml`, node ID) and started (`skytender-agent.service`, root) | set up (`/Library/Application Support/skytender/agent.toml`) and started (`de.skytender.agent`, root) |
| Pairing code | shown in the install output; `sudo skytender agent pairing-code` | same |
| Server | unit `skytender-server.service` as system user **`skytender`**, only starts after `server init`/`import-bundle` | plist in `/usr/local/share/skytender/`, copy it to `/Library/LaunchDaemons` only if needed |
| Upgrade | restarts running services | stops and restarts the agent |
| Removal | stops services; **configuration, repo passwords and data are kept** | `sudo /usr/local/share/skytender/uninstall.sh` (`--purge` also deletes data) |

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
sudo -u skytender skytender server init --data /var/lib/skytender-server --name home   # Linux
sudo systemctl enable --now skytender-server
```

- **Web UI:** `https://<server>:8443`. The certificate comes from your own fleet CA: import `/ca.pem` as trusted or accept the warning once.
- **Server API for a standby:** port 8444 (mTLS, fleet certificates only).
- **Certificates** are renewed by the server itself: agent and server certificates 60 days, the web certificate 30 days before expiry.
- **After setup**, create a fleet bundle and an emergency kit (Settings) and keep them offline.

### Standby (second server)

```bash
sudo -u skytender skytender server import-bundle fleet.stbundle --data /var/lib/skytender-server --standby <active-server>:8444
sudo systemctl enable --now skytender-server
```

If the active server fails: standby UI → Settings → **Promote**. If the old server comes back, it demotes itself. **Migration:** `import-bundle` without `--standby` on the new machine (epoch + 1), then shut down the old one.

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
| `skytender server init` / `run` / `set-password` | set up the server, run it, change the admin password |
| `skytender server export-bundle --out F [--no-db]` / `import-bundle F [--standby H:8444] [--ca-only]` | migration, standby, rebuild from the agents |
| `skytender server promote` | make a standby/demoted server active (stop the server first) |
| `skytender server emergency-kit --out F` / `skytender kit open F [--out DIR]` | create the emergency kit / open it without a server |

The CLI reads passphrases for the bundle and kit from `SKYTENDER_PASSPHRASE` or stdin.
