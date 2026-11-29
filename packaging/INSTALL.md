# Running Kiwano on a server

This bundle contains the two pieces a headless host needs, and nothing else:

| File | What it is |
| --- | --- |
| `kiwanod` | The daemon: the local router the agents actually talk to |
| `kiwano` | The command-line client that configures and inspects it |
| `kiwanod.service` | A systemd unit, for a machine-wide install |
| `INSTALL.md` | This file |

There is no GUI here. The desktop app is a separate download.

## What it needs

glibc 2.35 or newer — Ubuntu 22.04+, Debian 12+, Fedora 36+, RHEL/Rocky 10+.
The bundles are built on Ubuntu 22.04, and a GNU binary runs on its build
glibc or newer, never older; the installer checks this before it downloads
anything, and names the way out for the distribution it detects.

Systems below the floor build the two binaries from source:

```sh
cargo build --release -p kiwano -p kiwanod
```

They land in `target/release/` — put them on your PATH and the rest of this
document applies unchanged. Which systems are below it, and what that means:

- **Ubuntu 20.04, Debian 11** (glibc 2.31): source build works; the desktop
  app does not exist for these — no webkit2gtk 4.1 to link against.
- **RHEL 9 family — RHEL, Rocky, AlmaLinux, Oracle Linux** (glibc 2.34): one
  point under the floor; source build works. The desktop app does not run
  here either: this family ships webkit2gtk 4.0 only.
