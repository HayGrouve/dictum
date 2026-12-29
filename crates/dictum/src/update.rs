//! Updates from GitHub Releases, only when the user asks (tray → Check for updates).
//!
//! The release zip is downloaded into memory and checked against the SHA-256 digest GitHub
//! publishes for the asset, which shows that it is complete, and, if this version has public keys
//! built in, against the owner's signature (`signature.rs`). Nothing on disk changes until every new
//! file has been written next to the old ones. Then the new files are swapped in by renaming, and if
//! a rename fails, everything is put back. What was replaced is deleted on the next start.
//! - Windows: the zip holds the exe and its DLLs; each file is swapped, which works even for the
//!   running exe and its loaded DLLs.
//! - macOS: the zip holds `Dictum.app`; the whole bundle is swapped, which works while it runs.

use std::fmt;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::signature::{self, Keys};

const LATEST_RELEASE: &str = "https://api.github.com/repos/HayGrouve/dictum/releases/latest";
/// This platform's release download.
const ASSET: &str =
    if cfg!(target_os = "macos") { "dictum-macos-arm64.zip" } else { "dictum-windows-x64.zip" };
const EXE: &str = "dictum.exe";
/// The app bundle in the macOS zip, and its executable.
#[cfg(not(windows))]
const BUNDLE: &str = "Dictum.app";
#[cfg(not(windows))]
const BUNDLE_EXE: &str = "Contents/MacOS/dictum";
/// Suffixes of files left behind by an update; only these are ever cleaned up.
const NEW_SUFFIX: &str = ".dictum-new";
const OLD_SUFFIX: &str = ".dictum-old";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(u64, u64, u64);

impl Version {
    /// "0.2.0" or "v0.2.0"; pre-release and build suffixes are not supported.
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.trim().strip_prefix('v').unwrap_or(text.trim()).split('.');
        let mut next = || parts.next()?.parse().ok();
        let version = Self(next()?, next()?, next()?);
        parts.next().is_none().then_some(version)
    }

    /// The running build's version. `DICTUM_PRETEND_VERSION` overrides it to try updating.
    pub fn current() -> Self {
        std::env::var("DICTUM_PRETEND_VERSION")
            .ok()
            .and_then(|v| Self::parse(&v))
            .or_else(|| Self::parse(env!("CARGO_PKG_VERSION")))
            .expect("CARGO_PKG_VERSION is a plain version")
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

#[derive(Debug, Clone)]
pub struct Release {
    pub version: Version,
    pub notes: String,
    url: String,
    sha256: String,
    /// Where its signature is, if it has one.
    signature_url: Option<String>,
}

/// A release that can't be offered, because this version wants updates signed.
#[derive(Debug)]
struct Unsigned(Version);

impl fmt::Display for Unsigned {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Dictum {} is out, but it is not signed, so it can't be installed.", self.0)
    }
}

impl std::error::Error for Unsigned {}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    body: Option<String>,
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

/// Parses GitHub's "latest release" response.
fn parse_release(json: &[u8]) -> Result<Release> {
    let api: ApiRelease = serde_json::from_slice(json).context("unexpected response from GitHub")?;
    let version = Version::parse(&api.tag_name)
        .with_context(|| format!("release tag {:?} is not a version", api.tag_name))?;
    ensure!(!api.draft && !api.prerelease, "release {} is not final", api.tag_name);
    let signature_name = format!("{ASSET}{}", signature::SUFFIX);
    let signature_url =
        api.assets.iter().find(|a| a.name == signature_name).map(|a| a.browser_download_url.clone());
    let asset = api
        .assets
        .into_iter()
        .find(|a| a.name == ASSET)
        .with_context(|| format!("release {} has no {ASSET}", api.tag_name))?;
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .with_context(|| format!("GitHub published no checksum for {ASSET}"))?
        .to_ascii_lowercase();
    Ok(Release {
        version,
        notes: api.body.unwrap_or_default().trim().to_string(),
        url: asset.browser_download_url,
        sha256,
        signature_url,
    })
}

