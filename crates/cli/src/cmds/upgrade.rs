//! `kiwano upgrade`: check for a newer server bundle, and install it.
//!
//! The desktop app has an updater; a headless host does not, and until now its
//! only way forward was `curl … | sh` — a script that has to be fetched before
//! it can be asked anything. This is that same operation, compiled into the
//! client already on the box, so a server can be kept current from a crontab.
//!
//! What it does, in the order the trust story requires:
//!
//! 1. read the release record over HTTPS and compare its version to this
//!    binary's;
//! 2. download the bundle for this platform and hold it to the digest the
//!    release declares — nothing touches the disk until it matches, and a
//!    release that declares no digest at all is refused rather than trusted;
//! 3. replace `kiwano` and `kiwanod` beside the running client, each by an
//!    atomic rename, so an interrupted upgrade leaves the old pair working.
//!
//! It never restarts the daemon. Whether the gateway runs under systemd, as a
//! user service, or as a hand-started process is a fact only this machine
//! knows, and a restart done wrong here is exactly the `Restart=on-failure`
//! fight `INSTALL.md` warns about — so the command names the right one and
//! leaves running it to the operator.

use std::path::PathBuf;

use crate::cli::UpgradeArgs;
use crate::{CliError, Ctx};
use kiwano_core::upgrade::{self, Release, Version};

pub fn upgrade(args: &UpgradeArgs, ctx: &mut Ctx) -> Result<(), CliError> {
    let pinned = args
        .version
        .as_deref()
        .map(|v| {
            upgrade::parse_version(v).ok_or_else(|| {
                CliError::usage(format!(
                    "{v} is not a version (want e.g. 0.4.20 or v0.4.20)"
                ))
            })
        })
        .transpose()?;

    let triple = upgrade::host_triple().ok_or_else(|| {
        CliError::usage(format!(
            "no server bundle is published for this platform ({}, {}); install the desktop \
             app, which updates the gateway it bundles",
            std::env::consts::OS,
            std::env::consts::ARCH
        ))
    })?;

    let client = upgrade::http_client().map_err(CliError::runtime)?;
    let url = upgrade::release_url(args.version.as_deref());
    let release = kiwano_core::block_on(upgrade::fetch_release(&client, &url, triple))
        .map_err(CliError::runtime)?;

    let current = self_version();
    // A pinned version is installed even when it is not newer: that is how a
    // bad release is rolled back. Everything else is installed only when the
    // release is actually ahead of this binary.
    let ahead = release.version > current;

    if args.check {
        emit(
            ctx,
            &Checkup {
                current: &current,
                release: &release,
                triple,
            },
        );
        return Ok(());
    }
    if !ahead && pinned.is_none() {
        ctx.out.line(format!(
            "already at the newest release (v{})",
            release.version
        ));
        return Ok(());
    }
    if args.dry_run {
        emit(
            ctx,
            &Checkup {
                current: &current,
                release: &release,
                triple,
            },
        );
        ctx.out.note("dry run: nothing was downloaded or installed");
        return Ok(());
    }

    let declared = release.sha256.as_deref().ok_or_else(|| {
        CliError::runtime(format!(
            "release {} declares no sha256 for {} — refusing to install a download whose \
             digest the release does not state",
            release.tag, release.asset_name
        ))
    })?;

    ctx.out.note(format!(
        "downloading {} ({})",
        release.asset_name,
        human(release.size)
    ));
    // Fetch the bundle: the release's own asset when a version was pinned, the
    // mirror otherwise. Which host served it is reported, not trusted — the
    // digest check below is the release's word for the bytes, whichever host
    // they arrived from.
    let (bytes, source) = kiwano_core::block_on(upgrade::download_bundle(
        &client,
        &release,
        triple,
        pinned.is_some(),
    ))
    .map_err(CliError::runtime)?;
    let verified = upgrade::verify(bytes, declared).map_err(CliError::runtime)?;

    let written =
        upgrade::install(&verified.bytes, &install_targets()?).map_err(CliError::runtime)?;

    if release.version < current {
        ctx.out.note(format!(
            "installed {} over v{current} — this is a downgrade",
            release.tag
        ));
    }

    let restart = upgrade::restart_command(&ctx.home);
    let payload = serde_json::json!({
        "from": current.to_string(),
        "to": release.version.to_string(),
        "tag": release.tag,
        "source": source.describe(),
        "sha256": verified.sha256,
        "installed": written.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        "restart": restart,
    });
    let mut text = format!(
        "installed {} ({})\n{}",
        release.tag,
        human(release.size),
        written
            .iter()
            .map(|p| format!("  {}", p.display()))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    // A daemon started by the updater itself (the GUI's spawn path) is not
    // affected by this command at all; the line only pretends to know where the
    // gateway lives, so it says what to run and not that a restart happened.
    text.push_str(&format!(
        "\n\nthe running gateway is still the old build — restart it to pick this up:\n  {restart}"
    ));
    ctx.out.emit(&payload, || text);
    Ok(())
}

/// What `--check` and `--dry-run` print: the answer to "is there something
/// newer", with the evidence a sysadmin wants before believing it.
struct Checkup<'a> {
    current: &'a Version,
    release: &'a Release,
    triple: &'a str,
}

