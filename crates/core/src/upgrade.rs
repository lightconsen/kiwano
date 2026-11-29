//! `kiwano upgrade`: finding the newest release, and putting it on disk.
//!
//! The desktop app updates itself through Tauri's updater, which replaces the
//! app and the `kiwanod` bundled inside it. A headless host has neither half:
//! what it has is `install.sh`, whose whole job is this one operation — and a
//! script that has to be downloaded before it can be asked whether anything
//! newer exists. This is the same operation, compiled into the client that is
//! already installed, so a server can be kept current from a crontab line
//! without fetching anything from GitHub first.
//!
//! The trust story is `install.sh`'s, kept deliberately:
//!
//! - **The digest comes from the release record.** The tarball's expected
//!   sha256 is read from the same HTTPS document that names the download, so a
//!   tampered download cannot pass for a published build, and `SHA256SUMS` is
//!   only consulted when the record itself carries no per-asset digest.
//! - **Nothing on disk changes until everything is verified.** The bytes must
//!   match that digest, and the bundle must carry both binaries, before either
//!   one is replaced.
//! - **The replacement is a rename.** Each binary is written under a temporary
//!   name in its destination directory and then renamed over the old one, so an
//!   interrupted upgrade leaves the previous binary in place rather than a
//!   truncated one. A rename over a running executable is atomic and harmless
//!   on unix — the running process keeps its own inode.

use std::path::{Path, PathBuf};
use std::time::Duration;

use sha2::{Digest, Sha256};

/// Where releases are described. `…/releases/latest` is the newest published
/// one; `…/releases/tags/<tag>` a particular one.
pub const RELEASE_API: &str = "https://api.github.com/repos/lightconsen/kiwano/releases";

/// The binaries a server bundle carries, in the order they are reported.
const BUNDLE_BINARIES: [&str; 2] = ["kiwano", "kiwanod"];

/// The ceiling on a download we are willing to hold in memory. The bundles are
/// around 10 MiB; anything far past that is not one of ours.
const MAX_DOWNLOAD_BYTES: usize = 64 * 1024 * 1024;

/// The triple this build came from — one of the five the release publishes.
///
/// `None` on a platform with no server bundle. Windows is deliberately among
/// them: its installer updates the app and the daemon together, and a standalone
/// CLI there is an artefact of a tarball rather than a supported layout.
pub fn host_triple() -> Option<&'static str> {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("aarch64-apple-darwin")
    } else if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        Some("x86_64-apple-darwin")
    } else if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        Some("aarch64-unknown-linux-gnu")
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some("x86_64-unknown-linux-gnu")
    } else {
        None
    }
}

/// The bundle's file name for a triple: what the release carries and what the
/// mirror serves under a version-free name.
pub fn bundle_name(triple: &str) -> String {
    format!("kiwano-{triple}.tar.gz")
}

/// The mirror's copy of the newest bundle — `install.sh`'s download source.
///
/// Only ever the *newest* release: the mirror strips versions from its object
/// names, so asking it for a pinned older tag would quietly fetch the newest
/// bytes. A downgrade therefore comes from the release itself, never from here.
pub fn mirror_url(triple: &str) -> String {
    format!("https://hub.kiwano.cc/releases/{}", bundle_name(triple))
}

// ── versions ────────────────────────────────────────────────────────────────