/// Asks GitHub for the latest release; `Some` if it is newer than `current`.
pub fn check(current: Version) -> Result<Option<Release>> {
    let json = dictum_engine::model::http_get(LATEST_RELEASE, "application/vnd.github+json", 1 << 20)?;
    offered(parse_release(&json)?, current, Keys::built_in())
}

/// `release` if it can be installed over `current`; an error if it is newer but lacks a signature.
fn offered(release: Release, current: Version, keys: Keys) -> Result<Option<Release>> {
    if release.version <= current {
        return Ok(None);
    }
    if keys.required() && release.signature_url.is_none() {
        return Err(Unsigned(release.version).into());
    }
    Ok(Some(release))
}

/// Where updates go: the folder holding the exe (Windows) or the app bundle Dictum runs from
/// (macOS; `None` when it runs outside one).
pub fn install_target() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    if cfg!(target_os = "macos") { app_bundle(&exe) } else { exe.parent().map(Path::to_path_buf) }
}

/// The `.app` bundle that contains `exe`, if any.
pub fn app_bundle(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let bundle = macos.parent()?.parent()?;
    (macos.ends_with("Contents/MacOS") && bundle.extension().is_some_and(|e| e == "app"))
        .then(|| bundle.to_path_buf())
}

/// Downloads `release`, verifies it and replaces what is at `target` (see [`install_target`]).
pub fn install(release: &Release, target: &Path) -> Result<()> {
    install_with(release, target, Keys::built_in(), dictum_engine::model::http_get)
}

/// [`install`] with any `keys`, and `get` to fetch a URL (with what to accept, and a size limit).
fn install_with(
    release: &Release,
    target: &Path,
    keys: Keys,
    get: impl Fn(&str, &str, u64) -> Result<Vec<u8>>,
) -> Result<()> {
    let signature = match &release.signature_url {
        Some(url) if keys.required() => {
            let text = get(url, "application/octet-stream", 1 << 14).context("cannot get its signature")?;
            Some(String::from_utf8(text).context("its signature can't be read")?)
        }
        _ => None,
    };
    let zip = get(&release.url, "application/octet-stream", 500 << 20).context("download failed")?;
    verify(release, &zip, signature.as_deref(), keys)?;
    replace(target, &zip)
}

/// Whether `zip` is what was released, and by the owner if this version has `keys`.
fn verify(release: &Release, zip: &[u8], signature: Option<&str>, keys: Keys) -> Result<()> {
    let digest: String = Sha256::digest(zip).iter().map(|b| format!("{b:02x}")).collect();
    ensure!(digest == release.sha256, "download is corrupt (checksum mismatch)");
    if keys.required() {
        let signature = signature.ok_or(Unsigned(release.version))?;
        keys.verify(zip, signature, release.version, ASSET).with_context(|| {
            format!("Dictum {} was refused, as it may not come from Dictum's author", release.version)
        })?;
    }
    Ok(())
}

#[cfg(windows)]
fn replace(dir: &Path, zip: &[u8]) -> Result<()> {
    replace_files(dir, &unpack(zip)?)
}

#[cfg(not(windows))]
fn replace(bundle: &Path, zip: &[u8]) -> Result<()> {
    replace_bundle(bundle, &unpack_bundle(zip)?)
}

/// Deletes what an earlier update left at `target`; returns how much is still there.
#[cfg(windows)]
pub fn remove_leftovers(dir: &Path) -> usize {
    remove_file_leftovers(dir)
}

/// Deletes what an earlier update left at `target`; returns how much is still there.
#[cfg(not(windows))]
pub fn remove_leftovers(bundle: &Path) -> usize {
    remove_bundle_leftovers(bundle)
}

/// What the update dialogs say, the same on every platform.
pub mod text {
    use super::{Release, Unsigned, Version};

    /// Longest excerpt of the release notes shown when offering an update.
    const MAX_NOTES: usize = 700;

    pub fn up_to_date(current: Version) -> String {
        format!("Dictum {current} is the latest version.")
    }

