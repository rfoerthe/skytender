# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and version numbers follow
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [2.0.2] - 2026-12-26

### Summary
This release changes how Skytender is packaged for macOS. Existing 2.0.1 installations
can stay in place. The agent, server and backup formats are unchanged.

### Changed
- The macOS installer app and package now require Apple Silicon (arm64). For Intel Macs,
  use the [2.0.1 universal packages](https://github.com/rfoerthe/skytender/releases/tag/v2.0.1).
  Linux packages still support x86-64 and ARM64.
- macOS builds now use an [App Store Connect team key](packaging/README.md#macos-signing-and-notarization)
  for notarization. Set `SKYTENDER_NOTARIZE=0` for local builds without notarization.

## [2.0.1] - 2026-12-25

### Summary
This patch fixes certificate name mismatches when you open the web UI using the
server's full LAN DNS name. Update the management server and any standby. Agent-only
nodes need no update. The fleet CA and existing pairings stay the same.

### Fixed
- A server that reports only its short hostname can now discover its full name
  from local DNS search domains. Skytender checks that the name resolves to a LAN
  address on the server. For other domains or aliases, set `SKYTENDER_WEB_FQDN`
  as described in the [rollout guide](docs/ROLLOUT.md).
- At startup and during the daily certificate check, Skytender replaces the web
  certificate if a required DNS name is missing, even if the certificate is still valid.
- Newly issued web certificates include the fleet CA's key identifier so clients
  using strict X.509 verification can validate the certificate chain.

## [2.0.0] - 2026-12-25

### Summary
You can now investigate a failed backup and follow a running transfer without leaving
the dashboard. Update the management server to get the new interface. Agents running
1.6.0 can stay in place. The agent protocol, database schema and repository layout
are unchanged from 1.6.0. No migration or re-pairing is needed.

### Added
- Filter nodes by name, address or operating system. Select a row to inspect alerts,
  plans, last successful backups and configuration status alongside the fleet.
  The filter and selection survive automatic refreshes.
- Watch upload speed over the last 30 minutes of a running backup. The graph appears
  after two measurements. The server uses existing agent polls and keeps the samples
  in memory only.
- Open the emergency kit section in Settings directly from the dashboard sidebar
  on larger screens.

### Changed
- The dashboard puts the last 14 runs next to each node and adapts the inspector
  to narrow screens. Both themes use new icons for the four fleet metrics.
- The sign-in page and emergency kit shortcut share a lighthouse illustration.
  The server ships all artwork with the application.

## [1.6.0] - 2026-12-23

### Summary
Backups left over from deleted or renamed plans can be found, deleted or taken over by a new plan.
Restores that wait for maintenance are listed and survive a restart, backups that couldn't be
deleted raise an alert, and a standby shows its own alerts. Server and agents changed: update the
server and a standby first, then the agents; the new server works with 1.5.x agents until then.
**Retention now treats all backups of a plan as one group. If you have changed a source's paths, the
first cleanup after the agent's update can remove more backups than usual:** check the retention of
such plans before you update their node.

### Added
- **Backups without a plan:** the snapshots page of a target lists what deleted or renamed plans left
  there, with number, period and folders, and marks these snapshots. “Delete backups” removes them
  for good after showing what goes and asking for the admin password; until now that took a plan to
  delete along with them. “Create plan again” opens the form for a new plan that takes them over, so
  that retention applies to them again. After deleting or moving a plan whose backups are kept, the
  message links to them. This only needs the new server.
- **Alert when deleting backups fails for good:** once the agent has given up on “Delete backups”, the
  server raises an alert. It closes when the backups are deleted after all, when a plan of that name
  exists on the target again, or when the target is deleted. Needs the new agent.
- **Questions before backups lose their plan or target:** renaming a plan that may have backups, and
  changing the remote or base path of a target that may hold some, says what happens to them and asks
  for confirmation.

### Changed
- **Retention applies to all backups of a plan together.** restic grouped them by folders, so after a
  change of a source's paths the old backups were kept in addition to the new ones, for good. **The
  first cleanup after the agent's update can therefore remove more backups than usual** for plans
  whose source paths have changed.
- **“Send test email” uses the settings in the form,** saved or not, and leaves the form filled in.

### Fixed
- **A reinstalled agent no longer overwrites its earlier runs:** it counts from 1 again, and the
  server replaced the old runs with the new ones. The server now numbers them on. With older agents
  it only notices if the node has fewer events than before at the next contact.
- **Restores that wait for maintenance** were reported as “started”, weren't visible anywhere and got
  lost when the agent restarted. The node page now lists them, and they survive a restart. Needs the
  new agent.
- **A standby shows its alerts:** “active server unreachable”, and what it finds while it stands in,
  only went out by email. The dashboard of a standby or demoted server now lists them.
- **Names with special characters:** for a plan, source or target such as `docs#1`, “Edit”, “Back up
  now” and other links led to `docs`. The names `.` and `..` are no longer allowed.
- **The configuration state on the node page** (“pending”, “up to date”), Online/Offline and the last
  poll error now update without reloading the page.
- **The saved SMTP password can be removed.**
- **Clearer forms:** the plan form says that 0 in all retention fields keeps everything, and that a
  bandwidth limit is chosen when a backup starts and doesn't change until it ends.

## [1.5.1] - 2026-12-22

### Summary
Fixes for the server. “Overdue” alerts follow the plan's real schedule and wait for nodes that are
offline, and the dashboard counts overdue plans. Backups you keep when deleting or moving a plan
stay reachable, deleted sources and plans no longer come back, and saving a plan or target no longer
drops settings that the form doesn't show. Only the server changed: update it and a standby; agents
of 1.5.0 don't need this update. If a machine that should always be on fails, the first alert is now
“unreachable”, after 168 hours by default: lower the limit under Settings if that is too late for
you.

### Fixed
- **No false “overdue” alerts for irregular schedules:** a plan for Mondays to Fridays was reported
  every Saturday, one for 9 to 17 o'clock every evening, and an hourly one with a time window every
  night. A plan is now overdue half an interval after a slot it really missed; time during which its
  window is closed doesn't count.
- **New plans aren't overdue at once:** on a node paired some time ago, a new plan was reported
  before its first run was due. The time now counts from when the plan was created, renamed, enabled
  or got its current schedule or target.
- **A laptop that is switched off isn't overdue:** its plans were reported after three days, although
  the node only counts as unreachable after seven. Plans are no longer reported while their node is
  offline. Once it is back, they get three hours online to catch up; short sessions add up. An alert
  that is already open stays open. This applies to every node: if a machine that should always be on
  fails, the first alert is now “unreachable”, after 168 hours by default (see Settings).
- **The dashboard counts overdue plans:** it said “all plans succeeded” next to an overdue alert.
  Overdue plans now have a count of their own there and are marked on the node page.
- **Saving a plan or target keeps settings that the form doesn't show:** a plan lost its download
  limits, all bandwidth rules after the first, and a time window without a limit; a target lost its
  `password_file`, so nodes looked for the repo password in the wrong place. The forms now show these
  settings and keep them; the bandwidth settings can be removed with a checkbox.
- **Kept backups stay reachable:** after deleting a target's last plan on a node with “Keep the
  backups”, or moving that plan to another target, the node no longer knew the old target: its
  snapshots couldn't be browsed or restored in the web UI, and the repo password disappeared from
  the emergency kit. The node now keeps the target until it is deleted under Targets, which warns
  about the backups it still holds. Targets that were already lost this way come back by creating a plan
  on them again; it can then be deleted with “Keep the backups”.
- **A target named “rclone”** couldn't be edited, and deleting it removed the central rclone.conf
  instead. The rclone.conf now has addresses of its own (`/rclone…`).
- **Deleted sources and plans no longer come back:** if a node's last source or plan was deleted, the
  server took it over from the agent again at the next contact.
- **Forget node:** the dialog now says that run history, events and repo passwords are deleted too,
  and that a node whose agent stays paired comes back after a restart. Open alerts of the node are closed; a
  “Config rejected” alert used to stay open forever.

## [1.5.0] - 2026-12-21

### Summary
Backups now read four source files at once instead of two, which speeds up many small files on
an SSD; the number can be set per node. Only the agent changed. Server and agents can be updated
in any order. Add `read_concurrency` to a node's agent.toml only after updating its agent: older
agents reject a file with this setting.

### Added
- **Read concurrency per node:** `read_concurrency` under `[agent]` in agent.toml sets how many files
  restic reads at once during a backup (`--read-concurrency`, 1–64). It stays on the node, also when
  a server manages the rest of its configuration. If the source is on a hard disk, 1 or 2 may be
  the better choice.

### Changed
- **Backups read 4 files at once instead of 2** (restic's default). With many small files on an SSD
  this was about a quarter faster in a test (`/usr/include` to a local target, 45 → 57 MB/s); large
  files were about as fast as before.

## [1.4.0] - 2026-12-21

### Summary
The restic pack size can be set per target: for large repos, 64 MiB instead of 16 leaves about
a quarter of the files on the target. If an agent is too old for a setting, the server now
raises an alert. The dashboard shows each node's agent version. Server and agent both changed.
They can be updated in any order as long as every target keeps the default of 16; before
changing it, update the server, a standby and all agents using the target. Agents of 1.3.0 keep working with a 1.4.0 server.

### Added
- **Pack size per target:** a target now has a “Pack size (MiB)” (4–128, default 16 as before),
  passed to restic as `--pack-size` for backups and prune. In agent.toml it is `pack_size_mib`
  under `[[target]]`. For repos from about 500 GB, 64 leaves only about a quarter of the files on
  the target; in a test against pCloud backups got no more than a few percent faster (16
  connections: 416 → 431 Mbit/s). It needs more temporary space on the node: pack size ×
  (connections + 1). Existing files keep their size. A value other than 16 needs the new version
  on the agents using the target and on a standby: older agents reject the config and keep their
  previous one. Without such a value nothing changes for them.

- **Skytender Installer, a native macOS app:** `skytender-installer-<version>.dmg` installs, updates
  and removes. Switch Agent and Server on or off; switching off removes that part, and with both off
  Skytender is gone completely. Data stays unless you choose to delete it, which needs an extra
  confirmation. Setting up a server (new fleet, standby, take over, earlier server) happens in the
  same window. The `.pkg` remains for Terminal and remote installation.

- **Agent version on the dashboard:** the node list shows the version each node runs, below the
  state of its configuration. Until now it was only on the node's own page. An offline node shows
  the version it last reported.

### Changed
- **Alert when an agent can't read its config:** if an agent is too old for a setting, the server
  now raises the “Config rejected” alert and says to update the node. Until now that was only in
  the server's log.
- **macOS installer:** on a Mac that already is a server, the greyed-out **Server** choice is now
  ticked. Until now it was unticked and marked as skipped, although the server is always updated.

### Removed
- **macOS uninstaller package:** `skytender-uninstall-<version>.pkg` is no longer built; Skytender
  Installer replaces it. In Terminal, `/usr/local/share/skytender/uninstall.sh` works as before.

## [1.3.0] - 2026-12-20

### Summary
Running jobs show more: backups their current and average upload speed, and deleting,
pruning and cancelling the current step with its own progress. Deleting a plan with its
backups can also remove snapshots left over from plans that no longer exist. The Mac stays
awake during all jobs, on battery too as long as the lid is open. Fixed: a plan created
again after its backups were deleted starts from scratch, and deleted snapshots are no
longer linked. Server and agent both changed. Coming from 1.2.0 they can be updated in any
order; coming from 1.1.x or older, update the server (and a standby) first, as for 1.2.0.
Agents of 1.2.0 keep working with a 1.3.0 server, but the speed, the steps, staying awake
on battery and the fresh start of a plan need a 1.3.0 agent.

### Added
- **Snapshots left over from plans that no longer exist:** when deleting a plan with its backups,
  the dialog now finds snapshots in the repository whose plan was deleted or renamed earlier, and
  offers to delete them too (not preselected). Until now they stayed forever: no retention rule
  covers them, and data they share with the deleted backups wasn't freed. Only the server needs
  the update.
- **Transfer speed while a backup runs:** the node page, the overview and `skytender agent
  status` show the current speed (last 10 seconds) and the average of the run in Mbit/s. It is
  measured by rclone, so it counts what actually goes to the target, not how fast files are read.
- **Progress while deleting backups, pruning and cancelling:** deleting and pruning stayed at
  “0 %” until they were done, and a cancelled backup didn't show how far removing its upload was.
  Now the page names the current step (removing the snapshots, finding data still in use,
  repacking, deleting data files …) with its own count and percentage. While there's nothing to
  count, the bar moves instead of showing 0 %.

### Changed
- **The Mac stays awake during more jobs:** the agent now also prevents idle sleep on battery
  (`caffeinate -i`, in addition to `-s`, which only works on AC power), and does so for prune,
  check and deleting backups too, not only for backup, verify and restore. On battery the Mac
  still sleeps when the lid is closed, or when the job started while it was only briefly awake
  in the background; the condition “AC power only” avoids that. If `caffeinate` can't be
  started, the agent log now says so.

### Fixed
- **A plan created again after its backups were deleted starts from scratch:** the agent still
  remembered the old plan's last success under the same name. The new plan showed it as its
  own, and an “every …” schedule waited for it to expire before the first backup.
- **No more links to deleted snapshots:** runs whose snapshot went with the backups of its plan
  stay in “Recent runs”, but the snapshot is marked “deleted” instead of linking to an error.
- **A snapshot that no longer exists** (e.g. removed by the retention rules) is now explained
  when opened, instead of a “502” error after half a minute.

## [1.2.0] - 2026-12-20

### Summary
Deleting a plan can now delete its backups too. The dialog first shows what would go: the
repository, the number of snapshots and their period, and the space that becomes free. The
admin password confirms it; snapshots of other plans in the same repository are kept.
Server and agent both changed: update the server (and a standby) first, since an older
server can't read the new “Delete backups” job. Agents of 1.1.x keep working with a 1.2.0
server, but deleting backups needs a 1.2.0 agent.

### Added
- **Delete a plan together with its backups:** “Delete” in the plans table now opens a dialog
  that asks whether to keep the plan's backups (as before) or delete them too. For the
  latter it shows the repository, the number of snapshots, the period they cover, the space
  that becomes free (worked out by restic in a dry run: data that other plans' snapshots
  also use doesn't count), the size of the newest backup, the folders, the other plans in the
  same repository (their snapshots are kept) and whether another plan has a copy of the same
  source on another target, with a warning if there is none. The admin password confirms it.
  The agent then stops a running backup of the plan, deletes the plan's snapshots (`restic
  forget`) and frees the space (`prune`). The job shows up under “Recent runs” as “Delete
  backups”; it resumes after a restart of the agent and is retried after a failure like a
  backup. The repository itself stays, even if it is empty. Agent API: `GET
  /v1/targets/{target}/plans/{plan}/reclaimable`, `POST …/delete-backups` (role server).
  Update the server (and a standby) before the agents; with an older agent the dialog only
  offers to keep the backups.

## [1.1.0] - 2026-12-19

### Summary
A running backup can be stopped from the node page or with `skytender agent cancel`; a
stopped backup removes the data it had already uploaded and ends as “cancelled”. The agent
now reaches rclone through a private Unix socket instead of a pipe, which makes uploads to
some rclone backends many times faster (filen: about 22 → 346 Mbit/s with 32 connections).
The central rclone.conf on the Targets page is shown and edited in one field. Fixed: a
remote with `global.progress = true` no longer breaks its backups, and prune works on
targets with one connection. Server and agent both changed: update the server first, since
an older server can't read the new “cancelled” status. Agents of 1.0.x keep working with a
1.1.0 server, but “Stop” needs a 1.1.0 agent.

### Added
- **Stop a running backup:** the node page has a “Stop” button on every running job, and
  `skytender agent cancel <plan>` (or `--job ID`) does the same on the node. restic stops,
  and the agent then removes the data the backup had uploaded from the target (`restic prune
  --max-unused unlimited`: only data no snapshot uses is deleted, nothing is repacked). While
  that runs the job shows “cancelling”, and restores of the repo wait for it. The run ends
  with the new status “cancelled” and the amount of data removed. A cancelled run is not
  retried and does not count as a failure: a cron plan waits for its next slot, an “every”
  plan for one interval. Maintenance and restores can be stopped too (nothing is removed
  for them). If the agent stops during the cleanup, the target's next prune removes the
  rest. Agent API: `POST /v1/jobs/{id}/cancel` (role server). Update the server before the
  agents: an older server can't read the new status.

### Changed
- **One field for the central rclone.conf:** the Targets page no longer has a separate
  viewer and paste box. A single field shows the rclone.conf read-only with tokens and
  passwords hidden; the “Edit” switch loads the plain text (with the current tokens) into
  the same field to edit it, load a file into it and save it. Switching off asks before
  dropping unsaved edits. The plain text is fetched only on demand (`GET /p/rclone-conf`,
  never cached, logged) and is no longer reachable via `/targets?reveal=1`. Saving text
  that still contains the hidden placeholder `••••••••` is refused instead of overwriting
  the secrets.
- **Faster uploads to some rclone remotes:** the agent no longer lets restic start rclone
  itself and talk to it through a pipe. For each restic call it now runs `rclone serve
  restic` on a private Unix socket in its state directory (`tmp/`) and points restic at it
  (`rest:http+unix://…`). Some rclone backends are much slower when data arrives through a
  pipe: on a filen target restic went from about 22 to 229 Mbit/s with 16 connections and
  346 Mbit/s with 32 (sftp unchanged at 429 Mbit/s). The repository, its password and the
  restic cache stay the same, messages still show the `rclone:` repository, and rclone
  stops (and its socket is removed) when restic ends, is cancelled or the agent stops.
  `rclone_transport = "stdio"` under `[agent]` in agent.toml switches back. More
  connections on a target (e.g. 32) now pay off for such backends. The rclone overrides
  below (`global.progress=false,global.interactive=false`) apply to both ways.

### Fixed
- **A remote with `global.progress = true` in rclone.conf no longer breaks its backups:**
  restic talks to rclone over its stdin/stdout (`rclone serve restic --stdio`), and a
  remote's `global.progress = true` made rclone print progress onto that channel. Every
  restic run against the remote then failed within a second with “rclone stdio connection
  already closed”. Command-line flags can't override a remote's `global.*` options, so the
  agent now adds `global.progress=false,global.interactive=false` to the remote's
  connection string it hands to restic; this also covers a local rclone.conf next to
  agent.toml. Error texts still show the repository as configured.
- **“rclone stdio connection already closed” now explains itself:** the job error points
  at the remote's rclone.conf section and options like `global.progress` as the usual
  cause. Uploading a central rclone.conf with `global.progress` or `global.interactive`
  switched on shows a note that agents up to 1.0.1 fail on such a remote.
- **Prune on targets with one connection:** restic refuses `prune` with fewer than two
  backend connections, so maintenance on a target set to `connections = 1` always failed.
  Prune now uses at least two.

## [1.0.1] - 2026-12-07

### Summary
Two fixes in the web UI: pairing a node on the dashboard no longer loses the code while it
is being typed, and a restore goes to the custom destination typed into the form. Only the
server changed, so it is enough to update the machines that run a server; agents of 0.9.0
and 1.0.0 keep working with a 1.0.1 server.

### Fixed
- **Dashboard: the pairing code is kept while it is being typed:** pairing a node under
  “Awaiting approval” could silently do nothing. The dashboard refreshes every 10 s and wiped
  a pairing code being typed, and the empty field then blocked “Pair” without a visible
  error. The refresh now waits while a text field on the dashboard has focus or holds text.
- **Restore: a typed custom destination is no longer dropped:** a custom destination typed
  into the restore form was ignored, and the files restored to a new folder in the agent's
  restore directory instead, unless the “custom destination” option was selected as well. A
  typed path now always counts, typing selects the option, and choosing the default empties
  the field.

## [1.0.0] - 2026-12-06

### Summary
A server is now one command away, on Linux and on macOS: `sudo skytender server setup`
creates the fleet (or imports a fleet bundle as a standby or to take over), hands the data
directory to the server's own system user and starts the service at every boot. On a Mac the
server runs as the new system user `_skytender`, the installer can set up a server or standby
through dialogs, and a separate uninstaller package removes the agent, the server or both.
Passphrases and passwords are no longer shown while typing, Skytender has a logo of its own,
and the plan form shows what the selected source and target stand for. The agent didn't
change, so agents of 0.9.0 keep working with a 1.0.0 server and it is enough to update the
machines that run a server.

### Added
- **macOS uninstaller package:** `build-pkg.sh` also builds `skytender-uninstall-<version>.pkg` (signed and notarized like the installer). It installs no files; its choices **Remove agent** and **Remove server** are ticked for what is on the Mac, and **Also delete configuration and data** is off and asks once more before deleting repo passwords or the fleet CA. Once neither agent nor server is left, the command goes too. `uninstall.sh` has the same modes: `--agent`, `--server` and `--purge` (without `--agent`/`--server` it removes both, as before). `github-release.sh` recognises and checks the uninstaller.
- **macOS installer: choose Agent, Server or both:** the Installation Type page lists the choices **Agent** (on by default) and **Server** (off). With Server ticked, dialogs during the installation ask whether this Mac starts a new fleet, becomes a standby (pick the fleet bundle in a file dialog, enter its passphrase and the active server's address) or takes over from the active server, then run `skytender server setup`; a new fleet's admin password is shown in a dialog and stays out of the install log. Updating a Mac that only runs the server leaves the agent off; on a Mac that already is a server the Server choice is greyed out and the server is updated anyway. `sudo installer -pkg` installs the agent as before and shows no dialogs.
- **`skytender server setup`: one command makes a machine a server:** run as root, it makes sure the server's system user exists, creates the fleet (or imports a fleet bundle with `--import`, as a standby with `--standby HOST:8444`), hands the data directory to that user and starts the service at every boot, with systemd on Linux and launchd on macOS. It replaces `sudo -u skytender skytender server init` followed by `systemctl enable --now`; those still work. Running it again on a set-up server only restarts it, and on macOS it re-enables a server that was turned off with `launchctl disable`. The bundle is read as root, so it no longer has to be copied to a place the server user can read. The fleet bundle section on the Settings page shows these commands for moving the server and for a standby.
- **Server and standby on macOS:** `server setup` creates the hidden system user `_skytender` (alias `skytender`, like Apple's `_www`/`www`) and the server's launchd job runs as that user instead of root, just as on Linux. A Mac with only the agent gets neither the user nor a server data directory. `docs/ROLLOUT.md` has a new section on running a server or standby on a Mac. A server set up by hand with an earlier package ran as root; the update creates `_skytender` and hands its data directory and log over. `uninstall.sh --purge` also removes the user.

### Changed
- **Passphrases and passwords are no longer shown while typing:** `server setup --import`, `import-bundle`, `export-bundle`, `emergency-kit`, `kit open` and `set-password` read them with the terminal's echo turned off. New ones (bundle and kit export, admin password) are asked twice, and differing entries abort. Scripts that pipe them in, or set `SKYTENDER_PASSPHRASE`, work as before; a second piped line for the confirmation is no longer needed and is ignored.
- **macOS package restarts the server on updates:** until now it only restarted the agent, so a server on a Mac kept running the old binary after an update. Now the package stops the server before replacing the binary and starts it again afterwards, if its plist is in `/Library/LaunchDaemons`; the plist there is replaced with the package's.
- **New logo:** Skytender has a mark of its own, three stacked rounded bars that form a cloud and stand for snapshots over time. It replaces the cloud icon in the sidebar, on the login and error pages, and is the web UI's favicon (browser tab and bookmarks). The SVG files and the construction rules are in `docs/branding/`.
- **macOS installer shows the logo and the next steps:** the `.pkg` opens with the Skytender mark in the Installer window, a welcome page that says what gets installed, and a closing page with the steps after a first installation (Full Disk Access, pairing code, rclone configuration for root). Installing with `sudo installer -pkg` works as before.
- **Plan form shows what source and target stand for:** under the Source dropdown the form lists the selected source's paths (and how many exclude patterns it has), under the Target dropdown the full restic repository this node gets on that target, e.g. `rclone:internxt:restic/<node ID>`. Both follow the selection as it changes.

### Fixed
- **Node page: the Plans table fits next to Events again:** with the new restic command button, the plan actions no longer fit on one line at about 1440 px next to the Events column, so the table ran past its column. The actions now wrap onto a second line when space is short, and the "Last success" and "Next" times no longer break in the middle.
- **`github-release.sh` checks the macOS package again:** since the installer got its own pages, the `.pkg` is a product archive and the command sits in a component package; the release check looked for it at the top level and would have stopped at the next release. It now checks `skytender-core.pkg` inside.

## [0.9.0] - 2026-12-06

### Summary
Targets are easier to set up and to read: the target form picks the rclone remote from a
dropdown and previews the restic repository each node gets, and the targets page shows that
repository and its maintenance schedules in plain English. The node page hands out a
ready-made `restic ls` command per plan for working with a repo by hand. Backups no longer
stay broken when a crash left restic's local cache damaged. That fix is in the agent, so
update the agents as well as the server; agents and servers of 0.8.0 and 0.9.0 keep working
together.

### Added
- **restic command per plan:** a new button (terminal icon) in the node page's plan table opens a dialog with a ready-made `restic ls` of the plan's newest snapshot (picked by its `plan:<name>` tag), with the repository URL, the agent's rclone config and the repo password, to run on the node as root. The password is masked until "Show password" is ticked; "Copy" always copies the full command. The command starts with a space so it stays out of the shell history, and it clears `RESTIC_PASSWORD_FILE` and `RESTIC_PASSWORD_COMMAND`, which restic would otherwise prefer to the password in the command (e.g. in a root shell set up for another repo). The server fetches it only on click and never caches it, and logs each time a command is handed out. If the server has no secrets from the node yet or the repo hasn't been created, the dialog says so.

### Changed
- **Target form: the rclone remote is a dropdown:** instead of typing the remote name (without colon), pick it from a list: "local (directory on the node)" first, then the remotes of the central rclone.conf with their type. A target's existing remote that is in neither list stays selectable, so saving doesn't change it. Without an uploaded rclone.conf the form points to the Targets page. For local, the base path must be an absolute directory (placeholder `/srv/backup`).
- **Target form previews the restic repository:** once name, remote and base path are filled in, the form shows the repository a node gets on this target, e.g. `rclone:internxt:backups/<node ID>`, and keeps it current while you type.
- **Targets page shows the restic repository** a node gets on each target (e.g. `rclone:internxt:backups/<node ID>`) in one column, instead of separate "rclone remote" and "Base path" columns. The remotes of the central rclone.conf are listed without a trailing colon.
- **Targets page shows maintenance schedules in plain English** ("Clean up Sundays at 05:00", "Data 5% monthly on the 1st at 07:00"), like the node page; the cron expression appears on hover. Expressions that can't be put into words are still shown as cron.

### Fixed
- **Backups no longer stay broken after a crash:** if a node crashed or lost power right after restic created the local cache of a new repo, the cache's `version` file could be left empty, and every later run of that repo failed with "unable to open cache: readVersion … invalid syntax" until someone deleted the folder by hand. The agent now removes such a cache when it starts and before each job (restic rebuilds it from the repo) and logs which folder it removed.

## [0.8.0] - 2026-12-05

### Summary
A node page that is easier to work with: "Recent runs" can be filtered by result, plan,
trigger and period, searched by run number, snapshot ID or error text, and can hide
scheduled backups that found nothing new. Events move to a column of their own without run
noise, maintenance collapses, and loading a snapshot shows what is happening. Old successful
runs and events are cleaned up after 180 days. Failed runs now show restic's real error,
and a restore into a new folder of your choice no longer leaves it owned by root. These two
fixes are in the agent, so update the agents as well as the server; agents and servers of
0.7.0 and 0.8.0 keep working together.

### Added
- **Filter and search "Recent runs":** the node page has a filter bar above the runs: All / Problems / OK, plan, maintenance task or restores (per target), trigger, period (24 hours, 7 days, 30 days) and a search for the run number (`#912`), the start of a snapshot ID, or text in the error or result. The filter stays put while the page refreshes (an open list stays open) and is part of the address, so a reload or a bookmark shows the same runs.
- **Unchanged runs can be hidden:** untick "Show unchanged" (ticked by default) to leave out scheduled backups that succeeded without finding new or changed files; the line under the table then says how many are hidden. Runs started with "Back up now" are always listed, a search always includes them, and clicking a plan name keeps the setting.
- **Problems at a glance:** if runs failed, warned or were interrupted in the last 7 days, a hint above the table says how many, and "Show them" filters for them.
- **Quicker ways in:** a click on a plan name (in "Plans" or in the runs) shows only that plan's runs, and a click on a snapshot ID opens the snapshot browser. The pager has buttons for the newest and oldest page, and 10, 25, 50 or 100 runs per page.
- **Loading indicator for snapshots:** opening a snapshot, a target's snapshot list, a folder in the snapshot browser or starting a restore shows a progress bar and, after a moment, a card with what is being loaded and a Cancel button. After 5 seconds it counts the seconds and explains that restic is reading the repository, which can take a minute on slow storage.
- **Run history clean-up:** a new "Run history" setting (default 180 days, 0 = forever) deletes older successful runs and events hourly. Failed, warning and interrupted runs and each plan's newest run are kept. Only the active server cleans up.

### Changed
- **Node page: Events in a column of their own:** on wide screens (from 1400 px) the events sit in a column to the right of plans and runs and stay in view while the page scrolls; on narrower screens they follow the content. The column is open by default and closes to a slim rail (click the heading or the arrow); while closed it stops refreshing.
- **Events never stretch the page:** the list scrolls inside its column, which ends at the bottom of the window (or of the page content, if that is shorter); under the content it is at most half the window high. It shows the newest 30 events, and "Load older" fetches the next 30, back to the start of the history (kept for "Run history" days). The 5-second refresh only adds what's new on top, so older pages and the scroll position stay.
- **Events without run noise:** run starts and ends (also listed in "Recent runs") are hidden in the events by default, so agent starts, configuration changes, wake-ups and new repos stand out. Tick "Runs" in the column heading to list them too (it starts unticked on every page load).
- **"Maintenance & Snapshots" can be collapsed** and starts closed. A badge next to the heading still shows a failing, warning or running maintenance task. The open/closed state of both sections is remembered in the browser.

### Fixed
- **A new restore destination belongs to the right user:** when a restore went to a folder of your choice that didn't exist yet, the agent (running as root) created it as root with mode 0700, so e.g. `/home/me/restore2` couldn't be opened without sudo. It is now created with the owner, group and permissions of the folder it is in (never writable for others); the hint under the field says so. The agent's own restore directory stays private (0700).
- **Failed runs show the real cause instead of a retry notice:** when restic gave up, the error in the run list and in alerts could be one of its "… returned error, retrying after …" notices, because restic's final error was dropped. Backups, checks and clean-ups now show that final error, and retry notices only appear when there is nothing else.
- **Unreadable lock files on the storage are explained:** if the storage lists a lock file it can no longer read (seen with Internxt, whose listing can keep entries whose data is gone), restic can't lock the repo and every backup and check fails with "unable to create lock in backend: <lock/…> does not exist". The error now says what happened and that `restic unlock` can't remove such a lock.

## [0.7.0] - 2026-12-04

### Summary
Schedules that read like sentences: the web UI shows cron expressions as "daily at 04:00"
or "Sundays at 05:00", explains a cron field while you type, and intervals read "every 4
days" instead of "every 4days". Clean-up on Internxt no longer fails right after snapshots
were removed. The fix is in the agent, so update the agents that back up to Internxt as
well as the server; agents and servers of 0.6.0 and 0.7.0 keep working together.

### Changed
- **Cron schedules read as plain English:** the "When" column of plans and maintenance tasks shows e.g. "daily at 04:00", "Sundays at 05:00" or "monthly on the 1st at 07:00" instead of `cron "0 4 * * *"`. The cron expression appears as a tooltip on hover. Unusual expressions are still shown as they are.
- **Cron fields explain themselves while you type:** below the cron field of a plan and the maintenance schedules of a target, the form shows what the expression means (e.g. "→ Sundays at 05:00") or why it's invalid, and "Off" for an empty maintenance field. The fixed "e.g." examples under the maintenance fields are gone.
- **Intervals read naturally:** "every 4 days", "every hour" and "2 minutes after boot/wake" instead of "every 4days", "every 1h" and "2m after boot/wake", in the web UI and in `skytender agent check`.

### Fixed
- **Clean-up on Internxt no longer fails after removing snapshots:** Internxt keeps listing deleted files for a short while, so the prune step right after forget could stop with "failed loading snapshot … does not exist". The agent now waits 45 s and runs prune again, up to two times. Cancelling the job also ends the wait.

## [0.6.0] - 2026-12-01

### Summary
A redesigned web UI. A sidebar replaces the top navigation, the dashboard opens with key
figures and shows every node's last 14 runs at a glance, and a switch in the sidebar changes
between a light and a dark theme. Deleting asks in a dialog that says what happens to the
data, results appear as toasts, and times read "12 s ago" with the exact time on hover. Only
the server changed, so it is enough to update the machine that runs the server; agents of
0.5.0 keep working with it unchanged.

### Changed
- **New web UI design:** The web UI has a sidebar for navigation and calmer tables with status dots, icons and consistent buttons. A switch at the bottom of the sidebar changes between the light and dark theme; the choice is kept in the browser, and without one the theme follows the system setting. The login and error pages are now centered cards.
- **Dashboard key figures:** Four tiles at the top of the dashboard show the nodes online, healthy plans, data uploaded in the last 24 hours and the oldest last successful backup.
- **Run history per node:** Each row in the dashboard's node table has a strip of the node's last 14 runs (green ok, amber warning, red failed, blue running). Hovering a cell shows the plan, result and time.
- **Calmer, more consistent controls:** Buttons come in four kinds (primary, secondary, ghost, danger) with icons; Edit and Delete in tables are no longer plain links. States such as "ok", "failed" or "up to date" are shown as coloured dots, counts as bordered tags.
- **Relative times:** Times read "12 s ago", "in 4 h" or "due now"; hovering shows the exact local time.
- **Confirmation dialogs and toasts:** Deleting or forgetting something asks in a dialog that says what happens to the data, instead of the browser's confirm box. Messages after an action appear as toasts in the corner; successes fade out on their own, errors stay until closed.
- **Screenshots in the README:** The README shows the dashboard, a node page, the target maintenance settings, the snapshot browser and the settings page. `docs/screenshots/render.sh` regenerates them from the templates with sample data.
- **Helpful empty states:** Empty lists (nodes, sources, plans, runs, targets, snapshots, alerts) explain what belongs there and offer the next step.
- **Clearer target maintenance settings:** Each maintenance task (clean up, structure check, data check) has a plain-language description and an example schedule, and the data-check share sits next to its schedule.

## [0.5.0] - 2026-12-01

### Summary
First release under the new name: cbackup is now Skytender, and the whole application is
in English. The packages replace an existing cbackup installation and migrate it in place,
so all pairings, plans and repo passwords are kept. Agents and server can be updated one by
one. On macOS, Full Disk Access has to be granted again afterwards. Versions
up to 0.4.0 were released as cbackup.

### Changed
- **cbackup is now Skytender:** The program, packages and services are renamed. The binary is `skytender` (e.g. `skytender agent status`), the packages are `skytender`, the services `skytender-agent`/`skytender-server` (macOS: `de.skytender.agent`/`de.skytender.server`), the server's system user is `skytender`, and environment variables start with `SKYTENDER_` instead of `CBACKUP_`. Configuration and data move to `/etc/skytender`, `/var/lib/skytender` and `/var/lib/skytender-server` (macOS: `/Library/Application Support/skytender*`, logs in `/Library/Logs/skytender`). Emergency kits and fleet bundles are now saved as `.stkit`/`.stbundle`; files with the old extensions still open. The repository has moved to [rfoerthe/skytender](https://github.com/rfoerthe/skytender).
- **Upgrading from cbackup:** The new package replaces the `cbackup` package, stops its services and moves configuration, repo passwords, the node identity and the server data to the new paths (`skytender migrate-legacy`), so all pairings stay valid. The server is started again if it was set up on that machine. Protocol identifiers (certificate names, mDNS service `_cbackup._tcp`, headers) are unchanged, so agents and servers of 0.4 and of this version keep working together and can be updated one by one. On macOS, Full Disk Access has to be granted again for `/usr/local/bin/skytender`. The old system user `cbackup` stays and can be removed with `userdel cbackup`. New snapshots are tagged `skytender` instead of `cbackup`; retention is unaffected, because it selects snapshots by their `plan:` tag.
- **English throughout:** The web UI, CLI output, log messages, alert mails, the emergency kit printout and all documentation are now in English; German is no longer supported. Dates are shown as `YYYY-MM-DD HH:MM`. The emergency kit downloads as `skytender-emergency-kit-YYYYMMDD.stkit`, and `skytender kit open --out` writes `central-rclone.conf` (previously `zentral-rclone.conf`).
- **Fleet bundle in Settings is easier to understand:** The card now explains what a Fleet bundle is (a backup of the server, so that another machine can take over without re-pairing) and how it differs from the emergency kit. Migration and standby are each listed in a table with their command and next step, and the standby command shows the real host name instead of `<this-server>`. Instead of the checkbox there are two options ("Full, with database" / "Keys only"), each stating what is preserved and what is missing.

### Fixed
- **Debian: no false "restic is missing" warning:** Installing the package no longer claims restic is missing when it is installed in `/usr/local/bin`, where the agent finds it.

## [0.4.0] - 2026-12-01

### Summary
A tidier web UI: on the Node page, error messages and events are collapsed, runs can be
paged through, and orphaned Nodes can be forgotten from the Dashboard. Only the server
needs to be updated; 0.3.x agents keep running unchanged.

### Added
- **Forget Nodes in the Dashboard:** In the "Awaiting approval" and "Other fleets" tables, every row now has a "Forget" button. Use it to remove orphaned entries, such as old test agents or agents after `cbackup agent unpair`. If the agent keeps announcing itself on the LAN, it shows up again.

### Changed
- **Tidier "Recent runs":** Error messages are collapsed by default. An arrow after "Error" or "Warning" in the Status column expands and collapses them; expanded messages stay open across automatic refreshes. 10 runs are shown at a time, and older ones are reached via "Older ›" and "‹ Newer" (previously a fixed list of the last 25).
- **Collapsible "Events":** This section on the Node page is collapsed by default and can be expanded and collapsed via the arrow in front of the heading.
- **The web UI's CSS and JavaScript** are served with a content hash in the URL (`/static/app.js?v=…`) and with an ETag. After an update the browser loads the new files immediately instead of using the old ones from its cache for up to an hour.

## [0.3.1] - 2026-11-30

### Summary
Server bug fix: the alert for an OAuth token that can't be renewed didn't stay open.
0.3.0 agents don't need to be updated.

### Fixed
- **Alert for a token that can't be renewed:** The periodic alert evaluation immediately cleared the alert "Token for rclone remote … could not be renewed"; now it stays open until renewal succeeds or a new token has been put in place.

## [0.3.0] - 2026-11-30

### Summary
kDrive and other OAuth providers with rotating refresh tokens now work with the central
`rclone.conf` on all Nodes at once. Previously, a token renewal on one Node invalidated the
token on all the others ("invalid_grant"), and every Node needed its own. Now only the server
renews the token and distributes the valid access token. Both server and agents need to be
updated; rclone must be installed on the server.

### Added
- **Centrally renewed OAuth tokens:** From the uploaded `rclone.conf`, the server takes over every token that has a refresh token and an expiry time (e.g. kDrive), keeps it in the vault, and renews it itself with rclone 45 minutes before it expires. The Nodes receive the `rclone.conf` without these tokens and, after each renewal, the new access token without the refresh token (`PUT /v1/rclone/tokens`). The agent writes it into its copy; a running rclone re-reads it from there as soon as its own token expires – even in the middle of a long upload.
- **Put a new token in place:** Under Targets → rclone configuration you can paste the output of `rclone authorize "kdrive"`, for example after an "invalid_grant". For each token, the page shows until when it is valid, when it was last renewed, and whether the Nodes have it.
- **Alert** (mail) when a token can't be renewed, with instructions.
- **Emergency kit:** now also contains the central `rclone.conf` with the current tokens; `cbackup kit open --out` writes it as `zentral-rclone.conf`.

### Changed
- Uploading the same `rclone.conf` again doesn't bring back a token that was invalidated long ago: a token that the server renews successfully is kept as long as the uploaded one isn't newer.
- Existing installations: On first start, the server takes over the tokens from the `rclone.conf` that was already uploaded. If a token has already been invalidated, it reports that; in that case, put a new one in place (see above).
- If the central token expires on a Node that has no contact with the server, the job fails with a clear message instead of rclone's advice to run `rclone config reconnect`.
- With a central configuration, a Node's emergency kit contains the server's version of it instead of the file with the short-lived tokens (otherwise the server would fetch the secrets again every 75 minutes).

## [0.2.1] - 2026-11-30

### Summary
Bug fix for the update from 0.1.x: agents that had discarded the central `rclone.conf` before
the update now get it delivered again by the server. Only the server is affected; 0.2.0
agents don't need to be updated.

### Fixed
- **rclone.conf after an agent update:** If a 0.1.x agent had already accepted the configuration including the central `rclone.conf` (discarding the `rclone.conf` in the process), it didn't get it delivered again after updating to 0.2.0 – the web UI showed "Agent too old". For agents from 0.2.0 on, the server now also compares the checksum of the `rclone.conf` and pushes again if it differs; "Agent too old" is now based on the agent version that is reported.

## [0.2.0] - 2026-11-30

### Summary
The rclone configuration can now be uploaded centrally in the web UI; the server distributes
it, encrypted, to all Nodes. There are now also packages for ARM: Debian/Ubuntu arm64 and
Arch Linux ARM. All packages can be built on a Mac (Arch and Debian via Lima VMs) and, after
verification, published as a GitHub release with `./github-release.sh`. On top of that come
clearer messages when the rclone configuration or macOS access permissions are missing.

### Added
- **Central rclone configuration:** The `rclone.conf` can be uploaded in the web UI under "Targets" (choose a file or paste its contents) and viewed; tokens and passwords are hidden, with plain text on click. The server validates the file (sections, `type`, no password-encrypted configuration), stores it encrypted in the vault, and distributes it to all Nodes along with the managed configuration. For each remote, the page shows the Targets that use it, any Targets whose remote is missing, and for each Node whether the current version has arrived.
- Agent: An rclone.conf distributed by the server is stored as `<state_dir>/rclone.conf` (0600) and takes precedence over a local one. The agent only overwrites it when a new version is uploaded, so OAuth tokens renewed by rclone are preserved. If the server removes the central configuration, the agent deletes its copy and goes back to using the local one.
- **Packages for ARM:** Debian/Ubuntu arm64 (`.deb` with a static musl binary) and Arch Linux ARM (aarch64).
- Arch package: `packaging/arch/build-lima.sh` builds packages for x86_64 and aarch64 on the Mac in a Lima VM running Arch Linux ARM, each with a `.sha256`. aarch64 is built natively, including tests, and x86_64 is cross-compiled with `cargo-zigbuild`; to do this, the PKGBUILD cross-compiles whenever `CARCH` differs from the host architecture. `build.sh` forces `.pkg.tar.zst`, because Arch Linux ARM would otherwise produce `.pkg.tar.xz`.
- Debian package: `packaging/debian/build-lima.sh` builds the `.deb` for amd64 and arm64 in a Lima VM running Debian, each with a `.sha256`, and checks them with `dpkg-deb`. The `.deb` now carries a Debian revision (e.g. `0.2.0-1`, file name `cbackup_0.2.0-1_amd64.deb`), configurable with `CBACKUP_DEB_REVISION`; this way `dpkg` treats it as an update replacing a package without a revision. `build-static.sh` now only uses `musl-gcc` for the host architecture; for a foreign one it falls back to `cargo-zigbuild`.
- `./build-all.sh` builds all packages on the Mac in a single run: macOS via `build-pkg.sh`, Arch via the Lima VM, Debian directly with `build-local.sh`, after a `cargo clean`. A failing part doesn't hold up the others, and at the end there's a summary and a check of all `.sha256` files.
- `./github-release.sh` publishes packages from `dist/` as a GitHub release: selection by version and package, verification of checksums, signature, notarization and package metadata, a tag from the verified commit, and a draft that is only published after a SHA-256 comparison with GitHub.

### Changed
- Debian package: The `.deb` can now also be built on macOS. There, `build-static.sh` compiles the static Linux binary with `cargo-zigbuild` (on Linux it still uses `musl-gcc`); `build-local.sh` gets by without GNU `install` and without `ar`, and doesn't pack any macOS metadata. On macOS, `build-static.sh` builds for `x86_64` if no architecture is given; `build-local.sh` without arguments builds both architectures (amd64 and arm64) including the binary; if a binary is passed in, it checks that the architecture matches. It places a `.sha256` next to the package, and so does `build-pkg.sh` for macOS (after stapling the notarization ticket).
- macOS package: The build script now also signs the `.pkg` with a "Developer ID Installer" identity, notarizes it and staples the ticket. This lets Gatekeeper install a downloaded package with a double-click. The `.pkg` in release 0.1.0 was already built this way.
- macOS package: The installer points out when root has no rclone configuration. The agent runs as root and can't see the user's `rclone.conf`.
- Target form: An rclone remote with a path or an `rclone:` prefix (e.g. `rclone:pcloud:backups`) is rejected. A hint explains where the repo ends up (`<remote>:<base path>/<node ID>`).
- Packaging: `packaging/linux/` is now called `packaging/debian/`. The systemd units as well as the sysusers and tmpfiles files shared by the Debian and Arch packages live in `packaging/systemd/`.

### Fixed
- Debian package: Installation failed on Debian 13 without systemd (e.g. in a container), because `adduser` is no longer part of the base system there. In that case `postinst` creates the `cbackup` user with `useradd`.
- Agent: If a Target's remote is missing from the rclone configuration, the job now fails up front with an understandable message instead of rclone's error text. For an initial backup, no repo password is generated in that case. `:backend` Targets such as `:local` are exempt.
- Agent: `cbackup agent reload` now re-detects the rclone remotes immediately; previously the server could take up to 5 minutes to notice a newly placed `rclone.conf`.
- Agent: The warning "File(s) not readable" lists each path only once. On macOS, for "operation not permitted", it includes a hint about Full Disk Access.

## [0.1.0] - 2026-11-29

### Summary
First release: agents on macOS and Linux back up selected directories with restic via
rclone to pCloud, Internxt and kDrive, and they do so on their own, even without a server. A
management server with a web UI finds the agents on the LAN, pairs them via a code, schedules
and monitors the backups, prunes the repos and restores files. It can be moved to another
machine and run twice as a standby, without any agent having to be paired again. An
emergency kit keeps all repo passwords encrypted and at hand. Packages are available for
Debian/Ubuntu, Arch and macOS. Still open: a sleep test on a real MacBook, and restoring to
a different Node through the UI.

### Added
- **Agent:** its own scheduler with two kinds of schedules.
  - Cron in local time; missed runs are caught up **once** after power-on.
  - Opportunistic ("at least every 24 h, within the window 08:00–23:00") for laptops.

  Failed runs are retried after 30 minutes (for cron at most three times per scheduled run), aborted runs always.
- Laptop conditions per Plan:
  - AC power only, minimum battery level, delay after boot or wake
  - sleep is detected from the jump between wall clock and monotonic clock
  - while a backup runs on AC power, the agent keeps the Mac awake (`caffeinate`)
- restic runner with JSON parsing: progress, Snapshot, amount of data uploaded, throughput in Mbit/s, cloud provider retries, unreadable files.
  - Exit codes are mapped unambiguously: success, warning, error, aborted ("Initial backup will resume").
  - Repos are created on the first run, including a random password (file mode 0600; an existing repo is never overwritten).
  - The agent cleans up stale locks.
- Bandwidth rules per Plan and time of day, default excludes per operating system; the state and secrets directories are never backed up.
- Local state in SQLite (job history, Plan state, event buffer) and a control socket for the command line: `status`, `run-now`, `jobs`, `events`, `reload`.
- **Server with web UI** (axum, askama, htmx, embedded in the binary):
  - Overview with alerts and running backups
  - Node pages with Plans, history and events
  - Forms for Targets, Sources and Plans, validated with the agent's own logic
  - SMTP settings with a test mail
  - Admin login (argon2)
- **Discovery and pairing:** Agents announce themselves via mDNS (IPv4 only, on LAN interfaces). Pairing uses an 8-digit code via SPAKE2, bound to both TLS certificates. After that, agent and server talk only over mTLS with certificates from their own fleet CA; the role is checked during the TLS handshake.
- **Central configuration:**
  - The server distributes Targets, Sources and Plans with a revision and epoch.
  - Agents reject configuration from an older epoch.
  - The server adopts existing local Plans when pairing.
- **Email alerts:** backup failed or overdue, check failed, rclone remote missing, Node unreachable, active server down, certificate expiring, restic too old. Alerts close themselves and report that.
- **Maintenance per repo** with schedules set on the Target; only starts after the first backup and respects the laptop conditions:
  - Prune: `forget` per Plan with its retention, then `prune`
  - Check: `check`
  - Data check: `check --read-data-subset`
- **Restore:**
  - Snapshot list and directory browser in the web UI
  - Selection of files and folders
  - Destination: new folder (overwrites nothing), a directory of your choice, or the original location; four overwrite modes
  - On the command line: `snapshots`, `ls`, `restore`
- **Fleet bundle** (CA, vault key and database, encrypted with argon2id and ChaCha20-Poly1305):
  - Migration to another machine (epoch + 1)
  - Setting up a standby
  - Rebuild from the CA alone: the server takes over the configuration from the agents.
- **Standby:**
  - replicates the database over its own mTLS interface (port 8444)
  - polls the agents read-only and reports an outage of the active server
  - becomes active through promotion; a returning old server demotes itself
- **Emergency kit:** The server collects repo passwords and rclone configurations in encrypted form and exports them password-protected. `cbackup kit open` displays them even without a server, along with instructions for plain restic.
- **Mail from the agent:** If an agent can't reach a server with the current epoch for a longer period and a Plan keeps failing, it reports in by email itself.
- **Certificate renewal:** The server renews agent and server certificates 60 days before they expire and the web certificate 30 days before, in each case without a restart.
- **Packages:**
  - Debian/Ubuntu (`.deb` with a static musl binary)
  - Arch/EndeavourOS (PKGBUILD)
  - macOS (`.pkg` with a universal binary, optionally signed with a Developer ID and notarized)

  The packages set up the agent and start it. The server runs under its own system user `cbackup`.
- Rollout guide for Linux servers, VMs and MacBooks, with a staggered initial backup for large laptops ([docs/ROLLOUT.md](docs/ROLLOUT.md)).

[Unreleased]: https://github.com/rfoerthe/skytender/compare/v2.0.2...HEAD
[2.0.2]: https://github.com/rfoerthe/skytender/compare/v2.0.1...v2.0.2
[2.0.1]: https://github.com/rfoerthe/skytender/compare/v2.0.0...v2.0.1
[2.0.0]: https://github.com/rfoerthe/skytender/compare/v1.6.0...v2.0.0
[1.6.0]: https://github.com/rfoerthe/skytender/compare/v1.5.1...v1.6.0
[1.5.1]: https://github.com/rfoerthe/skytender/compare/v1.5.0...v1.5.1
[1.5.0]: https://github.com/rfoerthe/skytender/compare/v1.4.0...v1.5.0
[1.4.0]: https://github.com/rfoerthe/skytender/compare/v1.3.0...v1.4.0
[1.3.0]: https://github.com/rfoerthe/skytender/compare/v1.2.0...v1.3.0
[1.2.0]: https://github.com/rfoerthe/skytender/compare/v1.1.0...v1.2.0
[1.1.0]: https://github.com/rfoerthe/skytender/compare/v1.0.1...v1.1.0
[1.0.1]: https://github.com/rfoerthe/skytender/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/rfoerthe/skytender/compare/v0.9.0...v1.0.0
[0.9.0]: https://github.com/rfoerthe/skytender/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/rfoerthe/skytender/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/rfoerthe/skytender/compare/v0.6.0...v0.7.0
[0.6.0]: https://github.com/rfoerthe/skytender/compare/v0.5.0...v0.6.0
[0.5.0]: https://github.com/rfoerthe/skytender/releases/tag/v0.5.0