/// A release number as the tags spell it: `v0.4.20`, `0.1.9-rc.1`.
///
/// Deliberately not the `semver` crate: the only question asked of it is
/// "is this newer than that", the numbers are three plain integers, and a
/// dependency that exists to answer one comparison is a dependency to keep in
/// step with for nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    parts: [u64; 3],
    /// Present when the tag carried a `-suffix`. Any prerelease sorts *before*
    /// the release it leads to — `0.1.9-rc.1 < 0.1.9` — which is what makes
    /// `--check` say "up to date" on a machine running the release while the
    /// newest tag is a rehearsal.
    pre: Option<String>,
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.parts
            .cmp(&other.parts)
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(_), None) => std::cmp::Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.parts[0], self.parts[1], self.parts[2])?;
        if let Some(pre) = &self.pre {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

/// Parse a tag or a `--version` string. `None` for anything that is not at
/// least `major.minor`.
pub fn parse_version(text: &str) -> Option<Version> {
    let text = text.trim();
    let text = text
        .strip_prefix('v')
        .or_else(|| text.strip_prefix('V'))
        .unwrap_or(text);
    let (numbers, pre) = match text.split_once('-') {
        Some((numbers, pre)) if !pre.is_empty() => (numbers, Some(pre.to_string())),
        _ => (text, None),
    };
    let mut parts = [0u64; 3];
    let mut count = 0;
    for (i, piece) in numbers.split('.').enumerate() {
        if i >= parts.len() {
            return None;
        }
        parts[i] = piece.parse().ok()?;
        count += 1;
    }
    (count >= 2).then_some(Version { parts, pre })
}

// ── the release record ──────────────────────────────────────────────────────

/// The newest release, reduced to what an upgrade needs.
#[derive(Debug, Clone)]
pub struct Release {
    /// The tag as published (`v0.4.20`).
    pub tag: String,
    pub version: Version,
    pub prerelease: bool,
    /// The bundle for this platform: its asset name, where to fetch it, and
    /// the digest the release says it must have.
    pub asset_name: String,
    pub download_url: String,
    /// Lowercase hex. `None` when the release carries no digest anywhere —
    /// which the caller must refuse to install from.
    pub sha256: Option<String>,
    pub size: u64,
}

#[derive(Debug, serde::Deserialize)]
struct ReleaseJson {
    tag_name: String,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<AssetJson>,
}

#[derive(Debug, serde::Deserialize)]
struct AssetJson {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
    #[serde(default)]
    size: u64,
}

/// The URL to ask for a release: the newest, or a particular tag.
pub fn release_url(tag: Option<&str>) -> String {
    match tag {
        Some(tag) => format!("{RELEASE_API}/tags/{tag}"),
        None => format!("{RELEASE_API}/latest"),
    }
}

/// An HTTP client for the upgrade path.
///
/// Timeouts rather than defaults: the networks this has to work on are the ones
/// where a fetch stalls instead of failing, and a command that hangs forever is
/// worse than one that says it could not reach the release. The body limit is a
/// **read** timeout rather than a total one — a large bundle over a slow link is
/// legitimate and can easily take minutes, while a connection that goes silent
/// for half a minute is not. System proxy settings are honoured (reqwest's
/// default), which is how a machine behind a corporate or regional proxy reaches
/// GitHub at all.
pub fn http_client() -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .user_agent(concat!("kiwano-upgrade/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| format!("cannot build an HTTP client: {e}"))
}

async fn fetch_text(client: &reqwest::Client, url: &str) -> Result<String, String> {
    let resp = client
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("cannot reach {url}: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        let detail = resp.text().await.unwrap_or_default();
        let detail = detail.trim();
        return Err(if detail.is_empty() {
            format!("{url} answered {status}")
        } else {
            format!("{url} answered {status}: {}", first_chars(detail, 200))
        });
    }
    resp.text()
        .await
        .map_err(|e| format!("{url} stopped answering mid-body: {e}"))
}

fn first_chars(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// Read the release record and pick this platform's bundle out of it.
pub async fn fetch_release(
    client: &reqwest::Client,
    url: &str,
    triple: &str,
) -> Result<Release, String> {
    let body = fetch_text(client, url).await?;
    let json: ReleaseJson = serde_json::from_str(&body)
        .map_err(|e| format!("{url} answered something that is not a release record: {e}"))?;
    if json.draft {
        return Err(format!(
            "release {} is still a draft — it has not been published",
            json.tag_name
        ));
    }
    let version = parse_version(&json.tag_name)
        .ok_or_else(|| format!("release tag {:?} is not a version", json.tag_name))?;
    let asset_name = bundle_name(triple);
    let asset = json
        .assets
        .iter()
        .find(|a| a.name == asset_name)
        .ok_or_else(|| {
            format!(
                "release {} carries no {asset_name} — no server bundle is published for {triple}",
                json.tag_name
            )
        })?;

    // The per-asset digest is the release record's own word for the bytes. Only
    // when the record predates it does `SHA256SUMS` — a sibling asset of the
    // same release — get asked; either way the tarball's host is not the one
    // that declared what the tarball should be.
    let sha256 = match asset.digest.as_deref().and_then(strip_sha256_prefix) {
        Some(hex) => Some(hex.to_ascii_lowercase()),
        None => match json.assets.iter().find(|a| a.name == "SHA256SUMS") {
            Some(sums) => {
                let text = fetch_text(client, &sums.browser_download_url).await?;
                digest_for(&asset_name, &text)
            }
            None => None,
        },
    };

    Ok(Release {
        tag: json.tag_name,
        version,
        prerelease: json.prerelease,
        asset_name,
        download_url: asset.browser_download_url.clone(),
        sha256,
        size: asset.size,
    })
}

/// `sha256:<hex>` → `<hex>`. Any other algorithm is not one we can check.
fn strip_sha256_prefix(digest: &str) -> Option<&str> {
    digest.strip_prefix("sha256:")
}

/// Pick a file's digest out of a `SHA256SUMS` document (`sha256sum` format:
/// `<hex>  <name>`, with `*` marking binary mode).
pub fn digest_for(name: &str, sums: &str) -> Option<String> {
    for line in sums.lines() {
        let mut fields = line.split_whitespace();
        let (Some(hex), Some(file)) = (fields.next(), fields.next()) else {
            continue;
        };
        let file = file.trim_start_matches('*');
        if file == name && hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Some(hex.to_ascii_lowercase());
        }
    }
    None
}

/// Download a bundle, refusing anything implausibly large before it lands.
pub async fn download(client: &reqwest::Client, url: &str) -> Result<Vec<u8>, String> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("cannot download {url}: {e}"))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("{url} answered {status}"));
    }
    if let Some(len) = resp.content_length() {
        if len as usize > MAX_DOWNLOAD_BYTES {
            return Err(format!(
                "{url} claims to be {len} bytes — larger than any server bundle, refusing it"
            ));
        }
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| format!("the download from {url} broke off: {e}"))?;
    if bytes.len() > MAX_DOWNLOAD_BYTES {
        return Err(format!(
            "{url} sent {} bytes — larger than any server bundle, refusing it",
            bytes.len()
        ));
    }
    Ok(bytes.to_vec())
}