    pub fn check_failed(e: &anyhow::Error) -> String {
        if let Some(unsigned) = e.downcast_ref::<Unsigned>() {
            return format!("{unsigned}\n\nThat may only take a while; try again later.");
        }
        let detail = if format!("{e:#}").contains("404") {
            "No release has been published yet.".to_string()
        } else {
            format!("{e:#}")
        };
        format!("Couldn't check for updates.\n\n{detail}")
    }

    pub fn offer(release: &Release, current: Version) -> String {
        let mut notes: String = release.notes.chars().take(MAX_NOTES).collect();
        if notes.len() < release.notes.len() {
            notes.push('…');
        }
        format!(
            "Dictum {} is available (you have {current}).\n\n{notes}\n\nDownload it and restart Dictum now? \
             Your settings, vocabulary and speech model are kept.",
            release.version
        )
    }

    pub const NO_TARGET: &str = "Couldn't find where Dictum is installed.";

    pub fn failed(e: &anyhow::Error) -> String {
        format!("The update failed; Dictum was not changed.\n\n{e:#}")
    }
}

/// Reads the flat file list of a release zip.
fn unpack(zip: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(zip)).context("download is not a zip file")?;
    let mut files = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        // Release zips are flat; Windows tools may still write backslashes.
        let path = entry.name()?.into_owned();
        let name = path.rsplit(['/', '\\']).next().unwrap_or_default().to_string();
        if name.is_empty() || name.starts_with('.') {
            bail!("unexpected file {path:?} in the update");
        }
        let mut data = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut data)?;
        files.push((name, data));
    }
    ensure!(files.iter().any(|(name, _)| name == EXE), "the update does not contain {EXE}");
    Ok(files)
}

/// Writes every file as `<name>.dictum-new` first, then swaps them in. The current files are
/// renamed to `<name>.dictum-old`; on failure the swap is undone.
fn replace_files(dir: &Path, files: &[(String, Vec<u8>)]) -> Result<()> {
    remove_file_leftovers(dir);
    for (name, data) in files {
        let staged = dir.join(format!("{name}{NEW_SUFFIX}"));
        if let Err(e) = std::fs::write(&staged, data) {
            remove_file_leftovers(dir);
            return Err(e).with_context(|| format!("cannot write {}", staged.display()));
        }
    }
    let mut done: Vec<(&str, bool)> = Vec::new();
    for (name, _) in files {
        match swap_in(dir, name) {
            Ok(had_old) => done.push((name, had_old)),
            Err(e) => {
                for &(name, had_old) in done.iter().rev() {
                    let _ = std::fs::remove_file(dir.join(name));
                    if had_old {
                        let _ = std::fs::rename(dir.join(format!("{name}{OLD_SUFFIX}")), dir.join(name));
                    }
                }
                remove_file_leftovers(dir);
                return Err(e);
            }
        }
    }
    Ok(())
}

/// Moves `name` aside (if present) and `name.dictum-new` into its place; returns whether there
/// was an old file.
fn swap_in(dir: &Path, name: &str) -> Result<bool> {
    let target = dir.join(name);
    let old = dir.join(format!("{name}{OLD_SUFFIX}"));
    let had_old = target.exists();
    if had_old {
        std::fs::rename(&target, &old).with_context(|| format!("cannot move {} aside", target.display()))?;
    }
    if let Err(e) = std::fs::rename(dir.join(format!("{name}{NEW_SUFFIX}")), &target) {
        if had_old {
            let _ = std::fs::rename(&old, &target);
        }
        return Err(e).with_context(|| format!("cannot replace {}", target.display()));
    }
    Ok(had_old)
}

/// Deletes files left by an earlier update; returns how many are still there. Old files may be
/// in use for a moment while the previous process exits.
fn remove_file_leftovers(dir: &Path) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    entries
        .flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.ends_with(NEW_SUFFIX) || name.ends_with(OLD_SUFFIX)
        })
        .filter(|e| std::fs::remove_file(e.path()).is_err())
        .count()
}

