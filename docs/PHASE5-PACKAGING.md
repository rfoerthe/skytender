# Phase 5 – Packaging & Rollout

As of: 2026-11-29 · Acceptance criterion per the plan: **rollout Linux server → VMs → MacBooks**. Packages and guide are finished and tested; you carry out the rollout to your machines with [docs/ROLLOUT.md](ROLLOUT.md) (your decision of Nov 29).

## What was built

| Component | Result |
|---|---|
| **Static Linux build** | `packaging/debian/build-static.sh` → musl, `static-pie`, 15 MB, runs on Debian, Ubuntu, Arch without a glibc dependency |
| **.deb** | `packaging/debian/build-local.sh` (only `ar`/`tar`, also builds without dpkg): binary, units, sysusers/tmpfiles, docs; postinst sets up and starts the agent, creates the system user `skytender` |
| **Arch** | `packaging/arch/PKGBUILD` + `build.sh` (makepkg from the source tree, `check()` runs all tests), `skytender.install` |
| **macOS .pkg** | `packaging/macos/build-pkg.sh`: universal binary (arm64 + x86_64); with `SKYTENDER_SIGN_APP`, signing with hardened runtime + timestamp, [notarization with an App Store Connect team key](../packaging/README.md#macos-signing-and-notarization); pre-/postinstall set up and start the agent; `uninstall.sh` |
| **Server as a system user** | `skytender-server.service`: `User=skytender`, `ProtectSystem=strict`, `NoNewPrivileges`, `PrivateTmp/Devices`, only `/var/lib/skytender-server` writable; only starts once a fleet exists |
| **Certificate renewal** | Agent: `GET /v1/cert/csr` (same key) + `PUT /v1/cert`, TLS switches over without a restart. The server renews agent certificates at < 60 days, its own server certificate at < 60 days, the web certificate at < 30 days (at startup and daily; listeners pick up new certificates without a restart). Alarm `cert` only once an agent certificate has < 30 days left |
| **Minimum restic version** | 0.17: `agent check` aborts with a hint, the agent logs an error at startup, the server raises alarm `version` |
| **Rollout guide** | [docs/ROLLOUT.md](ROLLOUT.md): preparation, Linux server, VM host/VMs (staggered start times, standby on a VM), MacBooks (Full Disk Access, staggered initial backup of the 1.2 TB MacBook), follow-up tasks, updates |

## Tests

| Test | Result |
|---|---|
| macOS package built unsigned | ✅ universal (x86_64 + arm64), ad-hoc signed with identifier `de.skytender.skytender`, payload and scripts complete |
| Static Linux binary | ✅ `static-pie`, no loader needed |
| **.deb on Debian 12** (Docker) | ✅ installation creates the `skytender` user (via `adduser` without systemd), `/var/lib/skytender-server` 0700, agent configuration; reports missing restic; `server init` as the system user; upgrade; removal leaves configuration and data in place |
| **Arch package on server1** | ✅ replaces the manual installation; sysusers creates `skytender`, agent runs from `/usr/bin/skytender`, job history preserved |
| Server as `skytender` via systemd | ✅ runs unprivileged (agent as root), ports 8443/8444, pairing from the Mac |
| **Certificate renewal** (threshold temporarily set to 1000 days via drop-in) | ✅ agent certificate renewed right after pairing, server still reaches the agent via mTLS afterwards |
| Unit tests | ✅ 60 (incl. restic version parser), on macOS and Linux; `makepkg check()` green |

## Bugs found and fixed during testing

- **"Static" musl binary crashed immediately.** Using `musl-gcc` as the linker produced a hybrid of a static binary and a dynamic loader. Now `musl-gcc` only compiles the C code (ring, SQLite), and linking is done with Rust's own static musl target. The build script aborts if the result still needs a loader.
- **AppleDouble entries in the .pkg.** The `com.apple.provenance` attribute set by macOS can't be removed. On installation it turns back into an attribute, and no `._` files are created. Harmless, documented in the script.

## Notes for the rollout

- **Developer ID:** This Mac has a "Developer ID Application" identity, but no "Developer ID Installer". For your own machines the signed binary is enough; the `.pkg` stays unsigned and is installed with `sudo installer`.
- **Debian/Ubuntu:** restic and rclone from the distribution packages are too old (restic < 0.17, rclone without Internxt). Use the official binaries, see ROLLOUT.md.
- **server1** now uses the Arch package instead of the manual installation (`/usr/bin/skytender`, units under `/usr/lib/systemd/system`).

Test setup torn down (2026-11-29):
- Test server on server1 disabled, test fleet deleted from `/var/lib/skytender-server` (the empty directory belongs to the package).
- Agent unpaired; it runs with its local `agent.toml` again.
- Docker image `debian:12` removed.

Deliberately kept: the Arch package `skytender` (agent), `musl`/`rust-musl` for future static builds, the test repos `repos/a` and `repos/b`.