/// Where a bundle's bytes came from.
///
/// Reported only so an operator can tell which host served them — the digest
/// check is the same either way, so this says nothing about how far to trust
/// what arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Mirror,
    Github,
}

impl Source {
    pub fn describe(self) -> &'static str {
        match self {
            Source::Mirror => "mirror",
            Source::Github => "github",
        }
    }
}

/// Fetch the bundle for a release: the mirror first for the newest one, the
/// release itself always.
///
/// `install.sh` downloads from the mirror, and it is tried first here for the
/// same reason — it is what exists for the networks GitHub is unreliable on. It
/// cannot serve a pinned release, though: its object names carry no version, so
/// asking it for an older tag would quietly return the newest bytes. A pin
/// therefore goes straight to the release record's URL. A failed mirror attempt
/// falls back to GitHub regardless, since the expected digest is the release's
/// either way and a mirror that is down is only a mirror that is down.
pub async fn download_bundle(
    client: &reqwest::Client,
    release: &Release,
    triple: &str,
    pinned: bool,
) -> Result<(Vec<u8>, Source), String> {
    if !pinned {
        let mirror = mirror_url(triple);
        match download(client, &mirror).await {
            Ok(bytes) => return Ok((bytes, Source::Mirror)),
            Err(e) => {
                tracing::warn!(url = %mirror, error = %e, "mirror download failed; trying the release")
            }
        }
    }
    let bytes = download(client, &release.download_url).await?;
    Ok((bytes, Source::Github))
}

/// The state of a download against what the release declared: the verifier
/// reports the pair on success and the mismatch on failure, so a caller can log
/// either without recomputing it.
#[derive(Debug)]
pub struct Verified {
    pub bytes: Vec<u8>,
    pub sha256: String,
}

/// Check bytes against the declared digest, returning them on a match.
pub fn verify(bytes: Vec<u8>, expected_hex: &str) -> Result<Verified, String> {
    let expected = expected_hex.trim().to_ascii_lowercase();
    let actual = digest_hex(&bytes);
    if actual != expected {
        return Err(format!(
            "checksum mismatch: the release says {expected}, the download is {actual}. \
             Nothing was installed — do not use that file."
        ));
    }
    Ok(Verified {
        bytes,
        sha256: actual,
    })
}

/// sha256 as lowercase hex.
pub fn digest_hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

// ── unpacking and installing ────────────────────────────────────────────────