/// A file of the app bundle: its path inside the bundle, contents and Unix permissions.
#[cfg(not(windows))]
struct BundleFile {
    path: PathBuf,
    data: Vec<u8>,
    mode: u32,
}

/// Reads the release zip of the macOS app: every file of `Dictum.app`.
#[cfg(not(windows))]
fn unpack_bundle(zip: &[u8]) -> Result<Vec<BundleFile>> {
    let mut archive = zip::ZipArchive::new(Cursor::new(zip)).context("download is not a zip file")?;
    let mut files = Vec::new();
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let name = entry.name()?.into_owned();
        let path = entry.enclosed_name().with_context(|| format!("unsafe path {name:?} in the update"))?;
        let Ok(inner) = path.strip_prefix(BUNDLE) else {
            bail!("unexpected file {name:?} in the update");
        };
        ensure!(!entry.is_symlink(), "unexpected link {name:?} in the update");
        let mode = entry.unix_mode().unwrap_or(0o644) & 0o777;
        let mut data = Vec::with_capacity(entry.size() as usize);
        entry.read_to_end(&mut data)?;
        files.push(BundleFile { path: inner.to_path_buf(), data, mode });
    }
    ensure!(
        files.iter().any(|f| f.path == Path::new(BUNDLE_EXE)),
        "the update does not contain {BUNDLE}/{BUNDLE_EXE}"
    );
    Ok(files)
}

/// `bundle` with `suffix` appended, next to it.
#[cfg(not(windows))]
fn sibling(bundle: &Path, suffix: &str) -> PathBuf {
    let mut path = bundle.as_os_str().to_owned();
    path.push(suffix);
    PathBuf::from(path)
}

/// Writes the new bundle as `<bundle>.dictum-new`, moves the current one to
/// `<bundle>.dictum-old` and the new one into its place; on failure the old one is put back.
#[cfg(not(windows))]
fn replace_bundle(bundle: &Path, files: &[BundleFile]) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    remove_bundle_leftovers(bundle);
    let staged = sibling(bundle, NEW_SUFFIX);
    let written = files.iter().try_for_each(|file| -> Result<()> {
        let path = staged.join(&file.path);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, &file.data).with_context(|| format!("cannot write {}", path.display()))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(file.mode))?;
        Ok(())
    });
    if let Err(e) = written {
        let _ = std::fs::remove_dir_all(&staged);
        return Err(e);
    }
    let old = sibling(bundle, OLD_SUFFIX);
    let had_old = bundle.exists();
    if had_old && let Err(e) = std::fs::rename(bundle, &old) {
        let _ = std::fs::remove_dir_all(&staged);
        return Err(e).with_context(|| format!("cannot move {} aside", bundle.display()));
    }
    if let Err(e) = std::fs::rename(&staged, bundle) {
        if had_old {
            let _ = std::fs::rename(&old, bundle);
        }
        let _ = std::fs::remove_dir_all(&staged);
        return Err(e).with_context(|| format!("cannot replace {}", bundle.display()));
    }
    Ok(())
}