/// Whether the release is something to install, in one word — the same verdict
/// the human line states, so a `--json` consumer does not have to compare
/// versions itself.
fn verdict(current: &Version, release: &Release) -> &'static str {
    if release.version > *current {
        "newer"
    } else if release.version < *current {
        "older"
    } else {
        "same"
    }
}

fn emit(ctx: &mut Ctx, check: &Checkup) {
    let release = check.release;
    let verdict = verdict(check.current, release);
    let value = serde_json::json!({
        "current": check.current.to_string(),
        "newest": release.version.to_string(),
        "tag": release.tag,
        "verdict": verdict,
        "prerelease": release.prerelease,
        "platform": check.triple,
        "asset": release.asset_name,
        "size": release.size,
        "sha256": release.sha256,
    });
    // The tag usually *is* `v<version>`; showing both would read as two facts.
    let tagged = if release.tag == format!("v{}", release.version) {
        String::new()
    } else {
        format!(" ({})", release.tag)
    };
    let text = format!(
        "current   v{}\n\
         newest    v{}{tagged}\n\
         platform  {}\n\
         bundle    {} ({})\n\
         sha256    {}\n\
         {}",
        check.current,
        release.version,
        check.triple,
        release.asset_name,
        human(release.size),
        release
            .sha256
            .as_deref()
            .unwrap_or("(not stated by the release — `kiwano upgrade` would refuse it)"),
        match verdict {
            "newer" => "an update is available".to_string(),
            "same" => "up to date".to_string(),
            _ => format!(
                "the newest published release is older than this build (v{})",
                check.current
            ),
        }
    );
    ctx.out.emit(&value, || text);
}

/// Where the two binaries go: beside the running client, which is where
/// `install.sh` put it and where `kiwanod` already sits.
///
/// Both halves are replaced together on purpose — a client and a daemon that
/// disagree about the database schema is the failure `startup_action` exists to
/// paper over, and an upgrade is the one moment it can be avoided instead.
fn install_targets() -> Result<Vec<(&'static str, PathBuf)>, CliError> {
    let exe = std::env::current_exe()
        .map_err(|e| CliError::runtime(format!("cannot find the running kiwano binary: {e}")))?;
    // Canonical, because a symlink on `$PATH` must not make the upgrade replace
    // the symlink with a regular file and leave the real binary on the old
    // version.
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    let dir = exe.parent().ok_or_else(|| {
        CliError::runtime(format!(
            "{} is not inside a directory, so there is nowhere to install beside it",
            exe.display()
        ))
    })?;
    Ok(vec![
        ("kiwano", exe.clone()),
        ("kiwanod", dir.join(daemon_name())),
    ])
}

fn daemon_name() -> &'static str {
    if cfg!(windows) {
        "kiwanod.exe"
    } else {
        "kiwanod"
    }
}

fn self_version() -> Version {
    upgrade::parse_version(env!("CARGO_PKG_VERSION")).expect("this crate's own version parses")
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}