/// Extract the two binaries from a bundle into `dir`, returning their paths in
/// [`BUNDLE_BINARIES`] order.
///
/// Only regular files whose *file name* is one of the two are taken: the bundle
/// also carries a systemd unit and INSTALL.md, and neither belongs next to an
/// installed binary. Extracting by name rather than by path means a crafted
/// archive cannot write outside `dir` at all — the destination is always
/// `dir` joined to a constant.
pub fn unpack(tarball: &[u8], dir: &Path) -> Result<Vec<PathBuf>, String> {
    let decoder = flate2::read::GzDecoder::new(tarball);
    let mut archive = tar::Archive::new(decoder);
    let mut found: Vec<PathBuf> = Vec::new();
    let entries = archive
        .entries()
        .map_err(|e| format!("the bundle is not a readable tar.gz: {e}"))?;
    for entry in entries {
        let mut entry = entry.map_err(|e| format!("the bundle is damaged: {e}"))?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(|e| format!("the bundle has an unreadable entry name: {e}"))?;
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !BUNDLE_BINARIES.contains(&name) {
            continue;
        }
        // Owned before the unpack: `unpack` wants the entry mutably, and the
        // name was borrowed from it.
        let name = name.to_string();
        let dest = dir.join(&name);
        entry
            .unpack(&dest)
            .map_err(|e| format!("cannot extract {name}: {e}"))?;
        make_executable(&dest).map_err(|e| format!("cannot mark {name} executable: {e}"))?;
        found.push(dest);
    }
    if found.is_empty() {
        return Err("the bundle contains neither kiwano nor kiwanod — not one of ours".to_string());
    }
    let mut ordered = Vec::with_capacity(found.len());
    for name in BUNDLE_BINARIES {
        if let Some(path) = found
            .iter()
            .find(|p| p.file_name().is_some_and(|n| n == name))
        {
            ordered.push(path.clone());
        }
    }
    Ok(ordered)
}

#[cfg(unix)]
fn make_executable(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}