/// Deletes the bundles an earlier update left next to `bundle`; returns how many are still there.
#[cfg(not(windows))]
fn remove_bundle_leftovers(bundle: &Path) -> usize {
    [NEW_SUFFIX, OLD_SUFFIX]
        .into_iter()
        .map(|suffix| sibling(bundle, suffix))
        .filter(|path| path.exists() && std::fs::remove_dir_all(path).is_err())
        .count()
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::path::PathBuf;

    use super::*;
    use crate::signature::testing::Key;

    #[test]
    fn versions_parse_and_compare() {
        assert_eq!(Version::parse("v0.2.0"), Some(Version(0, 2, 0)));
        assert_eq!(Version::parse("1.10.3"), Some(Version(1, 10, 3)));
        assert!(Version::parse("v1.2").is_none());
        assert!(Version::parse("1.2.3.4").is_none());
        assert!(Version::parse("1.2.3-beta").is_none());
        assert!(Version(0, 10, 0) > Version(0, 9, 9));
        assert!(Version(1, 0, 0) > Version(0, 99, 0));
        assert_eq!(Version(0, 2, 0).to_string(), "0.2.0");
        assert!(Version::parse(env!("CARGO_PKG_VERSION")).is_some());
    }

    /// The copy of the speech model is a release of the same repository. GitHub doesn't call a
    /// prerelease the latest one; if it did, it would still not pass for a version.
    #[test]
    fn the_model_release_is_never_an_update() {
        assert_eq!(Version::parse("models-parakeet-tdt-0.6b-v3"), None);
        let json = release_json("sha256:ab");
        assert!(parse_release(json.as_bytes()).is_ok());
        for other in [
            json.replace("v0.3.0", "models-parakeet-tdt-0.6b-v3"),
            json.replace("\"body\"", "\"prerelease\": true, \"body\""),
            json.replace("\"body\"", "\"draft\": true, \"body\""),
        ] {
            assert!(parse_release(other.as_bytes()).is_err(), "{other}");
        }
    }

    fn release_json(digest: &str) -> String {
        format!(
            r#"{{"tag_name": "v0.3.0", "body": "What's new:\n- faster\n", "assets": [
                {{"name": "other.zip", "browser_download_url": "https://x/other.zip", "digest": null}},
                {{"name": "{ASSET}", "browser_download_url": "https://x/d.zip", "digest": "{digest}"}}
            ]}}"#
        )
    }

    #[test]
    fn parses_github_release() {
        let r = parse_release(release_json("sha256:ABCDEF").as_bytes()).unwrap();
        assert_eq!(r.version, Version(0, 3, 0));
        assert_eq!(r.url, "https://x/d.zip");
        assert_eq!(r.sha256, "abcdef");
        assert_eq!(r.notes, "What's new:\n- faster");
    }

    /// Release 0.3.0 with this platform's zip, and its signature if there is one.
    fn release(zip: &[u8], signed: bool) -> Release {
        let digest: String = Sha256::digest(zip).iter().map(|b| format!("{b:02x}")).collect();
        let mut json = release_json(&format!("sha256:{digest}"));
        if signed {
            let asset = format!(
                r#"[{{"name": "{ASSET}.minisig", "browser_download_url": "https://x/s", "digest": null}},"#
            );
            json = json.replace("\"assets\": [", &format!("\"assets\": {asset}"));
        }
        parse_release(json.as_bytes()).unwrap()
    }

    #[test]
    fn a_release_is_offered_once_it_is_signed() {
        let (old, new) = (Version(0, 2, 0), Version(0, 3, 0));
        let keys = Keys::listed(Key::new(1).public());
        let none = Keys::listed("# none yet".into());
        assert_eq!(release(b"zip", true).signature_url.as_deref(), Some("https://x/s"));
        // Without a key, nothing has to be signed.
        for signed in [true, false] {
            assert!(offered(release(b"zip", signed), old, none).unwrap().is_some());
            assert!(offered(release(b"zip", signed), new, none).unwrap().is_none());
        }
        assert!(offered(release(b"zip", true), old, keys).unwrap().is_some());
        let error = offered(release(b"zip", false), old, keys).unwrap_err();
        let message = text::check_failed(&error);
        assert!(message.contains("Dictum 0.3.0 is out, but it is not signed"), "{message}");
        // The version that runs already isn't news, signed or not.
        for signed in [true, false] {
            assert!(offered(release(b"zip", signed), new, keys).unwrap().is_none());
        }
    }

    #[test]
    fn only_what_the_owner_signed_is_installed() {
        let key = Key::new(1);
        let keys = Keys::listed(key.public());
        let none = Keys::listed(String::new());
        let release = release(b"zip", true);
        let good = key.sign(b"zip", release.version, ASSET);
        verify(&release, b"zip", Some(&good), keys).unwrap();
        // Without a key, the checksum decides.
        verify(&release, b"zip", None, none).unwrap();
        assert!(verify(&release, b"other", None, none).is_err());

        let other_platform = if cfg!(target_os = "macos") { "windows-x64" } else { "macos-arm64" };
        for (signature, why) in [
            (None, "is not signed"),
            (Some(String::new()), "can't be read"),
            (Some(Key::new(2).sign(b"zip", release.version, ASSET)), "doesn't know"),
            (Some(key.sign(b"other", release.version, ASSET)), "doesn't match"),
            (Some(key.sign(b"zip", Version(0, 2, 0), ASSET)), "something else"),
            (
                Some(key.sign(b"zip", release.version, &format!("dictum-{other_platform}.zip"))),
                "something else",
            ),
        ] {
            let error = verify(&release, b"zip", signature.as_deref(), keys).unwrap_err();
            let message = text::failed(&error);
            assert!(message.contains(why) && message.contains("Dictum was not changed"), "{message}");
        }
    }

    /// Something to update, and the zip that does it.
    fn installed(name: &str) -> (TempDir, PathBuf, PathBuf, Vec<u8>) {
        let dir = TempDir::new(name);
        #[cfg(windows)]
        let (target, exe, zip) = (dir.0.clone(), dir.0.join(EXE), zip_of(&[(EXE, "v2")]));
        #[cfg(not(windows))]
        let (target, exe, zip) = {
            let bundle = dir.0.join(BUNDLE);
            let name = format!("{BUNDLE}/{BUNDLE_EXE}");
            (bundle.clone(), bundle.join(BUNDLE_EXE), zip_of(&[(name.as_str(), "v2")]))
        };
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        std::fs::write(&exe, "v1").unwrap();
        (dir, target, exe, zip)
    }

    /// The whole way from the release to the files on disk, but for the network.
    #[test]
    fn installing_fetches_and_checks_the_signature() {
        let (key, other) = (Key::new(1), Key::new(2));
        let keys = Keys::listed(key.public());
        // The signature GitHub has, if any, and whether the update goes in.
        for (name, signer, goes_in) in
            [("good", Some(&key), true), ("other", Some(&other), false), ("gone", None, false)]
        {
            let (_dir, target, exe, zip) = installed(&format!("install-{name}"));
            let release = release(&zip, true);
            let get = |url: &str, _: &str, _: u64| match (url, signer) {
                ("https://x/d.zip", _) => Ok(zip.clone()),
                ("https://x/s", Some(signer)) => Ok(signer.sign(&zip, release.version, ASSET).into_bytes()),
                _ => bail!("404"),
            };
            let result = install_with(&release, &target, keys, get);
            assert_eq!(result.is_ok(), goes_in, "{name}: {result:?}");
            let now = std::fs::read_to_string(&exe).unwrap();
            assert_eq!(now, if goes_in { "v2" } else { "v1" }, "{name}");
        }
        // One that names no signature at all, and one that arrives damaged.
        for (signed, damaged) in [(false, false), (true, true)] {
            let (_dir, target, exe, zip) = installed("install-refused");
            let release = release(&zip, signed);
            let served = if damaged { b"damaged".to_vec() } else { zip.clone() };
            let get = |url: &str, _: &str, _: u64| match url {
                "https://x/d.zip" => Ok(served.clone()),
                _ => Ok(key.sign(&served, release.version, ASSET).into_bytes()),
            };
            assert!(install_with(&release, &target, keys, get).is_err());
            assert_eq!(std::fs::read_to_string(&exe).unwrap(), "v1");
        }
        // Without a key, there is no signature to fetch.
        let (_dir, target, exe, zip) = installed("install-no-keys");
        let get = |url: &str, _: &str, _: u64| {
            assert_eq!(url, "https://x/d.zip");
            Ok(zip.clone())
        };
        install_with(&release(&zip, true), &target, Keys::listed(String::new()), get).unwrap();
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "v2");
    }

    #[test]
    fn rejects_release_without_checksum_or_asset() {
        assert!(parse_release(release_json("md5:x").as_bytes()).is_err());
        assert!(parse_release(br#"{"tag_name": "v0.3.0", "assets": []}"#).is_err());
        assert!(parse_release(br#"{"tag_name": "latest", "assets": []}"#).is_err());
    }

    fn zip_of(files: &[(&str, &str)]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in files {
            writer.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            writer.write_all(data.as_bytes()).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[test]
    fn unpacks_flat_release_zip() {
        let files = unpack(&zip_of(&[("dictum.exe", "exe"), ("dist\\a.dll", "dll")])).unwrap();
        let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["dictum.exe", "a.dll"]);
        assert!(unpack(&zip_of(&[("a.dll", "dll")])).is_err(), "must contain the exe");
        assert!(unpack(b"not a zip").is_err());
    }

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("dictum-update-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn files(&self) -> Vec<(String, String)> {
            let mut files: Vec<(String, String)> = std::fs::read_dir(&self.0)
                .unwrap()
                .flatten()
                .map(|e| {
                    let content = std::fs::read_to_string(e.path()).unwrap_or_default();
                    (e.file_name().to_string_lossy().into_owned(), content)
                })
                .collect();
            files.sort();
            files
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn owned(files: &[(&str, &str)]) -> Vec<(String, Vec<u8>)> {
        files.iter().map(|(n, d)| (n.to_string(), d.as_bytes().to_vec())).collect()
    }

    fn strings(files: &[(&str, &str)]) -> Vec<(String, String)> {
        files.iter().map(|(n, d)| (n.to_string(), d.to_string())).collect()
    }

    #[test]
    fn replaces_files_and_keeps_others() {
        let dir = TempDir::new("replace");
        std::fs::write(dir.0.join("dictum.exe"), "v1").unwrap();
        std::fs::write(dir.0.join("a.dll"), "a1").unwrap();
        std::fs::write(dir.0.join("notes.txt"), "mine").unwrap();
        replace_files(&dir.0, &owned(&[("dictum.exe", "v2"), ("a.dll", "a2"), ("b.dll", "b2")])).unwrap();
        assert_eq!(
            dir.files(),
            strings(&[
                ("a.dll", "a2"),
                ("a.dll.dictum-old", "a1"),
                ("b.dll", "b2"),
                ("dictum.exe", "v2"),
                ("dictum.exe.dictum-old", "v1"),
                ("notes.txt", "mine"),
            ])
        );
        assert_eq!(remove_file_leftovers(&dir.0), 0);
        assert_eq!(
            dir.files(),
            strings(&[("a.dll", "a2"), ("b.dll", "b2"), ("dictum.exe", "v2"), ("notes.txt", "mine")])
        );
    }

    /// What updating relies on: Windows lets a running exe be renamed and replaced.
    #[cfg(windows)]
    #[test]
    fn replaces_a_running_exe() {
        let dir = TempDir::new("running");
        let system = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        let exe = dir.0.join("dictum.exe");
        std::fs::copy(Path::new(&system).join(r"System32\PING.EXE"), &exe).unwrap();
        let mut child = std::process::Command::new(&exe)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let result = replace_files(&dir.0, &owned(&[("dictum.exe", "v2")]));
        child.kill().unwrap();
        child.wait().unwrap();
        result.unwrap();
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "v2");
        assert_eq!(remove_file_leftovers(&dir.0), 0);
    }

    #[test]
    fn failed_swap_restores_the_old_files() {
        let dir = TempDir::new("rollback");
        std::fs::write(dir.0.join("dictum.exe"), "v1").unwrap();
        std::fs::write(dir.0.join("a.dll"), "a1").unwrap();
        std::fs::write(dir.0.join("z.dll"), "z1").unwrap();
        // A directory in the way of moving the last file aside makes its swap fail.
        let blocker = dir.0.join("z.dll.dictum-old");
        std::fs::create_dir(&blocker).unwrap();
        std::fs::write(blocker.join("keep"), "").unwrap();
        let result = replace_files(&dir.0, &owned(&[("dictum.exe", "v2"), ("a.dll", "a2"), ("z.dll", "z2")]));
        assert!(result.is_err());
        let files: Vec<(String, String)> =
            dir.files().into_iter().filter(|(n, _)| n != "z.dll.dictum-old").collect();
        assert_eq!(files, strings(&[("a.dll", "a1"), ("dictum.exe", "v1"), ("z.dll", "z1")]));
    }

    #[test]
    fn finds_the_app_bundle() {
        let exe = Path::new("/Applications/Dictum.app/Contents/MacOS/dictum");
        assert_eq!(app_bundle(exe), Some(PathBuf::from("/Applications/Dictum.app")));
        assert_eq!(app_bundle(Path::new("/Users/me/dictum/target/release/dictum")), None);
    }

    #[cfg(unix)]
    fn bundle_zip(files: &[(&str, &str, u32)]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data, mode) in files {
            let options = zip::write::SimpleFileOptions::default().unix_permissions(*mode);
            writer.start_file(*name, options).unwrap();
            writer.write_all(data.as_bytes()).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    #[cfg(unix)]
    #[test]
    fn unpacks_the_app_bundle() {
        let zip = bundle_zip(&[
            ("Dictum.app/Contents/Info.plist", "plist", 0o644),
            ("Dictum.app/Contents/MacOS/dictum", "exe", 0o755),
        ]);
        let files = unpack_bundle(&zip).unwrap();
        let exe = files.iter().find(|f| f.path == Path::new(BUNDLE_EXE)).unwrap();
        assert_eq!((exe.data.as_slice(), exe.mode), (b"exe".as_slice(), 0o755));
        assert!(unpack_bundle(&bundle_zip(&[("Dictum.app/Contents/Info.plist", "x", 0o644)])).is_err());
        assert!(unpack_bundle(&bundle_zip(&[("Other.app/Contents/MacOS/dictum", "x", 0o755)])).is_err());
        assert!(unpack_bundle(&bundle_zip(&[("../Dictum.app/Contents/MacOS/dictum", "x", 0o755)])).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn replaces_the_app_bundle() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("bundle");
        let bundle = dir.0.join("Dictum.app");
        std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        std::fs::write(bundle.join("Contents/MacOS/dictum"), "v1").unwrap();
        std::fs::write(bundle.join("Contents/stale"), "gone after the update").unwrap();
        let zip = bundle_zip(&[("Dictum.app/Contents/MacOS/dictum", "v2", 0o755)]);
        replace_bundle(&bundle, &unpack_bundle(&zip).unwrap()).unwrap();

        let exe = bundle.join("Contents/MacOS/dictum");
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "v2");
        assert_eq!(std::fs::metadata(&exe).unwrap().permissions().mode() & 0o777, 0o755);
        assert!(!bundle.join("Contents/stale").exists());
        assert!(sibling(&bundle, OLD_SUFFIX).join("Contents/stale").exists());
        assert_eq!(remove_bundle_leftovers(&bundle), 0);
        assert_eq!(dir.files().len(), 1, "only Dictum.app is left");
    }

    #[cfg(unix)]
    #[test]
    fn failed_bundle_swap_keeps_the_old_bundle() {
        let dir = TempDir::new("bundle-rollback");
        let bundle = dir.0.join("Dictum.app");
        std::fs::create_dir_all(bundle.join("Contents/MacOS")).unwrap();
        std::fs::write(bundle.join("Contents/MacOS/dictum"), "v1").unwrap();
        // A file where the new bundle's Contents folder should go makes writing it fail.
        let zip = bundle_zip(&[
            ("Dictum.app/Contents", "not a folder", 0o644),
            ("Dictum.app/Contents/MacOS/dictum", "v2", 0o755),
        ]);
        assert!(replace_bundle(&bundle, &unpack_bundle(&zip).unwrap()).is_err());
        assert_eq!(std::fs::read_to_string(bundle.join("Contents/MacOS/dictum")).unwrap(), "v1");
        assert_eq!(dir.files().len(), 1, "nothing staged is left behind");
    }
}