- **Amazon Linux** (AL2023 = 2.34): same shape as RHEL 9 — CLI by source
  build; no desktop app (Amazon's repos carry no webkit2gtk 4.1).
- **Alpine** (musl): the glibc-linked binaries cannot run at all, and the
  source build needs a glibc-shaped toolchain — not supported.

## The quick way

```sh
curl -fsSL https://hub.kiwano.cc/install.sh | sh
```

That downloads the bundle, checks it against a digest published for this
release, installs both binaries to `~/.local/bin`, and starts the gateway as a
**service for the current user**. No root. If you would rather read it first —
which is reasonable for anything you pipe into a shell — it is a plain script:
fetch it, read it, then run it.

On macOS it installs the binaries and tells you to start the gateway by hand;
there is no systemd to register with, and most macOS users want the desktop app
anyway.

The rest of this file is the same install done by hand, plus the two decisions
the script makes for you.

## 1. Verify the download

Do this before unpacking. The tarball is what is signed and attested, not the
binaries inside it:

```sh
gh attestation verify kiwano-<target>.tar.gz --repo lightconsen/kiwano

# Or compare against the digest published on the GitHub release.
sha256sum -c --ignore-missing SHA256SUMS
```

## 2. Install the binaries

```sh
tar xzf kiwano-<target>.tar.gz -C /tmp/kiwano
install -m 0755 /tmp/kiwano/kiwano         ~/.local/bin/
install -m 0755 /tmp/kiwano/kiwanod ~/.local/bin/
```

## 3. Run the gateway as your own user

This is the default, and it is not merely the convenient choice — see
[Who runs what](#who-runs-what) below.

```sh
mkdir -p ~/.config/systemd/user
cat > ~/.config/systemd/user/kiwanod.service <<'EOF'
[Unit]
Description=Kiwano gateway (local AI model router)
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
Environment=KIWANO_DB_PATH=%h/.kiwano/kiwano.db
Environment=KIWANO_DATA_PORT=8317
ExecStart=%h/.local/bin/kiwanod
KillSignal=SIGTERM
TimeoutStopSec=15
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
EOF

systemctl --user daemon-reload
systemctl --user enable --now kiwanod
sudo loginctl enable-linger "$USER"      # else it stops when you log out
```

Check it came up:

```sh
systemctl --user status kiwanod
kiwano status
```

`KillSignal=SIGTERM` with `TimeoutStopSec=15` is deliberate: the gateway
checkpoints its SQLite write-ahead log and removes its socket on the way out,
and a process the OS kills outright does neither.

## 4. Configure it

```sh
kiwano catalog list --search deepseek
kiwano providers add --name deepseek --endpoint https://api.deepseek.com/anthropic \
    --key sk-… --protocol anthropic --bind claude
kiwano agents takeover claude
```

`agents takeover` is the one that matters: it rewrites the agent's own config to
point at the gateway and mints the placeholder key the gateway will accept.
Without that key the gateway refuses the agent — it only routes keys it issued
itself — so an agent pointed at the port by hand gets a 401 and nothing else.

## Who runs what

There are two accounts in play, and getting them the same is the whole trick:

- the account the **gateway** runs as, which owns `~/.kiwano/kiwano.db` (0600,
  and it holds every upstream key in the clear);
- the account the **agent** runs as, which owns the agent's config file.

`agents takeover` does both halves of the job: it reads the gateway's database
for the placeholder key, and it writes the agent's config under `$HOME`. So it
has to be able to do both — which means running as the account that owns the
agent config, with the gateway running as that same account.

Run the gateway as yourself (as above) and this is automatic: one user, one
`$HOME`, one database. That is why it is the default.

The alternative — a dedicated `kiwano` system user with the database in
`/var/lib/kiwano` — is tidier systemd hygiene and is described below. It also
splits the two accounts, and then `kiwano agents takeover` run as *you* cannot
read the database, while running it as *the service user* writes a root-owned or
`kiwano`-owned file into your `$HOME` that your agent can no longer write. Use
it when the agent also runs as that service user, or when agents are configured
some other way.

## Machine-wide install instead

```sh
curl -fsSL https://hub.kiwano.cc/install.sh | sudo sh -s -- --system
```

or by hand:

```sh
sudo useradd --system --home-dir /var/lib/kiwano --create-home \
    --shell /usr/sbin/nologin kiwano
sudo install -m 0755 /tmp/kiwano/kiwanod /usr/local/bin/
sudo install -m 0644 /tmp/kiwano/kiwanod.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable --now kiwanod
```

The unit sets `KIWANO_DB_PATH=/var/lib/kiwano/kiwano.db` and
`StateDirectory=kiwano` explicitly. Without the first, a service with no `HOME`
resolves its database relative to `WorkingDirectory`, which is not the file the
CLI on the same host would read. It also hardens more than the minimum:
`NoNewPrivileges`, `ProtectSystem=strict`, `ProtectHome=read-only` — the gateway
reads agent configs nowhere, so it has no business in anyone's home.

Administer it as the service user:

```sh
sudo -u kiwano kiwano --db /var/lib/kiwano/kiwano.db status
```

…and read [Who runs what](#who-runs-what) before running `agents takeover`.

## Do not use `kiwano gateway restart` here

The CLI can start and stop a gateway (`kiwano gateway start|stop|restart`),
which is useful on a development machine and in a container with no init. Under
systemd it is the wrong tool: stopping the daemon out from under the unit makes
systemd restart it per `Restart=on-failure`, so the two fight.

Use `systemctl --user restart kiwanod` (or the system equivalent) on this
host.

## Updating

`kiwano upgrade` is the same operation as the installer, run from the client
already on the box:

```sh
kiwano upgrade --check      # is there anything newer? installs nothing
kiwano upgrade              # install this platform's bundle
kiwano upgrade --version v0.4.19   # roll back to a particular release
```

It reads the release record, downloads the bundle (from the mirror
`install.sh` uses, with GitHub as the fallback), checks it against the digest the
release declares, and replaces `kiwano` and `kiwanod` beside itself — each by an
atomic rename, so an interrupted upgrade keeps the old pair working. It refuses a
release that declares no digest, a download that does not match it, and a bundle
missing either binary.

**Then restart the gateway.** `kiwano upgrade` does not: the unit, or the way
the daemon was started, is this machine's business, and it prints the command
that applies — `systemctl --user restart kiwanod` here, `sudo systemctl restart
kiwanod` for a machine-wide install. Until that runs, the binaries on disk are
new and the daemon answering `status` is still the old build (`kiwano status`
prints the daemon's own version on its first line, so the two can be compared).

To be clear about what changed and what did not: the **binary replacement** is
now one command, the **service restart** is still the unit manager's, not the
command's. That split is deliberate — a command that restarted the service would
have to guess which manager owns it, and guessing wrong is the fight with
`Restart=on-failure` described above.

Re-running the installer still works, and does the same thing plus a service
restart at the end:

```sh
curl -fsSL https://hub.kiwano.cc/install.sh | sh
```

Note that `install.sh` ends with `systemctl --user enable --now kiwanod`, which
does nothing when the unit is already running — the binaries are new, the
process is old. Follow it with `systemctl --user restart kiwanod` as well.

The database is migrated in place on first start. The daemon runs every
migration before it begins serving, so a failed migration fails the start rather
than half-serving.

### If you installed before the rename

The daemon used to be called `kiwano-gateway`; it is `kiwanod` now, and the
systemd unit is `kiwanod.service`. `install.sh` handles the transition: it finds
the old unit and the old binary, stops the old service, and removes both before
starting the new one — and says so when it does, because two units both want
port 8317 and leaving the old one running would be a race at every boot.

If you install **by hand** rather than through the script, do that part
yourself:

```sh
systemctl --user disable --now kiwano-gateway   # or: sudo systemctl … for --system
rm ~/.config/systemd/user/kiwano-gateway.service
rm ~/.local/bin/kiwano-gateway
```

**What did not change:** the provider entry Kiwano writes into an agent's config
is still named `kiwano-gateway`. That string lives in files on your disk under
`$HOME` — for opencode, openclaw, hermes and pi — and both the restore path and
the daemon match on it. Renaming it would have left those entries behind,
unfindable, with the agent still pointed at the gateway. It is an identifier,
not a filename, and it stays.