#[cfg(not(unix))]
fn make_executable(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Replace each `(bundle name, destination)` with the bundle's copy of it.
///
/// Every destination is written as a temporary sibling and renamed into place,
/// which is what makes a crash between two binaries leave a working pair rather
/// than a matching-version mismatch the daemon and client cannot agree about.
pub fn install(tarball: &[u8], targets: &[(&str, PathBuf)]) -> Result<Vec<PathBuf>, String> {
    let scratch = scratch_dir().map_err(|e| format!("cannot create a scratch directory: {e}"))?;
    let written = extract_and_replace(tarball, targets, &scratch);
    // Whatever the outcome, the scratch copy goes: on success its bytes are in
    // their destinations, and on failure leaving them behind would be a second
    // copy of a bundle nobody can act on.
    let _ = std::fs::remove_dir_all(&scratch);
    written
}

fn extract_and_replace(
    tarball: &[u8],
    targets: &[(&str, PathBuf)],
    scratch: &Path,
) -> Result<Vec<PathBuf>, String> {
    let extracted = unpack(tarball, scratch)?;
    let mut written = Vec::with_capacity(targets.len());
    for (name, dest) in targets {
        let source = extracted
            .iter()
            .find(|p| p.file_name().is_some_and(|n| n == *name))
            .ok_or_else(|| format!("the bundle has no {name}"))?;
        replace(source, dest)?;
        written.push(dest.clone());
    }
    Ok(written)
}

/// A scratch directory, unique to this call.
///
/// `tempfile` is a dev-dependency only (the app links this crate, and an
/// upgrade-only helper has no business widening what it depends on), so this is
/// the two lines that suffice. The suffix carries the pid *and* a counter: the
/// pid alone is unique among live processes but not among calls, and two
/// upgrades sharing one directory would delete each other's bytes mid-extract.
fn scratch_dir() -> std::io::Result<PathBuf> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(".kiwano-upgrade-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn replace(source: &Path, dest: &Path) -> Result<(), String> {
    let dir = dest
        .parent()
        .ok_or_else(|| format!("{} is not a path inside a directory", dest.display()))?;
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{} has no usable file name", dest.display()))?;
    let staged = dir.join(format!(".{name}.new-{}", std::process::id()));
    std::fs::copy(source, &staged).map_err(|e| {
        format!(
            "cannot write {}: {e} — is {} writable by you?",
            staged.display(),
            dir.display()
        )
    })?;
    make_executable(&staged).map_err(|e| format!("cannot mark {name} executable: {e}"))?;
    // Flushed before the rename: a rename that survives a crash while the
    // contents do not is how a working upgrade becomes a broken binary.
    if let Ok(file) = std::fs::File::open(&staged) {
        let _ = file.sync_all();
    }
    std::fs::rename(&staged, dest).map_err(|e| {
        let _ = std::fs::remove_file(&staged);
        format!("cannot replace {}: {e}", dest.display())
    })?;
    Ok(())
}

/// The command that restarts a gateway well enough to pick up a new binary.
///
/// Under a supervisor, that is the supervisor: `kiwano gateway restart` would
/// stop the daemon out from under systemd, which restarts it per
/// `Restart=on-failure`, and the two fight. The layout is the one `install.sh`
/// writes, so a unit at either location is the answer.
pub fn restart_command(home: &Path) -> &'static str {
    let system = Path::new("/etc/systemd/system/kiwanod.service").exists();
    let user = home.join(".config/systemd/user/kiwanod.service").exists();
    match (system, user) {
        (true, _) => "sudo systemctl restart kiwanod",
        (false, true) => "systemctl --user restart kiwanod",
        (false, false) => "kiwano gateway restart",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn bundle(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        for (name, body) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            tar.append_data(&mut header, format!("./{name}"), *body)
                .unwrap();
        }
        let inner = tar.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&inner).unwrap();
        gz.finish().unwrap()
    }

    #[test]
    fn a_version_reads_either_way_and_a_suffix_is_a_prerelease() {
        assert_eq!(parse_version("0.4.20").unwrap().to_string(), "0.4.20");
        assert_eq!(parse_version("v0.4.20").unwrap().to_string(), "0.4.20");
        assert_eq!(parse_version(" 1.0 ").unwrap().to_string(), "1.0.0");
        assert_eq!(
            parse_version("v0.1.9-rc.1").unwrap().to_string(),
            "0.1.9-rc.1"
        );
        assert!(parse_version("nightly").is_none());
        assert!(parse_version("0").is_none());
    }

    #[test]
    fn newer_means_a_larger_number_and_a_release_beats_its_rehearsal() {
        let v = |s| parse_version(s).unwrap();
        assert!(v("0.4.21") > v("0.4.20"));
        assert!(v("0.5.0") > v("0.4.99"));
        assert!(v("1.0.0") > v("0.99.99"));
        // The rehearsal tag names the release it rehearses: a machine running
        // the release must read as up to date against it.
        assert!(v("0.1.9") > v("0.1.9-rc.1"));
        assert_eq!(v("v0.4.20"), v("0.4.20"));
    }

    #[test]
    fn the_bundle_name_is_the_one_the_release_publishes() {
        assert_eq!(
            bundle_name("aarch64-apple-darwin"),
            "kiwano-aarch64-apple-darwin.tar.gz"
        );
        assert_eq!(
            bundle_name("x86_64-unknown-linux-gnu"),
            "kiwano-x86_64-unknown-linux-gnu.tar.gz"
        );
        if let Some(triple) = host_triple() {
            assert!(
                triple.contains("linux") || triple.contains("apple-darwin"),
                "a test platform without a published bundle: {triple}"
            );
        }
    }

    #[test]
    fn a_digest_is_found_by_name_in_the_sums_file() {
        let sums = "a8cac9ef268347c27462f67227ac9de0ccac5e0bd9f9e7e19a6c7c71d73af5fc  kiwano-aarch64-apple-darwin.tar.gz\n\
                    11e5b14a5551ade0b04a90d284bdefdeb382c70b0f4c0b2401c85746fe0e8a71  kiwano-x86_64-unknown-linux-gnu.tar.gz\n";
        assert_eq!(
            digest_for("kiwano-aarch64-apple-darwin.tar.gz", sums).as_deref(),
            Some("a8cac9ef268347c27462f67227ac9de0ccac5e0bd9f9e7e19a6c7c71d73af5fc")
        );
        assert_eq!(digest_for("kiwano-mips.tar.gz", sums), None);
        // Binary mode marks the name with `*`; the name is still the name.
        let binary_mode =
            "a8cac9ef268347c27462f67227ac9de0ccac5e0bd9f9e7e19a6c7c71d73af5fc *kiwano-aarch64-apple-darwin.tar.gz\n";
        assert!(digest_for("kiwano-aarch64-apple-darwin.tar.gz", binary_mode).is_some());
        // A truncated hash is not a digest.
        assert_eq!(digest_for("kiwano-a.bin", "abc  kiwano-a.bin"), None);
    }

    #[test]
    fn a_mismatched_download_is_refused_by_name() {
        let bytes = b"the new binary".to_vec();
        let good = digest_hex(&bytes);
        verify(bytes.clone(), &good).unwrap();
        verify(bytes.clone(), &good.to_ascii_uppercase()).unwrap();
        let err = verify(b"tampered".to_vec(), &good).unwrap_err();
        assert!(err.contains("checksum mismatch"), "{err}");
        assert!(err.contains("Nothing was installed"), "{err}");
    }

    #[test]
    fn only_the_binaries_come_out_of_a_bundle() {
        let gz = bundle(&[
            ("kiwano", b"new client"),
            ("kiwanod", b"new daemon"),
            ("kiwanod.service", b"[Unit]\n"),
            ("INSTALL.md", b"# install\n"),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let found = unpack(&gz, dir.path()).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].file_name().unwrap(), "kiwano");
        assert_eq!(found[1].file_name().unwrap(), "kiwanod");
        assert_eq!(std::fs::read(&found[0]).unwrap(), b"new client");
        assert!(!dir.path().join("INSTALL.md").exists());
        assert!(!dir.path().join("kiwanod.service").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&found[1]).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o755);
        }
    }

    #[test]
    fn a_bundle_without_the_daemon_is_named_as_missing_it() {
        let gz = bundle(&[("kiwano", b"new client")]);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("kiwanod");
        let err = install(
            &gz,
            &[("kiwano", dir.path().join("kiwano")), ("kiwanod", dest)],
        )
        .unwrap_err();
        assert!(err.contains("no kiwanod"), "{err}");
    }

    #[test]
    fn installing_replaces_both_binaries_and_leaves_no_staging_file() {
        let dir = tempfile::tempdir().unwrap();
        let kiwano = dir.path().join("kiwano");
        let kiwanod = dir.path().join("kiwanod");
        std::fs::write(&kiwano, b"old client").unwrap();
        std::fs::write(&kiwanod, b"old daemon").unwrap();

        let gz = bundle(&[
            ("kiwano", b"new client"),
            ("kiwanod", b"new daemon"),
            ("INSTALL.md", b"docs"),
        ]);
        let written = install(
            &gz,
            &[("kiwano", kiwano.clone()), ("kiwanod", kiwanod.clone())],
        )
        .unwrap();
        assert_eq!(written, vec![kiwano.clone(), kiwanod.clone()]);
        assert_eq!(std::fs::read(&kiwano).unwrap(), b"new client");
        assert_eq!(std::fs::read(&kiwanod).unwrap(), b"new daemon");

        let leftovers: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".new-"))
            .collect();
        assert!(leftovers.is_empty(), "staging files left: {leftovers:?}");
    }

    #[test]
    fn a_fresh_install_into_an_empty_directory_works_too() {
        let dir = tempfile::tempdir().unwrap();
        let gz = bundle(&[("kiwano", b"client"), ("kiwanod", b"daemon")]);
        install(&gz, &[("kiwano", dir.path().join("kiwano"))]).unwrap();
        assert_eq!(std::fs::read(dir.path().join("kiwano")).unwrap(), b"client");
        assert!(!dir.path().join("kiwanod").exists());
    }

    #[test]
    fn the_restart_command_follows_who_owns_the_daemon() {
        // No unit anywhere in a scratch home: the CLI's own lifecycle verb.
        let home = tempfile::tempdir().unwrap();
        let hint = restart_command(home.path());
        // A test machine may well have a real unit installed; only assert the
        // no-unit answer when there is none to find.
        if !Path::new("/etc/systemd/system/kiwanod.service").exists() {
            assert_eq!(hint, "kiwano gateway restart");
            let unit = home.path().join(".config/systemd/user");
            std::fs::create_dir_all(&unit).unwrap();
            std::fs::write(unit.join("kiwanod.service"), "[Unit]\n").unwrap();
            assert_eq!(
                restart_command(home.path()),
                "systemctl --user restart kiwanod"
            );
        }
    }
}
