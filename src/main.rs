//! herdr-lazy — be lazy: a curated, batteries-included plugin distro & manager for herdr.
//!
//! Two layers:
//!   1. manager   — a declarative bundle file + `sync` to converge your install to it.
//!   2. distro    — `init` writes a curated default set so "install one, get everything".
//!
//! The whole thing is itself a herdr plugin: it drives the herdr CLI (via HERDR_BIN_PATH)
//! to install/list/uninstall the *other* plugins.
//!
//! The plugin manifest requires herdr 0.9.0. The CLI payloads below remain deliberately small
//! and are checked against the live Herdr contract by `probe`.
//!   - `plugin list --json` is the machine-readable contract; we never parse the human output.
//!   - `plugin install --ref REF` gives native pinning, so a bundle entry is `owner/repo@ref`
//!     and the lockfile is genuinely reproducible. (An earlier draft assumed no pinning
//!     existed and planned to manage git checkouts by hand — that was wrong; don't rebuild it.)
//!
//!   - A github `source` is `{kind, owner, repo, resolved_commit, managed_path,
//!     installed_unix_ms}`. `owner` and `repo` are SEPARATE fields — nothing in the payload
//!     holds a joined "owner/repo", so `Installed::slug` assembles it. `resolved_commit` is
//!     what lets the lockfile record the commit actually installed.
//!
//! `Installed::matches` still grades Strong/Weak (a local link has no owner/repo at all, so
//! only its name can be compared), and `--prune` acts on Strong only.

mod browse;
mod category;
mod context;
mod download;
mod extras;
mod github;
mod herdr_output;
mod json;
mod lockfile;
mod machine;
mod operation;
mod plugin_trust;
mod profile;
mod recommendations;
mod registry;
mod starter;
mod starter_ui;
mod theme;
mod ui;

use std::env;
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) const MAX_LOCAL_INPUT_BYTES: u64 = 64 * 1024;

fn open_local_regular_file(path: &Path, label: &str) -> io::Result<fs::File> {
    let not_regular = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} {} is not a regular file", path.display()),
        )
    };
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(open_error) => {
            #[cfg(windows)]
            if open_error.kind() == io::ErrorKind::PermissionDenied
                && matches!(fs::metadata(path), Ok(metadata) if metadata.is_dir())
            {
                return Err(not_regular());
            }
            return Err(open_error);
        }
    };
    if !file.metadata()?.file_type().is_file() {
        return Err(not_regular());
    }
    Ok(file)
}

/// Read a byte stream up to its budget. `None` means the budget was exceeded.
pub(crate) fn read_limited(reader: impl Read, max_bytes: u64) -> io::Result<Option<Vec<u8>>> {
    let mut body = Vec::new();
    reader.take(max_bytes + 1).read_to_end(&mut body)?;
    Ok(((body.len() as u64) <= max_bytes).then_some(body))
}

pub(crate) fn read_local_text(path: &Path, label: &str) -> io::Result<String> {
    let file = open_local_regular_file(path, label)?;
    let bytes = read_limited(file, MAX_LOCAL_INPUT_BYTES)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{label} {} exceeds {} bytes",
                path.display(),
                MAX_LOCAL_INPUT_BYTES
            ),
        )
    })?;
    String::from_utf8(bytes).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} {} is not valid UTF-8", path.display()),
        )
    })
}

fn validate_local_text_size(body: &[u8], label: &str, path: &Path) -> io::Result<()> {
    validate_local_text_len(body.len(), label, path)
}

fn validate_local_text_len(len: usize, label: &str, path: &Path) -> io::Result<()> {
    if len as u64 > MAX_LOCAL_INPUT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{label} {} exceeds {} bytes",
                path.display(),
                MAX_LOCAL_INPUT_BYTES
            ),
        ));
    }
    Ok(())
}

fn write_local_text(path: &Path, body: &str, label: &str) -> io::Result<()> {
    validate_local_text_size(body.as_bytes(), label, path)?;
    fs::write(path, body)
}

/// Curated "batteries-included" default set — the distro layer.
///
/// Two criteria, applied in order: prefer what the ecosystem has already vetted, then fill
/// the gaps nothing else covers. Overlapping plugins are deliberately excluded rather than
/// stacked — two plugins that both open a file pane is a worse default than one.
///
/// And one that outranks both: somebody has to actually use it. Popularity is evidence of
/// that, not a substitute for it — `herdr-triage` was kept here on three stars after
/// `herdr-green` and `herdr-standup` were cut for being unused, which was the same mistake
/// with a better-looking number attached. It is gone for the same reason they were. The
/// author's own plugins clear this bar or leave, exactly as anyone else's do.
///
/// A third criterion, learned the hard way: it has to actually install. herdr runs plugin
/// builds with a minimal PATH that excludes `~/.cargo/bin`, so a plugin whose build is a bare
/// `cargo build --release` fails on machines where Rust is installed and works fine in the
/// user's own shell. A default set must not hand a new user a failed install.
///
/// Excluded, and why (revisit if these change):
///   - `yuk1ty/herdr-spreader` (41★) — the better-known layout plugin, but its build is a bare
///     `cargo build` and it fails to install under herdr's build PATH (verified 2026-07-20).
///     herdr-plugin-workspace-manager does the same job with no build step at all, so it wins
///     on the criterion that matters most for a default.
///   - `dcolinmorgan/herdr-remote` (100★), `AltanS/collie` (63★) — remote approval overlaps
///     herdr-hail. All three are good; which fits depends on where you want to be pinged,
///     which is not something a default set should decide.
///
/// Edit freely — `herdr-lazy init` writes these into your bundle file, and nothing here is
/// load-bearing.
const SELF_REPO: &str = "natori-hrj/herdr-lazy";

const DEFAULT_BUNDLE: &[&str] = &[
    // Listed so `u` in the pane and `herdr-lazy update` can update this tool along with the
    // bundle. Those actions only act on entries in the list; Herdr's `plugin update` can also
    // update GitHub-managed plugins independently. `--prune` never removes herdr-lazy either
    // way; that is handled by identity, not by membership.
    //
    // Updating it replaces the binary of the running process. That is fine on Unix, where the
    // open inode outlives the rename, and it has been done on Windows too (see #2) — but it is
    // the reason this entry is worth a comment rather than being obvious.
    SELF_REPO,
    // Proven in the ecosystem, and verified to install cleanly.
    "cloudmanic/herdr-plus",                    // projects + quick actions
    "smarzban/herdr-file-viewer",               // git-aware read-only file pane
    "persiyanov/herdr-reviewr",                 // comment on an agent's diff, send it back
    "razajamil/herdr-plugin-workspace-manager", // per-workspace tab/pane layouts; no build step
];

fn herdr_bin() -> String {
    env::var("HERDR_BIN_PATH").unwrap_or_else(|_| "herdr".to_string())
}

/// Must match `id` in herdr-plugin.toml — it is how we ask herdr about ourselves.
pub(crate) const PLUGIN_ID: &str = "herdr-lazy";

/// Where the bundle and lock live.
///
/// herdr sets `HERDR_PLUGIN_CONFIG_DIR` when it launches a plugin, but a user running the
/// binary from a shell has no such variable — and if the two disagree, `init` writes a bundle
/// the manage pane cannot see, and the pane reports "no plugin list" for a set that plainly
/// exists. So when the variable is absent, *ask herdr* where our config belongs rather than
/// inventing a second location.
///
/// Cached: this shells out, and it is consulted several times per run.
pub(crate) fn config_dir() -> PathBuf {
    resolved_config_dir(ConfigLookup::Cached).unwrap_or_else(|_| legacy_config_dir())
}

/// Preferences belong to Herdr's config directory even when HERDR_LAZY_LIST
/// points elsewhere. Never use the compatibility fallback for a Manage write.
fn settings_dir_for_write() -> io::Result<PathBuf> {
    let expected = resolved_config_dir(ConfigLookup::Cached)
        .map_err(|_| io::Error::other("config directory unknown · refresh Manage with Ctrl+R"))?;
    let current = resolved_config_dir(ConfigLookup::Probe).map_err(io::Error::other)?;
    if current != expected {
        return Err(io::Error::other(
            "config directory changed · refresh Manage with Ctrl+R",
        ));
    }
    Ok(current)
}

enum ConfigLookup {
    Cached,
    Refresh,
    Probe,
}

fn resolved_config_dir(lookup: ConfigLookup) -> Result<PathBuf, &'static str> {
    if let Some(path) = env::var_os("HERDR_PLUGIN_CONFIG_DIR") {
        return if path.is_empty() {
            Err("HERDR_PLUGIN_CONFIG_DIR is empty")
        } else {
            Ok(PathBuf::from(path))
        };
    }

    // Only a full view refresh may change the location used by subsequent
    // CLI commands. A rejected probe must never redirect a later write.
    if matches!(lookup, ConfigLookup::Probe) {
        return discover_config_dir();
    }

    // Share success *and* failure with compatibility callers such as saved themes, without
    // ever caching the fallback as evidence. Hold the lock through the single discovery.
    static DIR: std::sync::Mutex<Option<Result<PathBuf, &'static str>>> =
        std::sync::Mutex::new(None);
    let mut dir = DIR.lock().expect("config discovery cache");
    if matches!(lookup, ConfigLookup::Refresh) {
        *dir = None;
    }
    dir.get_or_insert_with(discover_config_dir).clone()
}

fn discover_config_dir() -> Result<PathBuf, &'static str> {
    let (status, stdout, _) =
        herdr_output::capture(&herdr_bin(), &["plugin", "config-dir", PLUGIN_ID]).map_err(
            |error| match error.kind() {
                io::ErrorKind::TimedOut => "Herdr config-dir query timed out",
                _ => "could not capture Herdr config-dir response",
            },
        )?;
    parse_config_dir_response(status.success(), &stdout)
}

fn parse_config_dir_response(success: bool, stdout: &[u8]) -> Result<PathBuf, &'static str> {
    if !success {
        return Err("Herdr config-dir query failed");
    }
    let path = std::str::from_utf8(stdout).map_err(|_| "Herdr config-dir response is not UTF-8")?;
    let path = path
        .strip_suffix("\r\n")
        .or_else(|| path.strip_suffix('\n'))
        .unwrap_or(path);
    if path.chars().any(char::is_control) || !Path::new(path).is_absolute() {
        return Err("Herdr config-dir response is not one absolute path");
    }
    Ok(PathBuf::from(path))
}

/// Where an earlier version kept things, before the location was taken from herdr.
fn legacy_config_dir() -> PathBuf {
    let home = env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".config").join("herdr-lazy")
}

/// The declared plugin list.
///
/// `HERDR_LAZY_LIST` moves it anywhere — the point being that a dotfiles user keeps it in
/// their repo and points here, instead of the file living buried in herdr's plugin config
/// dir mixed in with a cache they do not want to commit. Unset, it stays exactly where it
/// always was, so nothing changes for anyone not asking for this.
pub(crate) fn bundle_path() -> PathBuf {
    bundle_override().unwrap_or_else(|| config_dir().join("plugins.list"))
}

fn bundle_override() -> Option<PathBuf> {
    env::var_os("HERDR_LAZY_LIST")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
}

/// The lock sits beside the list, wherever the list is.
///
/// It is generated, but it is also the file you copy to another machine to reproduce a
/// setup — the same reasoning that puts Cargo.lock next to Cargo.toml. So a dotfiles user who
/// moved their list into their repo gets the lock there too, both git-managed together.
pub(crate) fn lock_path() -> PathBuf {
    lock_beside(&bundle_path())
}

/// The lock that belongs next to a given list. Split out so the "beside the list" rule can be
/// tested without touching the environment the real path reads from.
fn lock_beside(list: &Path) -> PathBuf {
    list.with_file_name("plugins.lock")
}

#[cfg(test)]
use lockfile::MAX_PREVIOUS_LOCKFILES;
use lockfile::{lock_history_beside, write_lock_contents};

static LOCK_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn lock_file_name(lock: &Path) -> String {
    lock.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "plugins.lock".to_string())
}

fn remove_file_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn lock_temp_path(path: &Path) -> PathBuf {
    let id = LOCK_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    path.with_file_name(format!(
        ".{}.tmp-{}-{}",
        lock_file_name(path),
        std::process::id(),
        id
    ))
}

#[cfg(not(windows))]
fn replace_lock(path: &Path, temporary: &Path) -> io::Result<()> {
    // The temporary file is in the same directory, so rename is an atomic replacement on Unix.
    fs::rename(temporary, path)
}

#[cfg(windows)]
fn replace_lock(path: &Path, temporary: &Path) -> io::Result<()> {
    // Windows' rename cannot replace an existing file. ReplaceFileW performs that replacement in
    // one OS operation and gives us a backup path to recover if it reports a moved replacement.
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;

    #[link(name = "kernel32")]
    extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
        fn ReplaceFileW(
            replaced: *const u16,
            replacement: *const u16,
            backup: *const u16,
            flags: u32,
            exclude: *mut std::ffi::c_void,
            reserved: *mut std::ffi::c_void,
        ) -> i32;
    }

    let wide = |p: &Path| {
        p.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0u16))
            .collect::<Vec<_>>()
    };
    let replaced = wide(path);
    let replacement = wide(temporary);
    let backup = lock_temp_path(path);
    let backup_wide = wide(&backup);
    let ok = unsafe {
        ReplaceFileW(
            replaced.as_ptr(),
            replacement.as_ptr(),
            backup_wide.as_ptr(),
            0,
            null_mut(),
            null_mut(),
        )
    };
    if ok != 0 {
        let _ = remove_file_if_present(&backup);
        return Ok(());
    }

    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::NotFound {
        // There was no active lock yet. MoveFileExW handles that first-write case and also
        // replaces the destination if another process created it between the two calls.
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
        let ok = unsafe {
            MoveFileExW(
                replacement.as_ptr(),
                replaced.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        return Err(io::Error::last_os_error());
    }

    // ReplaceFileW documents that error 1177 can move the replaced file to the backup path
    // before returning. Recover it immediately, and retain the backup if recovery itself fails
    // so a later manual recovery is still possible.
    if !path.exists() && backup.exists() {
        if let Err(recovery) = fs::rename(&backup, path) {
            return Err(io::Error::new(
                recovery.kind(),
                format!(
                    "lock replacement failed: {}; active lock recovery failed: {}",
                    error, recovery
                ),
            ));
        }
    } else {
        let _ = remove_file_if_present(&backup);
    }
    Err(error)
}

pub(crate) fn write_bytes_atomically(path: &Path, body: &[u8]) -> io::Result<()> {
    let temporary = loop {
        let candidate = lock_temp_path(path);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(mut file) => {
                if let Err(error) = file.write_all(body) {
                    drop(file);
                    let _ = remove_file_if_present(&candidate);
                    return Err(error);
                }
                break candidate;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    if let Ok(metadata) = fs::metadata(path) {
        if let Err(error) = fs::set_permissions(&temporary, metadata.permissions()) {
            let _ = remove_file_if_present(&temporary);
            return Err(error);
        }
    }
    let result = replace_lock(path, &temporary);
    if result.is_err() {
        let _ = remove_file_if_present(&temporary);
    }
    result
}

fn ensure_parent(p: &Path) -> io::Result<()> {
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// Run a herdr subcommand, returning (success, stdout, stderr).
pub(crate) fn run_herdr(args: &[&str]) -> io::Result<(bool, String, String)> {
    let out = Command::new(herdr_bin()).args(args).output()?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    ))
}

/// Run a Herdr command whose stdout/stderr are response data rather than an interactive task.
pub(crate) fn run_herdr_response(args: &[&str]) -> io::Result<(bool, String, String)> {
    let (status, stdout, stderr) = herdr_output::capture(&herdr_bin(), args)?;
    Ok((
        status.success(),
        String::from_utf8_lossy(&stdout).to_string(),
        String::from_utf8_lossy(&stderr).to_string(),
    ))
}

pub(crate) fn run_herdr_response_with_timeout(
    args: &[&str],
    timeout: std::time::Duration,
) -> io::Result<(bool, String, String)> {
    let (status, stdout, stderr) = herdr_output::capture_with_timeout(&herdr_bin(), args, timeout)?;
    Ok((
        status.success(),
        String::from_utf8_lossy(&stdout).to_string(),
        String::from_utf8_lossy(&stderr).to_string(),
    ))
}

/// Owned-argument counterpart used by machine forwarding, where the profile id comes from
/// JSON and has to be kept as one argument rather than interpolated into a shell command.
pub(crate) fn run_herdr_owned(args: &[String]) -> io::Result<(bool, String, String)> {
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_herdr(&refs)
}

/// The three numeric components herdr uses for its compatibility floor.
///
/// This is intentionally smaller than semver. `min_herdr_version` and `herdr --version` use
/// simple `major.minor.patch` versions, and adding a dependency for that comparison would buy
/// more rules than the input has. A preview suffix is ignored after the numeric patch, so the
/// version printed by a development build such as `0.7.5-preview...` remains usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct HerdrVersion {
    major: u64,
    minor: u64,
    patch: u64,
}

impl HerdrVersion {
    /// Parse either a bare version (`0.7.4`) or the output of `herdr --version` (`herdr 0.7.4`).
    /// Anything without three numeric components is deliberately rejected rather than guessed.
    pub(crate) fn parse(input: &str) -> Option<Self> {
        for raw in input.split_whitespace() {
            let token = raw.trim_matches(|c| matches!(c, '"' | '\'' | ',' | ';'));
            let token = token.strip_prefix('v').unwrap_or(token);
            let mut parts = token.splitn(3, '.');
            let Some(major_part) = parts.next() else {
                continue;
            };
            let Some(major) = numeric_component(major_part) else {
                continue;
            };
            let Some(minor_part) = parts.next() else {
                continue;
            };
            let Some(minor) = numeric_component(minor_part) else {
                continue;
            };
            let Some(patch_part) = parts.next() else {
                continue;
            };
            // Development versions append a preview identifier after the numeric patch, e.g.
            // `0.7.5-preview...`; it does not change the three-part compatibility comparison.
            let patch_number = patch_part
                .split_once('-')
                .map(|(number, _)| number)
                .unwrap_or(patch_part);
            let Some(patch) = numeric_component(patch_number) else {
                continue;
            };
            return Some(Self {
                major,
                minor,
                patch,
            });
        }
        None
    }
}

impl fmt::Display for HerdrVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

fn numeric_component(part: &str) -> Option<u64> {
    (!part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
        .then(|| part.parse().ok())
        .flatten()
}

/// Read the running herdr version once for a view refresh.
pub(crate) fn current_herdr_version() -> Option<HerdrVersion> {
    let (ok, out, _) = run_herdr_response(&["--version"]).ok()?;
    ok.then(|| HerdrVersion::parse(&out)).flatten()
}

/// Read a simple list file: one entry per line, `#` comments and blanks ignored.
fn read_lines(p: &Path) -> Vec<String> {
    match read_local_text(p, "plugin list") {
        Ok(s) => s
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn desired_plugins_result() -> io::Result<Vec<String>> {
    migrate_legacy_bundle()?;
    let body = match read_local_text(&bundle_path(), "plugin list") {
        Ok(body) => body,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    Ok(bundle_lines(&body))
}

fn bundle_lines(body: &str) -> Vec<String> {
    body.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

/// Evidence for the manage UI only. Do not infer authorization from the compatibility path.
#[derive(PartialEq, Eq)]
struct ObservedBundle {
    path: PathBuf,
    // A later migration can preserve every line while changing the source.
    from_legacy: bool,
    /// None is a confirmed missing leaf, distinct from observed empty contents.
    contents: Option<Vec<String>>,
}

impl ObservedBundle {
    fn lines(&self) -> &[String] {
        self.contents.as_deref().unwrap_or_default()
    }
}

#[derive(Debug)]
enum BundleError {
    Location(&'static str),
    UnresolvedParent(PathBuf, io::Error),
    Inaccessible(PathBuf, io::Error),
    Invalid(PathBuf, io::Error),
}

impl fmt::Display for BundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Location(reason) => write!(f, "unconfirmed list location: {reason}"),
            Self::UnresolvedParent(path, error) => {
                write!(
                    f,
                    "unconfirmed list location at {}: {error}",
                    path.display()
                )
            }
            Self::Inaccessible(path, error) | Self::Invalid(path, error) => {
                write!(f, "{}: {error}", path.display())
            }
        }
    }
}

fn bundle_content_error(path: &Path, error: io::Error) -> BundleError {
    if error.kind() == io::ErrorKind::InvalidData {
        BundleError::Invalid(path.to_path_buf(), error)
    } else {
        BundleError::Inaccessible(path.to_path_buf(), error)
    }
}

fn read_ui_bundle(path: &Path) -> Result<Option<Vec<String>>, BundleError> {
    // A trailing separator or `/.` is not an exact file leaf.
    if !path.file_name().is_some_and(|name| {
        path.as_os_str()
            .as_encoded_bytes()
            .ends_with(name.as_encoded_bytes())
    }) {
        return Err(BundleError::UnresolvedParent(
            path.to_path_buf(),
            io::Error::new(io::ErrorKind::InvalidInput, "expected a file leaf"),
        ));
    }
    // A following NotFound does not prove absence: the exact leaf may be a dangling link.
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            let kind = metadata.file_type();
            if !kind.is_file() && !kind.is_symlink() {
                return Err(BundleError::Invalid(
                    path.to_path_buf(),
                    io::Error::new(
                        io::ErrorKind::InvalidData,
                        "plugin list is not a regular file",
                    ),
                ));
            }
            read_local_text(path, "plugin list")
                .map(|body| Some(bundle_lines(&body)))
                .map_err(|error| bundle_content_error(path, error))
        }
        Err(error) => {
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            match fs::metadata(parent) {
                Ok(metadata) if metadata.is_dir() => {
                    if error.kind() == io::ErrorKind::NotFound {
                        Ok(None)
                    } else {
                        Err(bundle_content_error(path, error))
                    }
                }
                Ok(_) => Err(BundleError::UnresolvedParent(path.to_path_buf(), error)),
                Err(error) => Err(BundleError::UnresolvedParent(path.to_path_buf(), error)),
            }
        }
    }
}

fn observe_bundle(lookup: ConfigLookup) -> Result<ObservedBundle, BundleError> {
    let explicit = bundle_override();
    let allow_legacy = explicit.is_none();
    let path = match explicit {
        Some(path) => {
            // An explicit list is independent of preference discovery. A full
            // refresh should still allow a failed settings lookup to recover.
            if matches!(lookup, ConfigLookup::Refresh) {
                let _ = resolved_config_dir(lookup);
            }
            path
        }
        None => resolved_config_dir(lookup)
            .map_err(BundleError::Location)?
            .join("plugins.list"),
    };
    let legacy = allow_legacy.then(|| legacy_config_dir().join("plugins.list"));
    observe_bundle_at(path, legacy.as_deref())
}

fn observe_bundle_at(path: PathBuf, legacy: Option<&Path>) -> Result<ObservedBundle, BundleError> {
    let mut contents = read_ui_bundle(&path)?;
    let mut from_legacy = false;
    // Follow the same precedence as migration without publishing anything.
    // A fresh installation commonly has no legacy directory at all.
    if let Some(old) = legacy.filter(|old| contents.is_none() && *old != path) {
        match fs::symlink_metadata(old) {
            Ok(_) => {
                contents = read_ui_bundle(old)?;
                from_legacy = contents.is_some();
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(bundle_content_error(old, e)),
        }
    }
    Ok(ObservedBundle {
        path,
        from_legacy,
        contents,
    })
}

/// Move a bundle written by an earlier version into the location herdr gives us.
///
/// Only ever copies into an empty slot — if a bundle already exists at the real location,
/// the legacy file is left alone and nothing is overwritten. Copy rather than move, so a
/// mistake here cannot lose the user's list.
fn migrate_legacy_bundle() -> io::Result<()> {
    // When the location was chosen explicitly, do not auto-populate it. That path is likely a
    // dotfiles repo, and silently writing a legacy list into it is not ours to do — `init` or
    // `add` will, when the user asks.
    if bundle_override().is_some() {
        return Ok(());
    }
    let current = bundle_path();
    let legacy = legacy_config_dir().join("plugins.list");
    migrate_legacy_bundle_at(&current, &legacy)
}

fn migrate_legacy_bundle_at(current: &Path, legacy: &Path) -> io::Result<()> {
    if current.exists() {
        return Ok(());
    }
    if legacy == current {
        return Ok(());
    }
    let body = match read_local_text(legacy, "legacy plugin list") {
        Ok(body) => body,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    ensure_parent(current)?;
    lockfile::publish_new_list(current, &body)?;
    println!(
        "moved your plugin list to the location herdr uses:\n  {} -> {}\n  (the old copy is \
         left in place; delete it when you are happy)",
        legacy.display(),
        current.display()
    );
    Ok(())
}

/// "owner/repo" or "owner/repo/subdir" -> "repo"
fn repo_leaf(spec: &str) -> String {
    let parts: Vec<&str> = spec.split('/').collect();
    if parts.len() >= 2 {
        parts[1].to_string()
    } else {
        spec.to_string()
    }
}

/// A bundle entry: `owner/repo[/subdir][@ref]`.
///
/// herdr's `plugin install` takes `--ref REF`, so pinning is native — the `@ref` suffix maps
/// straight onto it. No git-checkout management of our own is needed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Spec {
    /// `owner/repo[/subdir]` — what `install`/`uninstall` want as the positional arg.
    pub(crate) repo: String,
    /// Commit / tag / branch, if pinned.
    pub(crate) reference: Option<String>,
}

impl Spec {
    pub(crate) fn parse(line: &str) -> Spec {
        match line.split_once('@') {
            Some((repo, r)) if !repo.is_empty() && !r.is_empty() => Spec {
                repo: repo.trim().to_string(),
                reference: Some(r.trim().to_string()),
            },
            _ => Spec {
                repo: line.trim().to_string(),
                reference: None,
            },
        }
    }

    /// How it appears in the bundle/lockfile.
    pub(crate) fn display(&self) -> String {
        match &self.reference {
            Some(r) => format!("{}@{}", self.repo, r),
            None => self.repo.clone(),
        }
    }
}

/// Read specs without the legacy migration performed by `desired_plugins`.
///
/// This is deliberately fallible: a read-only check must not turn an unreadable list into an
/// apparently empty one.
fn read_specs(path: &Path) -> io::Result<Vec<Spec>> {
    let body = read_local_text(path, "plugin list")?;
    Ok(body
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| Spec::parse(&line))
        .collect())
}

/// Read the current bundle without the legacy migration performed by `desired_plugins`.
///
/// The workspace starter is a review workflow and must not edit the global list merely by
/// opening it. Commands that intentionally preserve the existing migration behaviour continue
/// to use `desired_plugins`.
pub(crate) fn read_bundle_specs() -> io::Result<Vec<Spec>> {
    read_specs(&bundle_path())
}

/// Read the configured list, falling back to the pre-config-dir location without migrating it.
///
/// Mutating commands use `desired_plugins`, which copies that legacy file on purpose. `check`
/// must preserve the legacy file and the current location byte-for-byte.
fn read_check_specs(current: &Path, legacy: Option<&Path>) -> io::Result<(Vec<Spec>, PathBuf)> {
    match read_specs(current) {
        Ok(specs) => Ok((specs, current.to_path_buf())),
        Err(current_error) if current_error.kind() == io::ErrorKind::NotFound => {
            let Some(legacy) = legacy else {
                return Err(current_error);
            };
            match read_specs(legacy) {
                Ok(specs) => Ok((specs, legacy.to_path_buf())),
                Err(legacy_error) if legacy_error.kind() == io::ErrorKind::NotFound => {
                    Err(current_error)
                }
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

/// One entry from `herdr plugin list --json`.
///
/// `Default` exists for tests: this grows a field whenever herdr exposes something new, and
/// without it every fixture in the suite needs editing for a field it does not care about.
#[derive(Debug, Clone, Default)]
pub(crate) struct Installed {
    pub(crate) plugin_id: String,
    pub(crate) name: String,
    pub(crate) enabled: bool,
    pub(crate) source_kind: String,
    /// The minimum herdr version declared by the plugin manifest.
    pub(crate) min_herdr_version: Option<HerdrVersion>,
    /// `owner/repo` rebuilt from `source.owner` + `source.repo`. herdr stores them as two
    /// separate fields, never as a joined slug, so this has to be assembled.
    pub(crate) slug: Option<String>,
    /// Source shape and structured attribution, independent of the lifecycle kind and slug.
    source_scope: plugin_trust::SourceScope,
    operation: Option<operation::Record>,
    /// Broadcast to every record: duplicate keys anywhere can hide a competing claim or ID.
    registry_duplicate_observed: bool,
    /// `source.installed_unix_ms` — when herdr fetched this. Compared against the
    /// marketplace's `pushedAt` to spot plugins that have moved since.
    pub(crate) installed_unix_ms: Option<u64>,
    /// `source.resolved_commit` — the exact commit herdr checked out. This is what makes a
    /// lockfile real: we can record what is actually installed, not merely what was asked for.
    pub(crate) resolved_commit: Option<String>,
    /// Evidence from the named field, never inferred from the operational matcher's leaves.
    source_url: plugin_trust::SourceUrl,
    /// Every string value inside `source`, as a fallback for source kinds we have not seen
    /// (e.g. a plain clone URL) so an unknown shape degrades to a match attempt, not a miss.
    source_values: Vec<String>,
    /// What this plugin can actually do, straight from its manifest. A distro that installs
    /// seven plugins has to answer "what did I just get" — and herdr already tells us.
    pub(crate) description: String,
    /// `(id, title)` for each action, invokable via `plugin action invoke`.
    pub(crate) actions: Vec<(String, String)>,
    /// `(id, title, placement)` for each pane the plugin can open.
    pub(crate) panes: Vec<(String, String, String)>,
    /// Event names that trigger this plugin on their own.
    pub(crate) events: Vec<String>,
}

/// How confident we are that an installed plugin is the bundle entry.
///
/// This distinction is the safety mechanism: `sync` may *skip installing* on a weak match
/// (worst case: a redundant install attempt), but `--prune` may only *uninstall* on a strong
/// one. Getting it wrong in the prune direction destroys a plugin the user wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Match {
    /// `source` names this exact repo — authoritative.
    Strong,
    /// Only the plugin's display name lines up with the repo leaf. Plausible, not proof:
    /// a plugin's `name` comes from its manifest and need not track its repo name.
    Weak,
    None,
}

impl Installed {
    pub(crate) fn matches(&self, spec: &Spec) -> Match {
        let want = spec.repo.to_lowercase();

        // Authoritative: herdr's own record of which repo this came from.
        if let Some(slug) = &self.slug {
            if slug.to_lowercase() == want {
                return Match::Strong;
            }
            // A bundle entry may name a subdir (`owner/repo/plugins/x`) while `source` records
            // only `owner/repo`. Same repo, so still authoritative.
            if want.starts_with(&format!("{}/", slug.to_lowercase())) {
                return Match::Strong;
            }
        }

        for v in &self.source_values {
            let v = v.to_lowercase();
            if v == want {
                return Match::Strong;
            }
            // Clone URLs: https://github.com/owner/repo(.git), git@github.com:owner/repo.git
            let trimmed = v.strip_suffix(".git").unwrap_or(&v);
            if trimmed.ends_with(&format!("/{}", want)) || trimmed.ends_with(&format!(":{}", want))
            {
                return Match::Strong;
            }
        }
        if self.name.to_lowercase() == repo_leaf(&spec.repo).to_lowercase() {
            return Match::Weak;
        }
        Match::None
    }
}

/// Whether an installed plugin actually honours its bundle entry's pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PinState {
    /// Not pinned, or installed at exactly the pinned commit.
    Satisfied,
    /// Pinned to a commit, but a different one is installed. `sync` must repair this.
    Drifted { have: String },
    /// Pinned to a tag or branch. herdr resolves those to a commit at install time and never
    /// reports the original ref back, so there is nothing local to compare against. Reported,
    /// not repaired — reinstalling on every sync just to be sure would be worse.
    Unverifiable,
}

/// Does this ref look like a commit id (possibly abbreviated) rather than a tag or branch?
fn is_commit_ref(r: &str) -> bool {
    r.len() >= 7 && r.chars().all(|c| c.is_ascii_hexdigit())
}

pub(crate) fn pin_state(spec: &Spec, installed: &Installed) -> PinState {
    let pin = match &spec.reference {
        Some(r) => r,
        None => return PinState::Satisfied,
    };
    if !is_commit_ref(pin) {
        return PinState::Unverifiable;
    }
    match &installed.resolved_commit {
        // A local link has no commit to compare; nothing to enforce.
        None => PinState::Unverifiable,
        Some(have) => {
            let (have_l, pin_l) = (have.to_lowercase(), pin.to_lowercase());
            if have_l == pin_l || have_l.starts_with(&pin_l) {
                PinState::Satisfied
            } else {
                PinState::Drifted { have: have.clone() }
            }
        }
    }
}

/// Collect every string leaf in a JSON value (used to flatten a `source` object).
fn collect_strings(v: &json::Value, out: &mut Vec<String>) {
    match v {
        json::Value::Str(s) => out.push(s.clone()),
        json::Value::Arr(a) => a.iter().for_each(|x| collect_strings(x, out)),
        json::Value::Obj(m) => m.values().for_each(|x| collect_strings(x, out)),
        _ => {}
    }
}

fn valid_dispatch_id(id: &str) -> bool {
    !id.is_empty()
        && !id.starts_with('-')
        && !matches!(id, "." | "..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub(crate) fn parse_plugin_list(stdout: &str) -> Result<Vec<Installed>, String> {
    let (v, registry_duplicate_observed) = json::parse_with_duplicates(stdout.trim())
        .map_err(|e| format!("could not parse JSON: {}", e))?;
    let Some(json::Value::Arr(plugins)) =
        v.into_field("result").and_then(|r| r.into_field("plugins"))
    else {
        return Err("no `result.plugins` array in output".into());
    };

    Ok(plugins
        .into_iter()
        .map(|p| {
            let source = p.get("source");
            let mut source_values = Vec::new();
            if let Some(src) = source {
                collect_strings(src, &mut source_values);
            }
            let source_kind = source
                .and_then(|s| s.str_field("kind"))
                .unwrap_or("unknown");
            let owner = source.and_then(|s| s.get("owner"));
            let repo = source.and_then(|s| s.get("repo"));
            let slug = match (
                owner.and_then(json::Value::as_str),
                repo.and_then(json::Value::as_str),
            ) {
                (Some(o), Some(r)) => Some(format!("{}/{}", o, r)),
                _ => None,
            };
            Installed {
                plugin_id: p.str_field("plugin_id").unwrap_or_default().to_string(),
                name: p.str_field("name").unwrap_or_default().to_string(),
                enabled: p.get("enabled").and_then(|e| e.as_bool()).unwrap_or(true),
                source_kind: source_kind.to_string(),
                min_herdr_version: p
                    .str_field("min_herdr_version")
                    .and_then(HerdrVersion::parse),
                description: p.str_field("description").unwrap_or_default().to_string(),
                actions: p
                    .get("actions")
                    .and_then(|a| a.as_array())
                    .map(|a| {
                        a.iter()
                            .filter(|x| runs_here(x))
                            .map(|x| {
                                (
                                    x.str_field("id").unwrap_or_default().to_string(),
                                    x.str_field("title").unwrap_or_default().to_string(),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                panes: p
                    .get("panes")
                    .and_then(|a| a.as_array())
                    .map(|a| {
                        a.iter()
                            .filter(|x| runs_here(x))
                            .map(|x| {
                                (
                                    x.str_field("id").unwrap_or_default().to_string(),
                                    x.str_field("title").unwrap_or_default().to_string(),
                                    x.str_field("placement").unwrap_or_default().to_string(),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                events: p
                    .get("events")
                    .and_then(|a| a.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.str_field("on").map(|s| s.to_string()))
                            .collect()
                    })
                    .unwrap_or_default(),
                installed_unix_ms: p
                    .path(&["source", "installed_unix_ms"])
                    .and_then(|v| match v {
                        json::Value::Num(n) if *n >= 0.0 => Some(*n as u64),
                        _ => None,
                    }),
                slug,
                source_scope: plugin_trust::SourceScope::from_source(source),
                registry_duplicate_observed,
                resolved_commit: p
                    .path(&["source", "resolved_commit"])
                    .and_then(|c| c.as_str())
                    .map(|s| s.to_string()),
                source_url: plugin_trust::SourceUrl::from_field(p.path(&["source", "url"])),
                operation: operation::Record::capture(p),
                source_values,
            }
        })
        .collect())
}

/// Snapshot the installed set via `plugin list --json`.
pub(crate) fn installed_plugins() -> Result<Vec<Installed>, String> {
    match herdr_output::capture(&herdr_bin(), &["plugin", "list", "--json"]) {
        Ok((status, out, _)) if status.success() => {
            // Lossy decoding could make distinct paths or commands compare equal.
            parse_plugin_list(std::str::from_utf8(&out).map_err(|_| "plugin list is not UTF-8")?)
        }
        Ok((_, _, err)) => Err(format!(
            "`herdr plugin list` failed: {}",
            String::from_utf8_lossy(&err).trim()
        )),
        Err(e) => Err(format!("could not run herdr: {}", e)),
    }
}

// ---------------------------------------------------------------------------
// commands
// ---------------------------------------------------------------------------

/// Print a command's raw output between markers, so nothing is summarised away.
fn dump_block(out: &str, err: &str) {
    println!("---- raw output start ----");
    print!("{}", out);
    if !out.is_empty() && !out.ends_with('\n') {
        println!();
    }
    if !err.trim().is_empty() {
        println!("(stderr) {}", err.trim());
    }
    println!("---- raw output end ----");
}

/// The make-or-break check: can a plugin drive the herdr CLI, and what does
/// `plugin list` actually print? Run this first, on a machine with herdr.
fn cmd_probe(raw: bool) -> io::Result<()> {
    println!("herdr-lazy probe — verifying the plugin <-> herdr CLI bridge\n");
    println!("HERDR_BIN_PATH = {}", herdr_bin());
    println!("config dir     = {}", config_dir().display());
    println!(
        "  (from {})",
        if env::var("HERDR_PLUGIN_CONFIG_DIR").is_ok() {
            "HERDR_PLUGIN_CONFIG_DIR"
        } else {
            "`herdr plugin config-dir`, or the legacy default if herdr is unreachable"
        }
    );
    println!(
        "bundle         = {} {}",
        bundle_path().display(),
        file_note(&bundle_path())
    );
    println!(
        "lock           = {} {}",
        lock_path().display(),
        file_note(&lock_path())
    );
    println!();

    // 1. Can we reach the herdr binary at all?
    let version = match run_herdr_response(&["--version"]) {
        Ok((ok, out, err)) => {
            println!("[herdr --version] success={} {}", ok, out.trim());
            if !err.trim().is_empty() {
                println!("  stderr: {}", err.trim());
            }
            ok
        }
        Err(e) => {
            println!("[herdr --version] could not launch: {}", e);
            println!("\nVERDICT: cannot invoke herdr. Set HERDR_BIN_PATH or run inside herdr.");
            return Ok(());
        }
    };

    // 2. What does `plugin` actually expose?
    //
    // The verbatim help used to print here always. It earned that when the CLI surface was
    // unknown — grepping it for keywords had already hidden `list --json` and `install --ref`
    // once, and nearly cost a whole hand-rolled pinning layer. The surface is known now, so it
    // moves behind `--raw`: probe is the command someone runs to file a bug, and burying the
    // paths under a page of help text makes that report harder to write, not easier.
    let help = match run_herdr_response(&["plugin", "--help"]) {
        Ok((ok, out, err)) => {
            println!("[herdr plugin --help] success={}", ok);
            if raw {
                dump_block(&out, &err);
            }
            ok
        }
        Err(e) => {
            println!("[herdr plugin --help] could not run: {}", e);
            false
        }
    };

    // 3. The list format `sync` parses. `--json` is the contract.
    let list = match run_herdr_response(&["plugin", "list", "--json"]) {
        Ok((ok, out, err)) => {
            println!(
                "[herdr plugin list --json] success={} {}",
                ok,
                plugin_summary(&out)
            );
            if raw {
                dump_block(&out, &err);
            }
            ok
        }
        Err(e) => {
            println!("[herdr plugin list --json] could not run: {}", e);
            false
        }
    };

    if raw {
        match run_herdr_response(&["plugin", "list"]) {
            Ok((ok, out, err)) => {
                println!("[herdr plugin list] (human, for comparison) success={}", ok);
                dump_block(&out, &err);
            }
            Err(e) => println!("[herdr plugin list] could not run: {}", e),
        }
    }

    println!();
    if version && help && list {
        println!("VERDICT: the bridge works.");
    } else {
        println!("VERDICT: something above failed — the lines marked success=false are the ones to report.");
    }
    if !raw {
        println!("(`probe --raw` adds the full payloads, which is what a bug report may want.)");
    }
    Ok(())
}

/// `(4 entries)` / `(missing)` — enough to tell a working setup from an empty one at a glance.
fn file_note(p: &Path) -> String {
    if !p.exists() {
        return "(missing)".to_string();
    }
    format!("({} entries)", read_lines(p).len())
}

/// What `plugin list --json` amounts to, instead of the ~140 KB it takes to say it.
fn plugin_summary(stdout: &str) -> String {
    match parse_plugin_list(stdout) {
        Ok(ps) => {
            let github = ps.iter().filter(|p| p.slug.is_some()).count();
            format!("({} plugins, {} from github)", ps.len(), github)
        }
        Err(e) => format!("(could not be parsed: {})", e),
    }
}

/// Parse `--extras a,b` or `--extras=a,b` (repeatable) into a list of extra ids.
fn extras_arg(rest: &[&str]) -> Vec<String> {
    let split = |v: &str| {
        v.split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
    };
    let mut out = Vec::new();
    let mut i = 0;
    while i < rest.len() {
        if let Some(v) = rest[i].strip_prefix("--extras=") {
            out.extend(split(v));
        } else if rest[i] == "--extras" {
            if let Some(v) = rest.get(i + 1) {
                out.extend(split(v));
                i += 1;
            }
        }
        i += 1;
    }
    out
}

/// Parse `--from owner/repo` or `--from=owner/repo`.
fn from_arg<'a>(rest: &[&'a str]) -> Option<&'a str> {
    for (i, a) in rest.iter().enumerate() {
        if let Some(v) = a.strip_prefix("--from=") {
            return (!v.is_empty()).then_some(v);
        }
        if *a == "--from" {
            return rest.get(i + 1).copied().filter(|v| !v.starts_with("--"));
        }
    }
    None
}

/// The list `init` writes: the curated defaults, then any chosen extras under their comments.
///
/// A function rather than inline, because the first-run bootstrap writes the same file. A new
/// machine and an explicit `init` must produce the same list, or "it worked on my laptop"
/// becomes a real answer.
fn default_bundle_body(chosen: &[extras::Extra]) -> String {
    let mut body = String::new();
    body.push_str("# herdr-lazy bundle — your declarative plugin set.\n");
    body.push_str("# One `owner/repo` per line. `#` starts a comment.\n");
    body.push_str("# Curated defaults below; edit to taste, then run `herdr-lazy sync`.\n\n");
    for d in DEFAULT_BUNDLE {
        body.push_str(d);
        body.push('\n');
    }

    // Each extra's plugins go under a comment naming it, skipping anything the defaults already
    // cover so a plugin is never listed twice.
    let mut seen: Vec<String> = DEFAULT_BUNDLE.iter().map(|s| s.to_string()).collect();
    for e in chosen {
        let fresh: Vec<&String> = e.plugins.iter().filter(|pl| !seen.contains(pl)).collect();
        if fresh.is_empty() {
            continue;
        }
        body.push('\n');
        body.push_str(&e.header());
        body.push('\n');
        for pl in fresh {
            body.push_str(pl);
            body.push('\n');
            seen.push(pl.clone());
        }
    }
    body
}

fn append_extras_to_body(mut body: String, chosen: &[extras::Extra]) -> String {
    let mut entries: Vec<String> = body
        .lines()
        .filter(|line| is_entry_line(line))
        .map(|line| line.trim().to_string())
        .collect();
    for extra in chosen {
        let fresh = fresh_plugins(extra, &entries);
        if fresh.is_empty() {
            continue;
        }
        if !body.is_empty() {
            if !body.ends_with('\n') {
                body.push('\n');
            }
            body.push('\n');
        }
        body.push_str(&extra.header());
        body.push('\n');
        for plugin in &fresh {
            body.push_str(plugin);
            body.push('\n');
        }
        entries.extend(fresh);
    }
    body
}

/// A line that declares a plugin, as opposed to a comment or a blank.
fn is_entry_line(l: &str) -> bool {
    let l = l.trim();
    !l.is_empty() && !l.starts_with('#')
}

/// `owner/repo`, optionally with a subdirectory — and nothing that looks like prose or markup.
///
/// This is the check that stops a fetched HTML error page, or a file that happens to live at
/// that path and is not a plugin list, from being written over someone's list.
pub(crate) fn looks_like_entry(l: &str) -> bool {
    let spec = Spec::parse(l);
    let repo = &spec.repo;
    !repo.is_empty()
        && repo.contains('/')
        && !repo.starts_with('/')
        && !repo.starts_with('-')
        && !repo.ends_with('/')
        && !repo
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
        && repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-/".contains(c))
        && spec.reference.as_deref().map_or(true, |reference| {
            !reference.is_empty()
                && !reference
                    .chars()
                    .any(|c| c.is_whitespace() || c.is_control())
        })
}

/// Fetch someone else's `plugins.list`: the file as written, and the entries in it.
///
/// Both callers need both halves — `init --from` writes the file verbatim so its comments
/// survive, while the pane shows one row per entry and lets you take some of them. Validating
/// once, here, is what stops a fetched HTML error page reaching either of them.
pub(crate) fn fetch_list(spec: &str) -> Result<(String, Vec<String>), String> {
    let s = Spec::parse(spec);
    if !looks_like_entry(&s.repo) || s.repo.matches('/').count() != 1 {
        return Err(format!(
            "`{}` is not an owner/repo (optionally owner/repo@ref)",
            spec
        ));
    }
    let body =
        github::raw_file(&s.repo, s.reference.as_deref(), "plugins.list").ok_or_else(|| {
            format!(
                "could not read plugins.list from {} — is there one at the repository root?",
                spec
            )
        })?;

    let entries: Vec<String> = body
        .lines()
        .filter(|l| is_entry_line(l))
        .map(|l| l.trim().to_string())
        .collect();
    if entries.is_empty() {
        return Err(format!("{} has a plugins.list, but it lists nothing", spec));
    }
    if let Some(bad) = entries.iter().find(|l| !looks_like_entry(l)) {
        return Err(format!(
            "{} does not look like a plugin list — found `{}`",
            spec, bad
        ));
    }
    Ok((body, entries))
}

/// Fetch someone else's `plugins.list` and return what to write.
///
/// A copy, deliberately: nothing records where it came from except a comment, there is no
/// upstream to track and no update channel. Adopting a list must not make the manager depend
/// on someone else's opinion — that is the whole difference between a starter and a
/// subscription.
///
/// The lockfile is not adopted with it. Taking someone's list means the same plugins; taking
/// their lock would mean the same commits, which is a far stronger claim to place in a
/// stranger's hands. If that is ever wanted it should be asked for separately.
fn adopt_body(spec: &str) -> Result<String, String> {
    let (body, _) = fetch_list(spec)?;

    // Provenance as a comment, not as state: it tells a reader where this came from without
    // creating anything the tool has to keep in step.
    let mut out = format!(
        "# adopted from {} — a copy, not a subscription. Edit it freely.\n\n",
        spec
    );
    out.push_str(&body);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

fn cmd_init(
    force: bool,
    extra_ids: &[String],
    from: Option<&str>,
    dry_run: bool,
) -> io::Result<()> {
    let p = bundle_path();
    if p.exists() && !force {
        println!(
            "bundle already exists: {} (use `init --force` to overwrite)",
            p.display()
        );
        return Ok(());
    }

    // Resolve requested extras before writing anything, so an unknown id fails fast rather than
    // leaving a half-written bundle.
    let mut chosen = Vec::new();
    let mut unknown = Vec::new();
    for id in extra_ids {
        match extras::find(id) {
            Some(e) => chosen.push(e),
            None => unknown.push(id.as_str()),
        }
    }
    if !unknown.is_empty() {
        let known: Vec<String> = extras::all().iter().map(|e| e.id.clone()).collect();
        eprintln!("unknown extra(s): {}", unknown.join(", "));
        eprintln!("available: {} (see `herdr-lazy extras`)", known.join(", "));
        return Ok(());
    }

    // Someone else's list, if asked for — resolved before writing, so a repo that has no list
    // leaves the existing one alone rather than replacing it with the defaults.
    let adopted = match from {
        Some(spec) => match adopt_body(spec) {
            Ok(body) => Some((spec.to_string(), body)),
            Err(msg) => {
                eprintln!("{}", msg);
                return Ok(());
            }
        },
        None => None,
    };

    let base = match &adopted {
        Some((_, body)) => body.clone(),
        None => default_bundle_body(&chosen),
    };
    let proposal = if adopted.is_some() {
        append_extras_to_body(base, &chosen)
    } else {
        base
    };
    // Preview the same complete proposal that a real invocation would write.
    if dry_run {
        print!("{}", proposal);
        return Ok(());
    }
    ensure_parent(&p)?;
    write_local_text(&p, &proposal, "plugin list")?;
    match &adopted {
        Some((spec, body)) => {
            let n = body.lines().filter(|l| is_entry_line(l)).count();
            println!("adopted {} plugin(s) from {} -> {}", n, spec, p.display());
            println!("it is your list now — no link back to {}.", spec);
        }
        None => println!("wrote curated default bundle -> {}", p.display()),
    }
    if !chosen.is_empty() {
        println!("with extras:");
        for e in &chosen {
            println!("  {} — {}", e.id, e.description);
        }
    }
    println!("edit it if you like, then run `herdr-lazy sync`.");
    Ok(())
}

/// List the opt-in extras, grouped by category.
fn cmd_extras() -> io::Result<()> {
    let all = extras::all();
    if all.is_empty() {
        println!("no extras are defined.");
        return Ok(());
    }
    println!("opt-in extras — add with `herdr-lazy init --extras <id,…>`:\n");
    // Categories in first-seen order; a plain Vec is enough for a handful of entries.
    let mut categories: Vec<String> = Vec::new();
    for e in &all {
        if !categories.iter().any(|c| c == &e.category) {
            categories.push(e.category.clone());
        }
    }
    for cat in &categories {
        println!("{}:", cat);
        for e in all.iter().filter(|e| &e.category == cat) {
            // Yours are marked. "Reviewed and shipped with the tool" and "a file I wrote last
            // Tuesday" are different claims, and the menu should not blur them.
            let mark = if e.source == extras::Source::Local {
                " (yours)"
            } else {
                ""
            };
            println!("  {:<12} {}{}", e.id, e.description, mark);
        }
        println!();
    }

    // Shadowing is allowed — it is your file — but never silent.
    let (local, problems) = extras::local();
    for e in &local {
        if extras::is_bundled(&e.id) {
            println!(
                "note: your `{}` replaces the bundled extra of that name.",
                e.id
            );
        }
    }
    for p in &problems {
        eprintln!("skipped {}", p);
    }
    if local.is_empty() && problems.is_empty() {
        println!(
            "write your own: drop `<id>.list` in {}",
            extras::local_dir().display()
        );
    }
    Ok(())
}

/// The repository a list entry lives in. `owner/repo/plugins/wm` is hosted by `owner/repo`,
/// and asking about the subdirectory would report a perfectly healthy plugin as missing.
fn repo_root(repo: &str) -> String {
    repo.split('/').take(2).collect::<Vec<_>>().join("/")
}

/// `doctor` — check that every entry in the list still resolves.
///
/// A repository that no longer exists is the one thing about a decaying herd that needs no
/// judgement: copy the list to a new machine, `sync`, and the install fails. The list has
/// stopped being reproducible, and nothing else says so until the day it matters.
///
/// Facts only. Nothing is removed from the list and nothing is uninstalled — a plugin already
/// installed keeps working, and the entry may be worth keeping while a replacement is chosen.
fn cmd_doctor() -> io::Result<()> {
    let desired = desired_plugins_result()?;
    if desired.is_empty() {
        println!(
            "no plugin list at {} — nothing to check.",
            bundle_path().display()
        );
        return Ok(());
    }

    let mut gone = Vec::new();
    let mut unknown = Vec::new();
    let mut ok = 0;
    for line in &desired {
        let repo = Spec::parse(line).repo;
        match github::repo_exists(&repo_root(&repo)) {
            Some(true) => ok += 1,
            // "not found", not "deleted": a repository made private looks exactly the same from
            // outside, and reporting a conclusion nobody verified would be worse than useless.
            Some(false) => gone.push(repo),
            None => unknown.push(repo),
        }
    }

    println!(
        "{} plugin(s) · {} resolve · {} not found{}",
        desired.len(),
        ok,
        gone.len(),
        if unknown.is_empty() {
            String::new()
        } else {
            format!(" · {} could not be checked", unknown.len())
        }
    );
    for r in &gone {
        println!("  {} — repository not found", r);
    }
    for r in &unknown {
        println!("  {} — could not be checked (no network?)", r);
    }
    if !gone.is_empty() {
        println!(
            "\nAn entry that cannot be fetched will fail on a machine that does not have it \
             installed.\nIt may have been renamed and left no redirect, or made private."
        );
    }
    Ok(())
}

fn cmd_list() -> io::Result<()> {
    migrate_legacy_bundle()?;
    let path = bundle_path();
    let desired = match read_specs(&path) {
        Ok(specs) => specs,
        Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    if desired.is_empty() {
        println!(
            "no plugin list at {} — run `herdr-lazy init`.",
            path.display()
        );
        return Ok(());
    }
    println!("desired plugins ({}):", desired.len());
    for d in &desired {
        println!("  - {}", d.display());
    }
    Ok(())
}

/// Converge the installed plugin set to the bundle.
/// Converge the installed plugin set to the list.
///
/// `targets` restricts the work to named `owner/repo` entries; empty means everything. The
/// lock is only rewritten on a full run — a targeted sync is a partial view of the world, and
/// writing the lock from it would drop every entry it did not look at.
/// Read a lockfile as a set of specs, preserving I/O errors for callers that need to explain
/// whether the file is missing or inaccessible.
fn lock_specs_from(path: &Path, previous: bool) -> io::Result<Vec<Spec>> {
    let body = lockfile::read_text(path, previous)?;
    Ok(body
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(Spec::parse)
        .collect())
}

/// Put the machine back into the state a lockfile records.
///
/// `sync` converges to the *list*, which may float; `restore` converges to the *lock*, which
/// does not. That is the difference between "the plugins I asked for" and "the exact commits
/// that were installed when this lock was written" — and it is what makes a lock copied from
/// another machine actually usable, rather than something you paste into the list by hand.
///
fn print_missing_lock(path: &Path, previous: bool) {
    if previous {
        println!(
            "no previous lockfile at {} — run `herdr-lazy sync` after creating a lockfile first.",
            path.display()
        );
    } else {
        println!(
            "no lockfile at {} — run `herdr-lazy sync` first, or copy one from another machine.",
            path.display()
        );
    }
}

/// Deliberately does not rewrite the lock: it is the input here, not the output. The optional
/// installed snapshot exists only so the restore path can be tested without launching herdr.
fn restore_from_lock(
    path: &Path,
    targets: &[&str],
    previous: bool,
    installed: Option<Vec<Installed>>,
) -> io::Result<()> {
    let display_path = if previous {
        lock_history_beside(path, 1)
    } else {
        path.to_owned()
    };
    let all = match lock_specs_from(path, previous) {
        Ok(all) if !all.is_empty() => all,
        Ok(_) => {
            print_missing_lock(&display_path, previous);
            return Ok(());
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            print_missing_lock(&display_path, previous);
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    if previous {
        println!(
            "restoring from previous lockfile -> {}",
            display_path.display()
        );
    }
    restore_lock_specs(&all, targets, installed)
}

fn restore_lock_specs(
    all: &[Spec],
    targets: &[&str],
    installed: Option<Vec<Installed>>,
) -> io::Result<()> {
    if all.is_empty() {
        return Ok(());
    }
    let unpinned = all.iter().filter(|s| s.reference.is_none()).count();
    if unpinned > 0 {
        println!(
            "note: {}/{} lock entries have no commit; those are installed at whatever the \
             default branch points to now.",
            unpinned,
            all.len()
        );
    }
    match installed {
        Some(installed) => converge_with_installed(all, targets, false, false, installed),
        None => converge(all, targets, false, false),
    }
}

pub(crate) fn cmd_restore(targets: &[&str]) -> io::Result<()> {
    let path = lock_path();
    restore_from_lock(&path, targets, false, None)
}

/// Converge to the newest saved lockfile without changing the active lock.
///
/// The active lock remains the source of truth for an ordinary `restore`; this variant is an
/// escape hatch for undoing a recent sync. Keeping the active file untouched also means the
/// user can inspect the result and choose whether to make the rollback permanent.
fn cmd_restore_previous(targets: &[&str]) -> io::Result<()> {
    restore_from_lock(&lock_path(), targets, true, None)
}

pub(crate) fn cmd_sync(prune: bool, targets: &[&str]) -> io::Result<()> {
    let all: Vec<Spec> = desired_plugins_result()?
        .iter()
        .map(|l| Spec::parse(l))
        .collect();
    if all.is_empty() {
        println!(
            "no plugin list at {} — run `herdr-lazy init` first.",
            bundle_path().display()
        );
        return Ok(());
    }
    converge(&all, targets, prune, true)
}

/// Converge an explicit selection into its own lockfile.
///
/// The workspace starter uses this instead of going through the global bundle path. Keeping the
/// lock destination an argument makes it impossible for a profile action to accidentally write
/// the global lockfile.
pub(crate) fn sync_specs_to_lock(specs: &[Spec], lock_destination: &Path) -> io::Result<()> {
    converge_to(specs, &[], false, Some(lock_destination))
}

/// Sync a workspace profile without changing the global list or using the global lockfile.
///
/// Re-read the profile at the moment of action. The pane may have been open while somebody
/// edited the project file, and a malformed replacement must fail closed instead of falling
/// back to an empty desired set.
pub(crate) fn cmd_sync_profile(profile: &profile::WorkspaceProfile) -> io::Result<()> {
    let current = profile::discover_at(&profile.root).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("workspace profile is no longer valid: {}", error),
        )
    })?;
    let Some(current) = current else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "workspace profile was removed before sync",
        ));
    };
    if current.specs.is_empty() {
        println!(
            "workspace profile at {} has no plugin entries — nothing to sync.",
            current.list_path.display()
        );
        return Ok(());
    }
    converge_to(&current.specs, &[], false, Some(&current.lock_path))
}

/// Restore the exact versions recorded by a workspace profile lockfile.
pub(crate) fn cmd_restore_profile(profile: &profile::WorkspaceProfile) -> io::Result<()> {
    let current = profile::discover_with_lock_at(&profile.root).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("workspace profile is no longer valid: {}", error),
        )
    })?;
    let Some((current, lock_specs)) = current else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "workspace profile was removed before restore",
        ));
    };
    match current.lock_status {
        profile::LockStatus::Ready(_) => restore_lock_specs(&lock_specs, &[], None),
        profile::LockStatus::Missing => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "no workspace profile lockfile at {}",
                current.lock_path.display()
            ),
        )),
        profile::LockStatus::Invalid(error) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("workspace profile lockfile is invalid: {}", error),
        )),
    }
}

fn matched_installed<'a>(
    spec: &Spec,
    installed: &'a [Installed],
) -> Option<(&'a Installed, Match)> {
    installed
        .iter()
        .map(|p| (p, p.matches(spec)))
        .filter(|(_, m)| *m != Match::None)
        .max_by_key(|(_, m)| (*m == Match::Strong) as u8)
}

/// What `sync` would have to do, without doing any of it.
///
/// Returns the bundle entries that are missing or drifted — the ones a converge would act on.
/// Used by `startup`, which must decide whether there is anything to do before making any
/// noise or touching the network.
fn pending_work(all: &[Spec], installed: &[Installed]) -> Vec<Spec> {
    all.iter()
        .filter(|spec| {
            match matched_installed(spec, installed) {
                None => true, // not installed
                Some((p, _)) => matches!(pin_state(spec, p), PinState::Drifted { .. }),
            }
        })
        .cloned()
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum UpdateStatus {
    NotApplicable,
    Current,
    MaybeAvailable,
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq)]
struct CheckItem {
    spec: Spec,
    missing: bool,
    drifted: Option<String>,
    pin_unverifiable: bool,
    disabled: bool,
    weak_match: bool,
    update: UpdateStatus,
    maintenance: registry::MaintenanceStatus,
}

impl CheckItem {
    fn uncertain(&self) -> bool {
        self.weak_match
            || self.pin_unverifiable
            || matches!(self.update, UpdateStatus::Unknown(_))
            || matches!(self.maintenance, registry::MaintenanceStatus::Unknown(_))
    }

    fn healthy(&self) -> bool {
        !self.missing
            && self.drifted.is_none()
            && !self.pin_unverifiable
            && !self.disabled
            && !self.weak_match
            && matches!(
                self.update,
                UpdateStatus::Current | UpdateStatus::NotApplicable
            )
            && !matches!(self.maintenance, registry::MaintenanceStatus::Unknown(_))
    }
}

fn json_string(value: &str) -> String {
    let mut out = String::from("\"");
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn check_item_json(item: &CheckItem) -> String {
    let drifted = item
        .drifted
        .as_deref()
        .map(json_string)
        .unwrap_or_else(|| "null".to_string());
    let update = match &item.update {
        UpdateStatus::NotApplicable => "{\"status\":\"not_applicable\"}".to_string(),
        UpdateStatus::Current => "{\"status\":\"current\"}".to_string(),
        UpdateStatus::MaybeAvailable => "{\"status\":\"maybe_available\"}".to_string(),
        UpdateStatus::Unknown(reason) => format!(
            "{{\"status\":\"unknown\",\"reason\":{}}}",
            json_string(reason)
        ),
    };
    let maintenance = match &item.maintenance {
        registry::MaintenanceStatus::Known { age, quiet } => format!(
            "{{\"status\":\"known\",\"age\":{},\"quiet\":{}}}",
            json_string(age),
            quiet
        ),
        registry::MaintenanceStatus::Unknown(reason) => format!(
            "{{\"status\":\"unknown\",\"reason\":{}}}",
            json_string(reason)
        ),
    };
    format!(
        "{{\"spec\":{},\"missing\":{},\"drifted\":{},\"pin_unverifiable\":{},\"disabled\":{},\"weak_match\":{},\"update\":{},\"maintenance\":{}}}",
        json_string(&item.spec.display()), item.missing, drifted, item.pin_unverifiable,
        item.disabled, item.weak_match, update, maintenance
    )
}

fn unlisted_plugins<'a>(desired: &[Spec], installed: &'a [Installed]) -> Vec<&'a Installed> {
    installed
        .iter()
        .filter(|plugin| {
            !desired
                .iter()
                .any(|spec| plugin.matches(spec) == Match::Strong)
        })
        .collect()
}

fn print_check_json(items: &[CheckItem], unlisted: &[&Installed]) {
    let entries = items
        .iter()
        .map(check_item_json)
        .collect::<Vec<_>>()
        .join(",");
    let extra =
        unlisted
            .iter()
            .map(|plugin| {
                format!(
        "{{\"plugin_id\":{},\"name\":{},\"source_kind\":{},\"slug\":{},\"enabled\":{}}}",
        json_string(&plugin.plugin_id), json_string(&plugin.name),
        json_string(&plugin.source_kind),
        plugin.slug.as_deref().map(json_string).unwrap_or_else(|| "null".to_string()),
        plugin.enabled
    )
            })
            .collect::<Vec<_>>()
            .join(",");
    println!(
        "{{\"plugins\":[{}],\"installed_not_listed\":[{}]}}",
        entries, extra
    );
}

fn print_check_error_json(message: &str) {
    println!(
        "{{\"status\":\"unknown\",\"error\":{}}}",
        json_string(message)
    );
}

fn market_entry_for<'a>(
    spec: &Spec,
    installed: Option<&Installed>,
    market: &'a [registry::Entry],
) -> Option<&'a registry::Entry> {
    if let Some(slug) = installed.and_then(|plugin| plugin.slug.as_deref()) {
        return market
            .iter()
            .find(|entry| entry.full_name.eq_ignore_ascii_case(slug));
    }

    let repo = repo_root(&spec.repo);
    market
        .iter()
        .find(|entry| entry.full_name.eq_ignore_ascii_case(&repo))
}

fn maintenance_status_for(
    spec: &Spec,
    installed: Option<&Installed>,
    market: &[registry::Entry],
    market_confident: bool,
    today: i64,
) -> registry::MaintenanceStatus {
    if !market_confident {
        return registry::MaintenanceStatus::Unknown(
            "marketplace data is stale or unavailable".to_string(),
        );
    }
    let Some(entry) = market_entry_for(spec, installed, market) else {
        return registry::MaintenanceStatus::Unknown(
            "repository is not in the marketplace".to_string(),
        );
    };
    registry::maintenance_status(&entry.pushed_at, today)
}

fn update_status(
    spec: &Spec,
    installed: &Installed,
    match_kind: Match,
    market: &[registry::Entry],
    market_confident: bool,
) -> UpdateStatus {
    // A pin deliberately opts out of tracking the marketplace's moving default branch.
    if spec.reference.is_some() || match_kind == Match::Weak {
        return UpdateStatus::NotApplicable;
    }
    if !market_confident {
        return UpdateStatus::Unknown("marketplace data is stale or unavailable".to_string());
    }

    // A strong match is enough to use the bundle's repository as a fallback for source shapes
    // that do not expose a joined slug (for example, a clone URL).
    let Some(entry) = market_entry_for(spec, Some(installed), market) else {
        return UpdateStatus::Unknown("repository is not in the marketplace".to_string());
    };
    let Some(installed_at) = installed.installed_unix_ms else {
        return UpdateStatus::Unknown("install time is unavailable".to_string());
    };

    match registry::push_status(&entry.pushed_at, installed_at) {
        Some(true) => UpdateStatus::MaybeAvailable,
        Some(false) => UpdateStatus::Current,
        None => UpdateStatus::Unknown("marketplace push date is invalid".to_string()),
    }
}

fn check_items(
    desired: &[Spec],
    installed: &[Installed],
    market: &[registry::Entry],
    market_confident: bool,
) -> Vec<CheckItem> {
    check_items_at(
        desired,
        installed,
        market,
        market_confident,
        registry::today_days(),
    )
}

fn check_items_at(
    desired: &[Spec],
    installed: &[Installed],
    market: &[registry::Entry],
    market_confident: bool,
    today: i64,
) -> Vec<CheckItem> {
    desired
        .iter()
        .map(|spec| {
            let Some((plugin, match_kind)) = matched_installed(spec, installed) else {
                return CheckItem {
                    spec: spec.clone(),
                    missing: true,
                    drifted: None,
                    pin_unverifiable: false,
                    disabled: false,
                    weak_match: false,
                    update: UpdateStatus::NotApplicable,
                    maintenance: maintenance_status_for(
                        spec,
                        None,
                        market,
                        market_confident,
                        today,
                    ),
                };
            };

            // A weak name-only match is not enough evidence to call a pin drifted. Keep that
            // identity uncertainty visible instead of producing a false repair recommendation.
            let pin = if match_kind == Match::Weak {
                if spec.reference.is_some() {
                    PinState::Unverifiable
                } else {
                    PinState::Satisfied
                }
            } else {
                pin_state(spec, plugin)
            };
            let (drifted, pin_unverifiable) = match pin {
                PinState::Drifted { have } => (Some(have), false),
                PinState::Unverifiable => (None, true),
                PinState::Satisfied => (None, false),
            };

            CheckItem {
                spec: spec.clone(),
                missing: false,
                drifted,
                pin_unverifiable,
                disabled: !plugin.enabled,
                weak_match: match_kind == Match::Weak,
                update: update_status(spec, plugin, match_kind, market, market_confident),
                maintenance: maintenance_status_for(
                    spec,
                    Some(plugin),
                    market,
                    market_confident,
                    today,
                ),
            }
        })
        .collect()
}

fn print_check_item(item: &CheckItem) {
    let mut findings = Vec::new();
    if item.missing {
        findings.push("not installed".to_string());
    } else {
        if item.weak_match {
            findings.push(
                "installed match is by name only; repository identity is uncertain".to_string(),
            );
        }
        if let Some(have) = &item.drifted {
            findings.push(format!("pin drifted (installed at {})", short(have)));
        }
        if item.pin_unverifiable {
            findings
                .push("pin is not verifiable locally (tag/branch or missing commit)".to_string());
        }
        if item.disabled {
            findings.push("installed but disabled".to_string());
        }
        match &item.update {
            UpdateStatus::MaybeAvailable => {
                findings.push("may have updates; run herdr-lazy update".to_string());
            }
            UpdateStatus::Unknown(reason) => {
                findings.push(format!("update status unknown: {}", reason));
            }
            UpdateStatus::NotApplicable | UpdateStatus::Current => {}
        }

        if findings.is_empty() {
            findings.push(if item.spec.reference.is_some() {
                "installed and pin is satisfied".to_string()
            } else {
                "installed and current".to_string()
            });
        }
    }

    match &item.maintenance {
        registry::MaintenanceStatus::Known { age, quiet } => {
            findings.push(if *quiet {
                format!("quiet: last pushed {} ago", age)
            } else {
                format!("last pushed {} ago", age)
            });
        }
        registry::MaintenanceStatus::Unknown(reason) => {
            findings.push(format!("maintenance status unknown: {}", reason));
        }
    }

    let marker = if item.missing || item.drifted.is_some() || item.disabled {
        "!"
    } else if matches!(item.update, UpdateStatus::MaybeAvailable) {
        "↑"
    } else if item.uncertain() {
        "?"
    } else {
        "✓"
    };
    let detail = findings.join("; ");
    println!("  {} {} — {}", marker, item.spec.display(), detail);
}

fn print_check_report(
    items: &[CheckItem],
    unlisted: &[&Installed],
    market_note: &str,
    market_confident: bool,
) {
    let healthy = items.iter().filter(|item| item.healthy()).count();
    let missing = items.iter().filter(|item| item.missing).count();
    let drifted = items.iter().filter(|item| item.drifted.is_some()).count();
    let disabled = items.iter().filter(|item| item.disabled).count();
    let maybe_updates = items
        .iter()
        .filter(|item| matches!(item.update, UpdateStatus::MaybeAvailable))
        .count();
    let quiet = items
        .iter()
        .filter(|item| item.maintenance.is_quiet())
        .count();
    let uncertain = items.iter().filter(|item| item.uncertain()).count();

    let mut summary = format!("{} plugin(s) · {} healthy", items.len(), healthy);
    for (count, label) in [
        (missing, "missing"),
        (drifted, "drifted"),
        (disabled, "disabled"),
        (maybe_updates, "may have updates"),
        (quiet, "quiet"),
        (uncertain, "uncertain"),
    ] {
        if count > 0 {
            summary.push_str(&format!(" · {} {}", count, label));
        }
    }
    if !unlisted.is_empty() {
        summary.push_str(&format!(" · {} installed but not listed", unlisted.len()));
    }
    println!("{}", summary);
    if market_confident {
        println!("update information: {}", market_note);
        println!(
            "maintenance information: quiet means no repository push in {} days (fact only)",
            registry::QUIET_AFTER_DAYS
        );
    } else {
        println!("update information: uncertain — {}", market_note);
        println!("maintenance information: uncertain — {}", market_note);
    }
    for item in items {
        print_check_item(item);
    }
    for plugin in unlisted {
        println!(
            "  ! {} — installed but not in the plugin list{}",
            plugin.plugin_id,
            plugin
                .slug
                .as_deref()
                .map(|slug| format!(" ({})", slug))
                .unwrap_or_default()
        );
    }
    println!("read-only: no plugin state, plugins.list, or plugins.lock was changed.");
}

/// Inspect the declared bundle and installed state without applying any changes.
///
/// Marketplace data is refreshed only because the user explicitly asked to run this command.
/// A failed refresh never becomes a false current result: all update statuses remain uncertain.
fn cmd_check(fail_on_problem: bool, json: bool) -> io::Result<()> {
    // Do not call desired_plugins_result here: its legacy migration is intentionally useful for
    // mutating commands, but a read-only check must not create or copy a list file.
    let configured_list_path = bundle_path();
    let legacy_list_path = bundle_override()
        .is_none()
        .then(|| legacy_config_dir().join("plugins.list"));
    let (desired, list_path) =
        match read_check_specs(&configured_list_path, legacy_list_path.as_deref()) {
            Ok((specs, path)) if specs.is_empty() => {
                if json {
                    print_check_error_json(&format!("no plugin list at {}", path.display()));
                } else {
                    println!("no plugin list at {} — nothing to check.", path.display());
                }
                if fail_on_problem {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "plugin list is empty",
                    ));
                }
                return Ok(());
            }
            Ok((specs, path)) => (specs, path),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if json {
                    print_check_error_json(&format!(
                        "no plugin list at {}",
                        configured_list_path.display()
                    ));
                } else {
                    println!(
                        "no plugin list at {} — nothing to check.",
                        configured_list_path.display()
                    );
                }
                if fail_on_problem {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "plugin list is missing",
                    ));
                }
                return Ok(());
            }
            Err(e) => {
                if json {
                    print_check_error_json(&format!("plugin list is unknown: {}", e));
                } else {
                    println!("check: plugin list is unknown — {}", e);
                }
                if fail_on_problem {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("plugin list is unknown: {}", e),
                    ));
                }
                return Ok(());
            }
        };
    if list_path != configured_list_path {
        println!(
            "check: using legacy plugin list at {} (not copied)",
            list_path.display()
        );
    }

    let installed = match installed_plugins() {
        Ok(v) => v,
        Err(e) => {
            if json {
                print_check_error_json(&format!("installed plugin state is unknown: {}", e));
            } else {
                println!("check: installed plugin state is unknown — {}", e);
            }
            if fail_on_problem {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("installed plugin state is unknown: {}", e),
                ));
            }
            return Ok(());
        }
    };

    let (market, market_note, market_confident) = match registry::load(true) {
        Ok((entries, note)) => {
            let confident = note == "just refreshed";
            (entries, note, confident)
        }
        Err(e) => (Vec::new(), format!("unavailable — {}", e), false),
    };
    let items = check_items(&desired, &installed, &market, market_confident);
    let unlisted = unlisted_plugins(&desired, &installed);
    if json {
        print_check_json(&items, &unlisted);
    } else {
        print_check_report(&items, &unlisted, &market_note, market_confident);
    }
    if fail_on_problem {
        if items
            .iter()
            .any(|item| item.pin_unverifiable || item.weak_match)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "plugin state is unverifiable",
            ));
        }
        if items
            .iter()
            .any(|item| item.missing || item.drifted.is_some() || item.disabled)
            || !unlisted.is_empty()
        {
            return Err(io::Error::other("plugin setup has problems"));
        }
    }
    Ok(())
}

/// Handle the small worktree lifecycle hook declared in `herdr-plugin.toml`.
///
/// Events are deliberately limited to recording Herdr's context in herdr-lazy's own state
/// directory. They never install, remove, enable, disable, or rewrite the user's list or lock.
/// A malformed or incomplete event is reported to the plugin log and treated as a no-op so a
/// notification helper cannot make Herdr startup fail.
fn cmd_event() -> io::Result<()> {
    let event = match context::event_from_env() {
        Ok(Some(event)) => event,
        Ok(None) => return Ok(()),
        Err(error) => {
            eprintln!("herdr-lazy: ignoring lifecycle event — {}", error);
            return Ok(());
        }
    };

    match context::persist_last_event(&event) {
        Ok(true) => {}
        Ok(false) => {}
        Err(error) => eprintln!("herdr-lazy: could not record {} — {}", event.name, error),
    }
    Ok(())
}

/// herdr's `[[startup]]` hook: converge an already configured machine to the list when herdr
/// starts, but only when there is a gap, and only for gaps that can be closed without a network
/// round trip per plugin or a surprising rebuild.
///
/// The constraint that shapes this: startup runs on every server start and live handoff, for
/// a human who did not ask for it right then. So it must be silent when nothing is wrong (the
/// common case), and it must not turn a routine `herdr` launch into a minutes-long install of
/// everything in a fresh list. First-run setup writes the list but deliberately leaves plugin
/// installation to an explicit user action; this hook only auto-syncs a setup that already
/// existed before the current startup. It never prunes and never updates, because those change
/// a working setup rather than complete an incomplete one.
///
/// Opt-in: does nothing unless `auto_sync` is enabled, because a plugin that installs other
/// software when herdr starts is not something to turn on by surprise. The first-run bootstrap
/// is excluded even when the marker is present: enabling auto-sync must not turn first launch
/// into an unattended third-party install.
fn cmd_startup() -> io::Result<()> {
    // Bootstrap writes a new list when the current location is empty. Migrate first so an
    // unreadable legacy list cannot be mistaken for a genuinely fresh machine and replaced.
    migrate_legacy_bundle()?;
    let bootstrap = bootstrap_if_first_run();
    if !should_run_auto_sync(bootstrap, auto_sync_enabled()) {
        return Ok(()); // silent: the hook fires for everyone, most have not opted in
    }
    let all: Vec<Spec> = desired_plugins_result()?
        .iter()
        .map(|l| Spec::parse(l))
        .collect();
    if all.is_empty() {
        return Ok(());
    }
    let installed = match installed_plugins() {
        Ok(v) => v,
        Err(_) => return Ok(()), // herdr not answering yet; try again next start
    };
    install_missing(&all, &installed);
    Ok(())
}

/// Install the entries that are absent, and refresh the lock.
///
/// Only what is absent. A drifted pin is a deliberate-looking state that `sync` repairs on
/// request; silently rewriting it at every launch would be a surprise.
///
/// Shared by startup auto-sync only. First-run setup deliberately does not call this: it writes
/// a list for the user to review before any third-party build command runs.
fn install_missing(all: &[Spec], installed: &[Installed]) -> usize {
    let pending = pending_work(all, installed);
    let missing: Vec<&Spec> = pending
        .iter()
        .filter(|spec| !installed.iter().any(|p| p.matches(spec) != Match::None))
        .collect();
    if missing.is_empty() {
        return 0;
    }

    println!(
        "herdr-lazy: installing {} plugin(s) declared in your list…",
        missing.len()
    );
    let mut done = 0;
    for spec in missing {
        let mut args = vec!["plugin", "install", spec.repo.as_str()];
        if let Some(r) = &spec.reference {
            args.push("--ref");
            args.push(r.as_str());
        }
        args.push("--yes");
        match run_herdr(&args) {
            Ok((true, _, _)) => {
                done += 1;
                println!("  installed {}", spec.display())
            }
            Ok((false, _, err)) => println!("  FAILED {}: {}", spec.display(), err.trim()),
            Err(e) => println!("  could not run herdr: {}", e),
        }
    }
    // Refresh the lock so it reflects what is now installed.
    if let Ok(after) = installed_plugins() {
        let _ = write_lock(all, &after);
    }
    done
}

/// The key the bootstrap binds. Shift, because herdr's own defaults live on `prefix+<letter>`
/// and are not exposed by the CLI — staying out of that range is the only way to be sure
/// nothing is shadowed. `l` for lazy; the README has documented this key since the beginning.
const BOOTSTRAP_KEY: &str = "prefix+shift+l";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BootstrapResult {
    NotNeeded,
    Completed,
    Failed,
}

fn write_first_run_list(path: &Path) -> io::Result<()> {
    ensure_parent(path)?;
    let body = default_bundle_body(&[]);
    validate_local_text_size(body.as_bytes(), "plugin list", path)?;
    write_bytes_atomically(path, body.as_bytes())
}

fn pending_default_plugin_count() -> usize {
    DEFAULT_BUNDLE
        .iter()
        .filter(|repo| **repo != SELF_REPO)
        .count()
}

fn first_run_install_hint() -> String {
    let count = pending_default_plugin_count();
    let noun = if count == 1 { "plugin" } else { "plugins" };
    format!(
        "  ready — {} recommended {} are waiting.\n  nothing was installed automatically.",
        count, noun
    )
}

fn first_run_next_step(manage_step: &str) -> String {
    format!(
        "  next — run `herdr-lazy sync`, or {} and press `I` to install them all.",
        manage_step
    )
}

/// Set a fresh machine up on the first herdr start after installing: write the list and bind a
/// key to the manage pane, but do not install the third-party plugins it names.
///
/// Without this, installing a plugin that calls itself a batteries-included distro leaves you
/// with an empty list and no way to open the pane — herdr has no command palette, and a
/// manifest cannot declare a keybinding, so nothing tells you the tool is there. Installing
/// herdr-lazy is enough to create the list and the route into the manager. It is not consent to
/// execute every third-party plugin in the curated list.
///
/// The opinion stays opt-in for everyone else, because this fires only on a machine that has
/// plainly never been set up: see `is_first_run`. It also never runs twice, and it never takes
/// a key that is already spoken for.
///
/// Returns how the first-run setup ended. The caller uses this to keep the same startup from
/// entering the separate auto-sync path after either a successful or failed attempt.
fn bootstrap_if_first_run() -> BootstrapResult {
    if env::var("HERDR_LAZY_NO_BOOTSTRAP").is_ok_and(|v| !v.is_empty()) {
        return BootstrapResult::NotNeeded;
    }
    let marker = config_dir().join("bootstrapped");
    if marker.exists() {
        return BootstrapResult::NotNeeded;
    }
    // A list means this machine has been set up, whatever else is true. Record the decision so
    // the check below — which costs a round trip to herdr — never runs again.
    if bundle_path().exists() {
        let _ = ensure_parent(&marker);
        let _ = fs::write(&marker, DECLINED_MARKER);
        return BootstrapResult::NotNeeded;
    }
    let Ok(installed) = installed_plugins() else {
        return BootstrapResult::NotNeeded; // herdr not answering yet; try again next start
    };
    if !is_first_run(&installed) {
        let _ = ensure_parent(&marker);
        let _ = fs::write(&marker, DECLINED_MARKER);
        return BootstrapResult::NotNeeded;
    }

    println!("herdr-lazy: first run — setting up.");
    let p = bundle_path();
    if write_first_run_list(&p).is_err() {
        println!("  could not write {} — stopping here.", p.display());
        return BootstrapResult::Failed;
    }
    println!("  wrote {}", p.display());
    println!("{}", first_run_install_hint());

    // Read the action id back from herdr so a missing or disabled registration is reported
    // instead of writing a keybinding that cannot work.
    let action = installed.iter().find(|p| is_self(p)).and_then(|me| {
        me.actions
            .iter()
            .find(|(id, _)| id == "manage")
            .map(|(id, _)| id.clone())
    });
    let has_manage_action = action.is_some();
    let manage_step = match action {
        Some(id) => match bind_action(PLUGIN_ID, &BindTarget::Action(id), BOOTSTRAP_KEY) {
            Ok(msg) => {
                println!("  {}", msg);
                format!("press {} to open the manage pane", BOOTSTRAP_KEY)
            }
            // A refusal here is the safe outcome, not a failure: the key was already taken, or
            // there is no config.toml to write. Say what to press instead of dying quietly.
            Err(msg) => {
                println!("  did not bind {}: {}", BOOTSTRAP_KEY, msg);
                format!("open the pane with: {}", manage_pane_command())
            }
        },
        None => format!("open the pane with: {}", manage_pane_command()),
    };
    if !has_manage_action {
        println!(
            "  no manage action registered for this platform — {}",
            manage_step
        );
    }

    let _ = ensure_parent(&marker);
    let _ = fs::write(&marker, DONE_MARKER);
    println!("{}", first_run_next_step(&manage_step));
    BootstrapResult::Completed
}

/// What herdr calls the platform we are running on, for comparing against a manifest's
/// `platforms`. herdr's own vocabulary, not Rust's — `macos`, not `darwin`.
fn current_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    }
}

/// Can this action or pane run on this machine?
///
/// `plugin list --json` reports every entry a plugin declares, including the ones gated to
/// other platforms — herdr filters at *invocation* (`platform_unsupported`), not in the
/// listing. Filtering here means every reader of `Installed` — the details view, the bind
/// menu, the first-run bootstrap — sees only what this machine can actually do.
///
/// No `platforms` means every platform, which is how most manifests are written.
fn runs_here(entry: &json::Value) -> bool {
    match entry.get("platforms").and_then(|p| p.as_array()) {
        Some(ps) if !ps.is_empty() => ps
            .iter()
            .filter_map(|p| p.as_str())
            .any(|p| p == current_platform()),
        _ => true,
    }
}

/// The command that opens our manage pane by hand, for a message telling someone to run it.
fn manage_pane_command() -> String {
    format!(
        "herdr plugin pane open --plugin {} --entrypoint manage --focus",
        PLUGIN_ID
    )
}

/// The entrypoint for the workspace starter pane.
pub(crate) fn starter_pane_entrypoint() -> String {
    "starter".to_string()
}

pub(crate) fn starter_pane_hint() -> String {
    format!(
        "herdr plugin pane open --plugin {} --entrypoint {} --focus",
        PLUGIN_ID,
        starter_pane_entrypoint()
    )
}

/// Open the starter from the manage pane. The extra `--focus` makes the result visible even
/// when Herdr chooses an existing pane for the same entrypoint.
pub(crate) fn open_starter_pane() -> String {
    let entrypoint = starter_pane_entrypoint();
    match open_pane_for_action(&entrypoint) {
        Ok(()) => format!("opened {} ({})", entrypoint, PLUGIN_ID),
        Err(e) => e.to_string(),
    }
}

/// The same, for a caller that has not already asked herdr what is installed.
pub(crate) fn manage_pane_hint() -> String {
    manage_pane_command()
}

/// Ask herdr to open one of this plugin's declared panes. Actions do not receive a PTY, so the
/// action launches this small bridge and lets herdr create the real pane with a terminal.
fn open_pane_for_action(entrypoint: &str) -> io::Result<()> {
    let (success, out, err) = run_herdr(&[
        "plugin",
        "pane",
        "open",
        "--plugin",
        PLUGIN_ID,
        "--entrypoint",
        entrypoint,
        "--focus",
    ])?;
    if success {
        return Ok(());
    }
    let message = if err.trim().is_empty() { out } else { err };
    Err(io::Error::other(format!(
        "could not open {entrypoint}: {}",
        message.trim()
    )))
}

fn cmd_open_pane(entrypoint: &str) -> io::Result<()> {
    if !matches!(entrypoint, "manage" | "starter") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "usage: herdr-lazy open-pane <manage|starter>",
        ));
    }
    open_pane_for_action(entrypoint)
}

const DONE_MARKER: &str = "herdr-lazy set this machine up once; delete this file to redo it\n";
const DECLINED_MARKER: &str = "this machine was already set up, so herdr-lazy left it alone\n";

/// Is this a machine herdr-lazy has never touched?
///
/// Only when the sole installed plugin is herdr-lazy itself. Someone with plugins but no list
/// built their setup by hand and is a candidate for adopting it (`a` in the pane) — pushing
/// five more plugins at them uninvited is exactly the imposition this whole design avoids.
fn is_first_run(installed: &[Installed]) -> bool {
    installed.iter().all(is_self)
}

/// Is startup auto-sync turned on?
///
/// A one-line marker file next to the list, rather than a config format: herdr-lazy has no
/// config file, and inventing one for a single boolean is not worth it. Presence = on.
pub(crate) fn auto_sync_enabled() -> bool {
    config_dir().join("auto-sync").exists()
}

fn should_run_auto_sync(bootstrap: BootstrapResult, enabled: bool) -> bool {
    enabled && matches!(bootstrap, BootstrapResult::NotNeeded)
}

/// Flip startup auto-sync, returning the new state and a line to show the user.
///
/// Lives here rather than in the pane because the CLI and the pane must agree on what the
/// marker file means; two implementations of "is it on" would eventually disagree.
pub(crate) fn toggle_auto_sync() -> io::Result<(bool, String)> {
    let marker = settings_dir_for_write()?.join("auto-sync");
    if marker.exists() {
        fs::remove_file(&marker)?;
        Ok((
            false,
            "auto-sync off — herdr start will not install anything".to_string(),
        ))
    } else {
        ensure_parent(&marker)?;
        fs::write(
            &marker,
            "startup auto-sync is on; delete this file to turn it off\n",
        )?;
        Ok((
            true,
            "auto-sync on — missing plugins install themselves when herdr starts".to_string(),
        ))
    }
}

fn cmd_auto_sync(arg: Option<&str>) -> io::Result<()> {
    let marker = config_dir().join("auto-sync");
    match arg {
        Some("on") => {
            ensure_parent(&marker)?;
            fs::write(
                &marker,
                "startup auto-sync is on; delete this file to turn it off\n",
            )?;
            println!("auto-sync on — herdr-lazy will install missing plugins when herdr starts.");
        }
        Some("off") => {
            let _ = fs::remove_file(&marker);
            println!("auto-sync off.");
        }
        _ => println!(
            "auto-sync is {}",
            if marker.exists() { "on" } else { "off" }
        ),
    }
    Ok(())
}

fn converge(all: &[Spec], targets: &[&str], prune: bool, write_the_lock: bool) -> io::Result<()> {
    let lock_destination = write_the_lock.then(lock_path);
    converge_to(all, targets, prune, lock_destination.as_deref())
}

/// Converge to a list and optionally write its sibling lockfile.
///
/// A workspace profile uses the same install/match logic as the global list, but its lock must
/// stay beside `.herdr-lazy/plugins.list`. Passing the destination in keeps that operation
/// explicit and prevents a profile action from silently overwriting the global lock.
fn converge_to(
    all: &[Spec],
    targets: &[&str],
    prune: bool,
    lock_destination: Option<&Path>,
) -> io::Result<()> {
    let installed = match installed_plugins() {
        Ok(v) => v,
        Err(e) => return Err(io::Error::other(e)),
    };
    converge_with_installed_at(all, targets, prune, lock_destination, installed)
}

fn converge_with_installed(
    all: &[Spec],
    targets: &[&str],
    prune: bool,
    write_the_lock: bool,
    installed: Vec<Installed>,
) -> io::Result<()> {
    let lock_destination = write_the_lock.then(lock_path);
    converge_with_installed_at(all, targets, prune, lock_destination.as_deref(), installed)
}

fn converge_with_installed_at(
    all: &[Spec],
    targets: &[&str],
    prune: bool,
    lock_destination: Option<&Path>,
    installed: Vec<Installed>,
) -> io::Result<()> {
    let all: Vec<Spec> = all.to_vec();
    if let Some(invalid) = all.iter().find(|spec| !looks_like_entry(&spec.display())) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid plugin list entry `{}`", invalid.display()),
        ));
    }
    let desired: Vec<Spec> = if targets.is_empty() {
        all.clone()
    } else {
        for t in targets {
            if !all.iter().any(|s| s.repo == *t) {
                println!("! {} is not in your list — skipping", t);
            }
        }
        all.iter()
            .filter(|s| targets.iter().any(|t| *t == s.repo))
            .cloned()
            .collect()
    };
    if desired.is_empty() {
        println!("nothing to do.");
        return Ok(());
    }

    let mut present = 0;
    let mut added = 0;
    let mut failed = 0;
    for spec in &desired {
        let hit = installed
            .iter()
            .map(|p| (p, p.matches(spec)))
            .filter(|(_, m)| *m != Match::None)
            .max_by_key(|(_, m)| (*m == Match::Strong) as u8);

        if let Some((p, m)) = hit {
            // Being installed is not enough when the entry is pinned: a plugin sitting at the
            // wrong commit satisfies "present" while violating the pin. Treat that as work to
            // do, not as converged — otherwise `sync` cannot actually reproduce a bundle.
            let drift = match pin_state(spec, p) {
                PinState::Drifted { have } => Some(have),
                _ => None,
            };

            if drift.is_none() {
                present += 1;
                let mut notes = Vec::new();
                if m == Match::Weak {
                    notes.push(format!(
                        "matched on name only — source says `{}`",
                        p.source_kind
                    ));
                }
                if let PinState::Unverifiable = pin_state(spec, p) {
                    notes.push(
                        "pinned to a non-commit ref — cannot verify locally; \
                         pin a commit for a checkable guarantee"
                            .to_string(),
                    );
                }
                // Installed but disabled satisfies the bundle only nominally: herdr will not
                // run it. Say so, or `sync` reports success for a plugin that does nothing.
                if !p.enabled {
                    notes.push(format!(
                        "DISABLED — `herdr plugin enable {}` to activate",
                        p.plugin_id
                    ));
                }
                let suffix = if notes.is_empty() {
                    String::new()
                } else {
                    format!("  ({})", notes.join("; "))
                };
                println!(
                    "= {} (present as {}){}",
                    spec.display(),
                    p.plugin_id,
                    suffix
                );
                continue;
            }

            println!(
                "↻ {} is at {} — restoring the pin",
                spec.repo,
                short(&drift.unwrap())
            );
        } else {
            println!("+ installing {} ...", spec.display());
        }

        let mut args = vec!["plugin", "install", spec.repo.as_str()];
        if let Some(r) = &spec.reference {
            args.push("--ref");
            args.push(r.as_str());
        }
        args.push("--yes");
        match run_herdr(&args) {
            Ok((true, _, _)) => {
                added += 1;
                println!("  ok");
            }
            Ok((false, out, err)) => {
                failed += 1;
                println!("  FAILED");
                if !out.trim().is_empty() {
                    println!("  stdout: {}", out.trim());
                }
                if !err.trim().is_empty() {
                    println!("  stderr: {}", err.trim());
                }
            }
            Err(e) => {
                failed += 1;
                println!("  could not run herdr: {}", e);
            }
        }
    }

    // Prune compares against the WHOLE list, never the filtered subset: an entry that was
    // filtered out is still wanted, and pruning against the subset would uninstall it.
    let prune_failed = if prune {
        prune_extras(&all, &installed)
    } else {
        0
    };

    println!(
        "\nsummary: {} present, {} installed, {} failed, {} desired total",
        present,
        added,
        failed,
        desired.len()
    );
    // Re-query: the snapshot above predates this run's installs, so it has no commits for
    // them. Locking against it would silently record the new plugins as unpinned.
    if let Some(lock_destination) = lock_destination {
        let after = installed_plugins().map_err(|error| {
            io::Error::other(format!(
                "could not re-read plugin inventory; lock and history were left unchanged: {}",
                error
            ))
        })?;
        write_lock_at(lock_destination, &all, &after)?;
    }
    if failed > 0 || prune_failed > 0 {
        return Err(io::Error::other(format!(
            "{} install/uninstall operation(s) failed",
            failed + prune_failed
        )));
    }
    Ok(())
}

/// Uninstall installed plugins that the bundle does not ask for.
///
/// Deliberately conservative: anything we are not certain about is *reported, not removed*.
/// A missed removal is an annoyance the user can finish by hand; a wrong removal destroys a
/// plugin they wanted. Skipped here are locally-linked plugins (herdr-lazy itself is usually
/// one, and `uninstall` is the wrong verb for them anyway) and weak name-only matches.
fn prune_extras(desired: &[Spec], installed: &[Installed]) -> usize {
    println!("\n-- prune --");
    let mut removed = 0;
    let mut failed = 0;
    let mut kept = Vec::new();

    for p in installed {
        let best = desired
            .iter()
            .map(|s| p.matches(s))
            .max_by_key(|m| (*m == Match::Strong) as u8)
            .unwrap_or(Match::None);

        match best {
            Match::Strong => continue, // in the bundle
            Match::Weak => {
                kept.push(format!(
                    "{} — name matches a bundle entry but `source` does not confirm it",
                    p.plugin_id
                ));
                continue;
            }
            Match::None => {}
        }

        if is_self(p) {
            kept.push(format!(
                "{} — this is herdr-lazy itself; uninstall it with `herdr plugin uninstall` \
                 if you mean to",
                p.plugin_id
            ));
            continue;
        }

        if p.source_kind == "local" {
            kept.push(format!(
                "{} — locally linked ({}); use `herdr plugin unlink {}` if you mean it",
                p.plugin_id, p.source_kind, p.plugin_id
            ));
            continue;
        }

        println!("- uninstalling {} ...", p.plugin_id);
        match run_herdr(&["plugin", "uninstall", p.plugin_id.as_str()]) {
            Ok((true, _, _)) => {
                removed += 1;
                println!("  ok");
            }
            Ok((false, _, err)) => {
                failed += 1;
                println!("  FAILED: {}", err.trim());
            }
            Err(e) => {
                failed += 1;
                println!("  could not run herdr: {}", e);
            }
        }
    }

    if !kept.is_empty() {
        println!("kept (not confidently extraneous):");
        for k in &kept {
            println!("  ! {}", k);
        }
    }
    println!("pruned {} plugin(s)", removed);
    failed
}

/// Is this installed plugin herdr-lazy itself?
///
/// While developing, herdr-lazy is a local link and prune skips it for that reason. Installed
/// normally it is an ordinary github plugin, and — not being in the user's list — it is
/// exactly the shape prune removes. So `sync --prune` would uninstall the tool mid-run,
/// deleting the directory of the running binary. Match on the plugin id, which herdr takes
/// from our own manifest.
fn is_self(p: &Installed) -> bool {
    is_self_id(&p.plugin_id)
}

pub(crate) fn is_self_id(plugin_id: &str) -> bool {
    plugin_id == PLUGIN_ID
}

/// herdr's config.toml.
///
/// Derived from `HERDR_SOCKET_PATH` (herdr sets it for every plugin, and the socket lives in
/// the config directory) rather than assuming `~/.config/herdr` — a user with XDG_CONFIG_HOME
/// set elsewhere would otherwise get a second config file that herdr never reads.
pub(crate) fn herdr_config_path() -> Option<PathBuf> {
    // Overridable so the write path can be exercised against a throwaway file. Without it the
    // only way to test binding is to point HERDR_SOCKET_PATH somewhere else, which also cuts
    // the CLI off from the running server — so the pane has nothing to bind.
    if let Ok(p) = env::var("HERDR_LAZY_CONFIG_PATH") {
        return Some(PathBuf::from(p));
    }
    let sock = env::var("HERDR_SOCKET_PATH").ok()?;
    let dir = PathBuf::from(sock).parent()?.to_path_buf();
    Some(dir.join("config.toml"))
}

/// Keys already bound in config.toml, as written.
///
/// A deliberately shallow read: find `key = "…"` lines. Parsing TOML properly would mean a
/// dependency, and this only has to answer "is this string already spoken for" — a question
/// where a false positive (refusing to bind) is harmless and a false negative would silently
/// shadow an existing binding.
fn bound_keys(config: &str) -> Vec<String> {
    config
        .lines()
        .filter_map(|l| {
            let l = l.trim();
            if l.starts_with('#') || !l.starts_with("key") {
                return None;
            }
            let (_, rest) = l.split_once('=')?;
            let rest = rest.trim();
            rest.strip_prefix('"')?
                .split('"')
                .next()
                .map(|s| s.to_string())
        })
        .collect()
}

fn read_bind_config(path: &Path) -> Result<String, String> {
    match read_local_text(path, "Herdr config") {
        Ok(body) => Ok(body),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(format!("could not read config.toml: {}", error)),
    }
}

/// Would this key collide with something already bound?
///
/// Separate from `bind_action` so the pane can check before showing a confirmation screen —
/// asking someone to confirm a write that is going to be refused is a waste of their time.
pub(crate) fn check_bind_conflict(key: &str) -> Result<(), String> {
    let Some(path) = herdr_config_path() else {
        return Err("cannot locate herdr's config.toml (no HERDR_SOCKET_PATH)".to_string());
    };
    let existing = read_bind_config(&path)?;
    if bound_keys(&existing).iter().any(|k| k == key) {
        return Err(format!(
            "{} is already bound in config.toml — pick another, or edit it by hand",
            key
        ));
    }
    Ok(())
}

/// Append a `[[keys.command]]` binding for a plugin action.
///
/// Writing to someone's herdr config is the most invasive thing herdr-lazy does, so: refuse
/// on a conflict rather than shadowing, back the file up first, and mark what was added so it
/// can be found and removed by hand later.
/// What a binding will invoke.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum BindTarget {
    /// A declared action: herdr has a first-class binding type for these.
    Action(String),
    /// A pane. herdr's `[[keys.command]]` has no type for opening one, so this binds the CLI
    /// command instead, as `type = "shell"`. Without this, the four plugins in the default
    /// set that expose only panes could not be bound at all.
    Pane(String),
}

impl BindTarget {
    /// The `type` and `command` fields for this target.
    pub(crate) fn toml_fields(&self, plugin_id: &str) -> (String, String) {
        match self {
            BindTarget::Action(id) => {
                ("plugin_action".to_string(), format!("{}.{}", plugin_id, id))
            }
            BindTarget::Pane(id) => (
                "shell".to_string(),
                format!(
                    "herdr plugin pane open --plugin {} --entrypoint {}",
                    plugin_id, id
                ),
            ),
        }
    }

    pub(crate) fn id(&self) -> &str {
        match self {
            BindTarget::Action(id) | BindTarget::Pane(id) => id,
        }
    }
}

pub(crate) fn bind_action(
    plugin_id: &str,
    target: &BindTarget,
    key: &str,
) -> Result<String, String> {
    let Some(path) = herdr_config_path() else {
        return Err("cannot locate herdr's config.toml (no HERDR_SOCKET_PATH)".to_string());
    };
    bind_action_at(&path, plugin_id, target, key)
}

fn bind_action_at(
    path: &Path,
    plugin_id: &str,
    target: &BindTarget,
    key: &str,
) -> Result<String, String> {
    let existing = read_bind_config(path)?;

    if bound_keys(&existing).iter().any(|k| k == key) {
        return Err(format!(
            "{} is already bound in config.toml — pick another, or edit it by hand",
            key
        ));
    }

    let (kind, command) = target.toml_fields(plugin_id);
    let mut body = existing.clone();
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str(&format!(
        "\n# added by herdr-lazy\n[[keys.command]]\nkey = \"{}\"\ntype = \"{}\"\ncommand = \"{}\"\n",
        key, kind, command
    ));
    validate_local_text_size(body.as_bytes(), "Herdr config", path)
        .map_err(|e| format!("could not write config.toml: {}", e))?;

    // Back up only after the complete proposal passes validation. Same name every time: one
    // restore point is enough, and a rejected bind must preserve both config and prior backup.
    if !existing.is_empty() {
        let _ = fs::write(path.with_extension("toml.herdr-lazy-backup"), &existing);
    }

    fs::write(path, body).map_err(|e| format!("could not write config.toml: {}", e))?;

    // Ask herdr to pick it up; without this the binding does nothing until the next restart.
    let reloaded = matches!(run_herdr(&["server", "reload-config"]), Ok((true, _, _)));
    Ok(if reloaded {
        format!("bound {} to {}.{}", key, plugin_id, target.id())
    } else {
        format!(
            "wrote {} to config.toml — run `herdr server reload-config` to activate",
            key
        )
    })
}

/// The `type` and `command` a binding would use — so the confirmation screen can show the
/// exact lines that will be written rather than a paraphrase of them.
pub(crate) fn bind_toml_fields(target: &BindTarget, plugin_id: &str) -> (String, String) {
    target.toml_fields(plugin_id)
}

/// Open one of a plugin's panes.
pub(crate) fn open_pane(plugin_id: &str, entrypoint: &str) -> String {
    match run_herdr(&[
        "plugin",
        "pane",
        "open",
        "--plugin",
        plugin_id,
        "--entrypoint",
        entrypoint,
    ]) {
        Ok((true, _, _)) => format!("opened {} ({})", entrypoint, plugin_id),
        Ok((false, out, err)) => {
            let msg = if err.trim().is_empty() { out } else { err };
            format!("could not open {}: {}", entrypoint, msg.trim())
        }
        Err(e) => format!("could not run herdr: {}", e),
    }
}

/// Run one of a plugin's declared actions.
///
/// The details view lists what a plugin can do; without this it could only describe them,
/// which is half an answer to "how do I use this thing".
pub(crate) fn invoke_action(plugin_id: &str, action_id: &str) -> String {
    match run_herdr(&[
        "plugin", "action", "invoke", action_id, "--plugin", plugin_id,
    ]) {
        Ok((true, _, _)) => format!("ran {}.{}", plugin_id, action_id),
        Ok((false, out, err)) => {
            let msg = if err.trim().is_empty() { out } else { err };
            format!("could not run {}: {}", action_id, msg.trim())
        }
        Err(e) => format!("could not run herdr: {}", e),
    }
}

/// Uninstall one plugin, applying the same rule `--prune` uses.
///
/// Returns a message rather than printing: the manage pane calls this while it owns the
/// screen. Refuses local links for the same reason prune does — they have no owner/repo, and
/// herdr-lazy is normally one, so this stops the pane uninstalling the tool running it.
pub(crate) fn uninstall_plugin(plugin_id: &str, source_kind: &str) -> String {
    if plugin_id == PLUGIN_ID {
        return format!(
            "{} is herdr-lazy itself — run `herdr plugin uninstall {}` from a shell instead",
            plugin_id, plugin_id
        );
    }
    if source_kind == "local" {
        return format!(
            "{} is a local link — use `herdr plugin unlink {}` if you really mean it",
            plugin_id, plugin_id
        );
    }
    match run_herdr(&["plugin", "uninstall", plugin_id]) {
        Ok((true, _, _)) => format!("uninstalled {}", plugin_id),
        Ok((false, out, err)) => {
            let msg = if err.trim().is_empty() { out } else { err };
            format!("could not uninstall {}: {}", plugin_id, msg.trim())
        }
        Err(e) => format!("could not run herdr: {}", e),
    }
}

/// Enable or disable one installed plugin through herdr.
///
/// This deliberately does not touch the bundle or lockfile: enabled state belongs to herdr's
/// installed-plugin registry, and the manage pane should change only that state. The running
/// plugin is protected from being disabled through its own pane, just like uninstalling it.
pub(crate) fn set_plugin_enabled(plugin_id: &str, enabled: bool) -> Result<(), String> {
    set_plugin_enabled_with(plugin_id, enabled, run_herdr)
}

fn set_plugin_enabled_with<F>(plugin_id: &str, enabled: bool, run: F) -> Result<(), String>
where
    F: FnOnce(&[&str]) -> io::Result<(bool, String, String)>,
{
    if !enabled && plugin_id == PLUGIN_ID {
        return Err(format!(
            "{} is herdr-lazy itself — cannot disable it from this pane; run `herdr plugin disable {}` from a shell instead",
            plugin_id, plugin_id
        ));
    }

    let command = if enabled { "enable" } else { "disable" };
    match run(&["plugin", command, plugin_id]) {
        Ok((true, _, _)) => Ok(()),
        Ok((false, out, err)) => {
            let msg = if err.trim().is_empty() { out } else { err };
            let msg = msg.trim();
            if msg.is_empty() {
                Err(format!("could not {} {}", command, plugin_id))
            } else {
                Err(format!("could not {} {}: {}", command, plugin_id, msg))
            }
        }
        Err(e) => Err(format!("could not run herdr: {}", e)),
    }
}

/// Read recent command logs through herdr's public plugin log interface.
///
/// The response is intentionally returned unchanged. Herdr owns the log schema, and the manage
/// pane is a viewer rather than a second log parser; keeping the native response intact means
/// new fields remain visible and malformed responses can still be shown for diagnosis.
pub(crate) const PLUGIN_LOG_LIMIT: &str = "100";

pub(crate) fn plugin_logs(plugin_id: &str) -> Result<String, String> {
    plugin_logs_with(plugin_id, run_herdr_response)
}

fn plugin_logs_with<F>(plugin_id: &str, run: F) -> Result<String, String>
where
    F: FnOnce(&[&str]) -> io::Result<(bool, String, String)>,
{
    match run(&[
        "plugin",
        "log",
        "list",
        "--plugin",
        plugin_id,
        "--limit",
        PLUGIN_LOG_LIMIT,
    ]) {
        Ok((true, out, _)) => Ok(out),
        Ok((false, out, err)) => {
            let stdout = out.trim();
            let stderr = err.trim();
            let msg = match (stderr.is_empty(), stdout.is_empty()) {
                (true, true) => String::new(),
                (true, false) => stdout.to_string(),
                (false, true) => stderr.to_string(),
                (false, false) => format!("stderr:\n{stderr}\nstdout:\n{stdout}"),
            };
            if msg.is_empty() {
                Err(format!("could not read logs for {}", plugin_id))
            } else {
                Err(format!("could not read logs for {}: {}", plugin_id, msg))
            }
        }
        Err(e) => Err(format!("could not run herdr: {}", e)),
    }
}

/// Re-resolve unpinned bundle entries to their latest commit.
///
/// Herdr's `plugin update` refreshes GitHub-managed plugins from their recorded refs. This
/// command instead re-resolves unpinned bundle entries to their latest commits, then records
/// the result in herdr-lazy's lockfile. Re-running `plugin install` without `--ref` provides
/// that resolution and keeps the plugin's config directory; we then diff the resolved commits.
///
/// Pinned entries (`owner/repo@ref`) are skipped by design. A pin is a statement that this
/// commit is the one you want; silently moving it would make the lockfile a lie. To move a
/// pin, edit the bundle.
pub(crate) fn cmd_update(targets: &[&str]) -> io::Result<()> {
    let desired: Vec<Spec> = desired_plugins_result()?
        .iter()
        .map(|l| Spec::parse(l))
        .collect();
    if desired.is_empty() {
        println!(
            "no plugin list at {} — run `herdr-lazy init` first.",
            bundle_path().display()
        );
        return Ok(());
    }

    update_specs_to(&desired, targets, &lock_path())
}

/// Re-resolve selected unpinned entries in an explicit list and write its lockfile.
///
/// This is the update counterpart to `sync_specs_to_lock`: the workspace starter can update a
/// profile without ever consulting or rewriting the global list.
pub(crate) fn update_specs_to(
    desired: &[Spec],
    targets: &[&str],
    lock_destination: &Path,
) -> io::Result<()> {
    if desired.is_empty() {
        println!("nothing to update.");
        return Ok(());
    }
    if let Some(invalid) = desired
        .iter()
        .find(|spec| !looks_like_entry(&spec.display()))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid plugin list entry `{}`", invalid.display()),
        ));
    }

    // Restrict to named plugins, if any were given.
    let selected: Vec<&Spec> = if targets.is_empty() {
        desired.iter().collect()
    } else {
        let picked: Vec<&Spec> = desired
            .iter()
            .filter(|s| targets.iter().any(|t| *t == s.repo))
            .collect();
        for t in targets {
            if !desired.iter().any(|s| s.repo == *t) {
                println!("! {} is not in the bundle — skipping", t);
            }
        }
        picked
    };
    if selected.is_empty() {
        println!("nothing to update.");
        return Ok(());
    }

    let before = match installed_plugins() {
        Ok(v) => v,
        Err(e) => return Err(io::Error::other(e)),
    };
    let commit_of = |set: &[Installed], spec: &Spec| -> Option<String> {
        set.iter()
            .find(|p| p.matches(spec) == Match::Strong)
            .and_then(|p| p.resolved_commit.clone())
    };

    let mut changed = 0;
    let mut unchanged = 0;
    let mut pinned = 0;
    let mut failed = 0;
    for spec in &selected {
        if spec.reference.is_some() {
            pinned += 1;
            println!("• {} (pinned — edit the bundle to move it)", spec.display());
            continue;
        }
        let old = commit_of(&before, spec);
        print!("↻ {} ... ", spec.repo);
        match run_herdr(&["plugin", "install", spec.repo.as_str(), "--yes"]) {
            Ok((true, _, _)) => {}
            Ok((false, out, err)) => {
                failed += 1;
                println!("FAILED");
                let msg = if err.trim().is_empty() { out } else { err };
                if !msg.trim().is_empty() {
                    println!("  {}", msg.trim());
                }
                continue;
            }
            Err(e) => {
                failed += 1;
                println!("could not run herdr: {}", e);
                continue;
            }
        }

        // Re-read rather than trusting the install output: `resolved_commit` is herdr's own
        // record, and it is what the lock will be written from.
        let now = installed_plugins().map_err(|error| {
            io::Error::other(format!(
                "could not re-read plugin inventory after updating {}; lock and history were left unchanged: {}",
                spec.repo, error
            ))
        })?;
        let new = commit_of(&now, spec);
        match (&old, &new) {
            (Some(o), Some(n)) if o == n => {
                unchanged += 1;
                println!("up to date ({})", short(o));
            }
            (Some(o), Some(n)) => {
                changed += 1;
                println!("{} -> {}", short(o), short(n));
            }
            (None, Some(n)) => {
                changed += 1;
                println!("installed ({}) — was missing", short(n));
            }
            _ => {
                unchanged += 1;
                println!("done (no commit reported)");
            }
        }
    }

    println!(
        "\nsummary: {} updated, {} already current, {} pinned, {} failed",
        changed, unchanged, pinned, failed
    );

    let after = installed_plugins().map_err(|error| {
        io::Error::other(format!(
            "could not re-read plugin inventory; lock and history were left unchanged: {}",
            error
        ))
    })?;
    write_lock_at(lock_destination, desired, &after)?;
    if failed > 0 {
        return Err(io::Error::other(format!(
            "{} update operation(s) failed",
            failed
        )));
    }
    Ok(())
}

/// Abbreviate a commit for display, without assuming it is a 40-char sha (a `--ref` may be a
/// tag or branch name that herdr echoes back).
pub(crate) fn short(commit: &str) -> String {
    if commit.len() > 12 && commit.chars().all(|c| c.is_ascii_hexdigit()) {
        commit[..12].to_string()
    } else {
        commit.to_string()
    }
}

/// Record the desired set, including any `@ref` pins.
///
/// With herdr's native `install --ref`, a bundle whose entries are all pinned to commit SHAs
/// is genuinely reproducible across machines, which is the whole point of the lockfile.
/// Unpinned entries still float, and are flagged as such.
fn write_lock(desired: &[Spec], installed: &[Installed]) -> io::Result<()> {
    write_lock_at(&lock_path(), desired, installed)
}

fn write_lock_at(p: &Path, desired: &[Spec], installed: &[Installed]) -> io::Result<()> {
    // Prefer the commit herdr actually checked out (`source.resolved_commit`) over the ref the
    // bundle asked for: a bundle may say `main`, but the lock must say which `main`. This is
    // what makes the lock reproducible rather than merely descriptive.
    let mut body = String::with_capacity(MAX_LOCAL_INPUT_BYTES as usize);
    body.push_str("# herdr-lazy lock — resolved plugin set at last sync.\n");
    body.push_str("# Each `owner/repo@commit` reproduces exactly via `plugin install --ref`.\n");
    body.push_str("# Commits come from herdr's own `source.resolved_commit`.\n\n");
    let mut unresolved = 0;
    let mut pin_checks = Vec::new();
    for d in desired {
        let hit = installed.iter().find(|p| p.matches(d) == Match::Strong);
        let resolved = hit.and_then(|p| p.resolved_commit.as_deref());
        let reference = resolved.or(d.reference.as_deref());
        let next_len = body
            .len()
            .saturating_add(d.repo.len())
            .saturating_add(reference.map_or(0, |r| r.len().saturating_add(1)))
            .saturating_add(1);
        validate_local_text_len(next_len, "plugin lock", p)?;
        body.push_str(&d.repo);
        if let Some(reference) = reference {
            body.push('@');
            body.push_str(reference);
        }
        body.push('\n');
        if resolved.is_none() {
            unresolved += 1;
        } else if let (Some(pin), Some(hit)) = (d.reference.as_deref(), hit) {
            // At most one borrowed check per accepted line, with no diagnostic text yet.
            pin_checks.push((d, pin, hit));
        }
    }

    ensure_parent(p)?;
    if write_lock_contents(p, &body)? {
        println!("wrote lock -> {}", p.display());
    } else {
        println!("lock unchanged -> {}", p.display());
    }
    if unresolved > 0 {
        println!(
            "note: {}/{} entries have no resolved commit (not installed, or a local link) \
             and are recorded unpinned.",
            unresolved,
            desired.len()
        );
    }
    // Report drift only for an accepted lock, in bundle order, without collecting warnings.
    let mut warned = false;
    for (d, pin, hit) in pin_checks {
        if let PinState::Drifted { have } = pin_state(d, hit) {
            if !warned {
                println!("WARNING: the lock disagrees with the bundle's pins:");
                warned = true;
            }
            println!(
                "  ! {} pins {} but {} is installed",
                d.repo,
                short(pin),
                short(&have)
            );
        }
    }
    if warned {
        println!("  run `herdr-lazy sync` to restore the pinned commits.");
    }
    Ok(())
}

/// Add an entry to the list, returning what to tell the user.
///
/// Returns a message rather than printing, because the manage pane calls this while it owns
/// the screen — a stray `println!` there corrupts the display.
pub(crate) fn add_to_list(spec: &str) -> io::Result<String> {
    if !looks_like_entry(spec) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("`{}` is not an owner/repo entry", spec),
        ));
    }
    migrate_legacy_bundle()?;
    let p = bundle_path();
    ensure_parent(&p)?;
    let mut existing = match read_local_text(&p, "plugin list") {
        Ok(body) => body,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    // An unpinned addition beside an existing pin would let update move
    // the same installation. Compare repositories using the bytes we will edit.
    let wanted = Spec::parse(spec);
    if bundle_lines(&existing).iter().any(|line| {
        line == spec
            || (wanted.reference.is_none()
                && same_plugin_path(&Spec::parse(line).repo, &wanted.repo))
    }) {
        return Ok(format!("{spec} is already in your list"));
    }
    if !existing.is_empty() && !existing.ends_with('\n') {
        existing.push('\n');
    }
    existing.push_str(spec);
    existing.push('\n');
    write_local_text(&p, &existing, "plugin list")?;
    Ok(format!("added {} to your list", spec))
}

// GitHub owner and repository names ignore case. Paths inside the repository do not.
fn plugin_path_parts(repo: &str) -> (&str, &str) {
    let end = repo
        .match_indices('/')
        .nth(1)
        .map_or(repo.len(), |(i, _)| i);
    repo.split_at(end)
}

fn same_plugin_path(left: &str, right: &str) -> bool {
    let (left_root, left_path) = plugin_path_parts(left);
    let (right_root, right_path) = plugin_path_parts(right);
    left_root.eq_ignore_ascii_case(right_root) && left_path == right_path
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ListMergeResult {
    pub(crate) added: usize,
    pub(crate) updated: usize,
}

/// Merge profile entries into a list after an explicit user choice.
///
/// A profile never calls this as part of discovery or sync. Existing global entries are kept
/// unless the caller deliberately chooses merge; when the same repository has a different pin,
/// the profile's pin becomes the global one and is reported as an update.
pub(crate) fn merge_specs_into_global_list(specs: &[Spec]) -> io::Result<ListMergeResult> {
    migrate_legacy_bundle()?;
    merge_specs_into_list(&bundle_path(), specs)
}

fn merge_specs_into_list(path: &Path, specs: &[Spec]) -> io::Result<ListMergeResult> {
    let existing = match read_local_text(path, "plugin list") {
        Ok(body) => body,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let mut lines: Vec<String> = existing.lines().map(str::to_string).collect();
    let mut result = ListMergeResult::default();

    for spec in specs {
        if let Some(line) = lines.iter_mut().find(|line| {
            let trimmed = line.trim();
            !trimmed.is_empty()
                && !trimmed.starts_with('#')
                && Spec::parse(trimmed).repo == spec.repo
        }) {
            if line.trim() != spec.display() {
                *line = spec.display();
                result.updated += 1;
            }
        } else {
            lines.push(spec.display());
            result.added += 1;
        }
    }

    if result == ListMergeResult::default() {
        return Ok(result);
    }

    ensure_parent(path)?;
    let mut body = lines.join("\n");
    body.push('\n');
    validate_local_text_size(body.as_bytes(), "plugin list", path)?;
    write_bytes_atomically(path, body.as_bytes())?;
    Ok(result)
}

/// Which of an extra's plugins a list does not already declare.
///
/// Compared by repo rather than by line, so an entry the user has pinned (`owner/repo@v1`)
/// counts as present — re-adding it unpinned would quietly undo their pin on the next sync.
fn fresh_plugins(e: &extras::Extra, existing: &[String]) -> Vec<String> {
    unlisted_entries(&e.plugins, existing)
}

fn unlisted_entries(entries: &[String], existing: &[String]) -> Vec<String> {
    fn key(entry: &str) -> (String, String) {
        let spec = Spec::parse(entry);
        let (root, path) = plugin_path_parts(&spec.repo);
        (root.to_ascii_lowercase(), path.to_owned())
    }
    let mut listed: std::collections::HashSet<_> = existing.iter().map(|e| key(e)).collect();
    entries
        .iter()
        .filter(|e| listed.insert(key(e)))
        .cloned()
        .collect()
}

/// Append an extra's plugins to the list, under the comment naming it. Returns what was added,
/// which is empty when the list already covers the whole extra.
///
/// Skipping what is already listed is what makes this safe to press twice: the same extra
/// applied again is a no-op rather than a second copy of its entries. The header is only
/// written when there is something to write under it, so a repeat leaves no orphan comment.
pub(crate) fn add_extra_to_list(e: &extras::Extra) -> io::Result<Vec<String>> {
    migrate_legacy_bundle()?;
    add_extra_at(&bundle_path(), e)
}

/// The whole of the above, against a given file — so the write can be tested against a real
/// one without an environment variable that other tests would race on.
fn add_extra_at(p: &Path, e: &extras::Extra) -> io::Result<Vec<String>> {
    append_unlisted(p, &e.header(), &e.plugins)
}

fn append_unlisted(p: &Path, header: &str, entries: &[String]) -> io::Result<Vec<String>> {
    let mut body = match read_local_text(p, "plugin list") {
        Ok(body) => body,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let fresh = unlisted_entries(entries, &bundle_lines(&body));
    if fresh.is_empty() {
        return Ok(fresh);
    }
    ensure_parent(p)?;
    // A blank line separates the block from what is above it — but only when there is
    // something above it, so a list created by this does not start with an empty line.
    if !body.is_empty() {
        if !body.ends_with('\n') {
            body.push('\n');
        }
        body.push('\n');
    }
    body.push_str(header);
    body.push('\n');
    for pl in &fresh {
        body.push_str(pl);
        body.push('\n');
    }
    write_local_text(p, &body, "plugin list")?;
    Ok(fresh)
}

/// What a plugin's manifest says about whether it can be installed here.
#[derive(PartialEq, Debug)]
pub(crate) enum BuildCheck {
    /// A build step this machine's herdr cannot run: a bare `cargo`, which is not on the PATH
    /// herdr builds with.
    NeedsCargoOnPath,
    /// No build step at all, or one whose program is not `cargo`. Says nothing about whether
    /// the build succeeds — only that the known trap is not present.
    Fine,
    /// The manifest could not be read. Says nothing at all.
    Unknown,
}

/// Read `herdr-plugin.toml` from a repository and look for the one install failure this project
/// can predict.
///
/// herdr runs plugin builds with a minimal PATH that excludes `~/.cargo/bin`, so a build of
/// `["cargo", "build", "--release"]` fails on machines where Rust works perfectly in the user's
/// own shell. It is why `scripts/fetch-or-build.sh` exists and why `herdr-spreader` is not in
/// the default set.
///
/// Deliberately narrow. Telling someone a working plugin cannot install would send them away
/// from something that works, which is worse than saying nothing — so anything this cannot read
/// confidently, including a build routed through a shell or a script that may find cargo
/// elsewhere, is `Fine`.
pub(crate) fn build_check(repo: &str) -> BuildCheck {
    match github::raw_file(repo, None, "herdr-plugin.toml") {
        Some(toml) => classify_build(&toml),
        None => BuildCheck::Unknown,
    }
}

/// The reading half of `build_check`, split out so it can be tested against real manifests.
///
/// Never warns on Windows. The minimal build PATH is a thing observed on Unix; Windows plugins
/// may use a native build command or a platform-specific fallback such as this repository's
/// checksum-verified fetch script. Warning there would be a false alarm about a plugin that
/// works — the failure this check exists to prevent.
fn classify_build(toml: &str) -> BuildCheck {
    if cfg!(target_os = "windows") {
        return BuildCheck::Fine;
    }
    // A `[[build]]` entry is judged only once it is complete: `platforms` may be written either
    // side of `command`, and deciding at the `command` line would misread a Windows-only cargo
    // build as one that runs here.
    #[derive(Default)]
    struct Entry {
        program: String,
        platforms: Option<String>,
    }
    let verdict = |e: &Entry| {
        let runs_here = match &e.platforms {
            Some(p) => p.contains(current_platform()),
            None => true, // no `platforms` means every platform
        };
        runs_here && (e.program == "cargo" || e.program.ends_with("/cargo"))
    };

    let mut current: Option<Entry> = None;
    for raw in toml.lines() {
        let line = raw.trim();
        if line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            if let Some(e) = current.take() {
                if verdict(&e) {
                    return BuildCheck::NeedsCargoOnPath;
                }
            }
            if line.starts_with("[[build]]") {
                current = Some(Entry::default());
            }
            continue;
        }
        let Some(e) = current.as_mut() else { continue };
        if line.starts_with("platforms") {
            e.platforms = Some(line.to_string());
        } else if line.starts_with("command") {
            // First quoted string after `command =` is the program.
            e.program = line.split('"').nth(1).unwrap_or_default().to_string();
        }
    }
    if let Some(e) = current {
        if verdict(&e) {
            return BuildCheck::NeedsCargoOnPath;
        }
    }
    BuildCheck::Fine
}

/// Append entries taken from someone else's list, under one comment naming where they came
/// from. Returns what was added, which is empty when your list already covers all of them.
///
/// One comment above the block rather than one per line: the provenance is a fact about the
/// act of taking them, not about each plugin, and a list is meant to stay readable.
pub(crate) fn add_adopted_to_list(spec: &str, entries: &[String]) -> io::Result<Vec<String>> {
    migrate_legacy_bundle()?;
    append_unlisted(&bundle_path(), &format!("# from {spec}"), entries)
}

/// Drop an entry from the list. Does NOT uninstall — that is `sync --prune`.
pub(crate) fn remove_from_list(spec: &str) -> io::Result<String> {
    migrate_legacy_bundle()?;
    let p = bundle_path();
    let content = match read_local_text(&p, "plugin list") {
        Ok(body) => body,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(format!("no plugin list at {}", p.display()))
        }
        Err(error) => return Err(error),
    };
    let mut kept = String::new();
    let mut removed = false;
    for line in content.lines() {
        if line.trim() == spec {
            removed = true;
            continue;
        }
        kept.push_str(line);
        kept.push('\n');
    }
    if !removed {
        return Ok(format!("{} is not in your list", spec));
    }
    write_local_text(&p, &kept, "plugin list")?;
    Ok(format!(
        "dropped {} from your list (still installed; `sync --prune` uninstalls it)",
        spec
    ))
}

fn cmd_add(spec: &str) -> io::Result<()> {
    println!("{}", add_to_list(spec)?);
    println!("run `herdr-lazy sync` to apply.");
    Ok(())
}

fn cmd_remove(spec: &str) -> io::Result<()> {
    println!("{}", remove_from_list(spec)?);
    Ok(())
}

fn print_help() {
    println!("herdr-lazy — be lazy: a curated plugin distro & manager for herdr\n");
    println!("USAGE: herdr-lazy <command>\n");
    println!("  -V, --version     print the herdr-lazy version");
    println!("  probe [--raw]     verify the plugin <-> herdr CLI bridge (run this first)");
    println!("  init [--force] [--extras <id,…>] [--from <owner/repo[@ref]>] [--dry-run]");
    println!("                    write the default bundle, or adopt someone else's list");
    println!("  extras            list the opt-in extras you can pass to `init --extras`");
    println!("  doctor            check that every entry in your list still resolves");
    println!("  check [--fail] [--json]  report plugin state without changing anything");
    println!("  list              show desired plugins");
    println!("  install [<repo>…] install what is missing, restore drifted pins");
    println!("  sync [--prune]    the same, plus --prune to remove what is not listed");
    println!("  update [<repo>…]  re-resolve unpinned entries to their latest commit");
    println!("  restore [--previous] [<repo>…] put plugins back to a lockfile");
    println!("                    --previous uses the newest saved lockfile");
    println!("  ui                open the manage pane (also `manage`)");
    println!("  starter           open the workspace starter pane");
    println!("  open-pane <name>  open a declared pane from an action");
    println!("  add <owner/repo>  add a plugin to the bundle");
    println!("  remove <owner/repo>  remove a plugin from the bundle");
    println!("  lock              write the lockfile from the current bundle");
    println!("  auto-sync [on|off]  install missing plugins automatically when herdr starts");
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let cmd = args.get(1).map(|s| s.as_str()).unwrap_or("help");
    if matches!(cmd, "--version" | "-V") {
        println!("herdr-lazy {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let rest: Vec<&str> = args.iter().skip(2).map(|s| s.as_str()).collect();

    let result = match cmd {
        "probe" => cmd_probe(rest.contains(&"--raw") || rest.contains(&"--verbose")),
        "startup" => cmd_startup(),
        "event" => cmd_event(),
        "auto-sync" => cmd_auto_sync(rest.first().copied()),
        "init" => cmd_init(
            rest.contains(&"--force"),
            &extras_arg(&rest),
            from_arg(&rest),
            rest.contains(&"--dry-run"),
        ),
        "extras" => cmd_extras(),
        "doctor" => cmd_doctor(),
        "check" => cmd_check(rest.contains(&"--fail"), rest.contains(&"--json")),
        "list" => cmd_list(),
        // `install` is what people look for; `sync` is what the operation is. Both, rather
        // than choosing and leaving the other as a dead end.
        "install" | "sync" => {
            let targets: Vec<&str> = rest
                .iter()
                .copied()
                .filter(|a| !a.starts_with("--"))
                .collect();
            cmd_sync(rest.contains(&"--prune"), &targets)
        }
        "ui" | "manage" => ui::run(),
        "starter" => starter_ui::run(),
        "open-pane" => match rest.first() {
            Some(entrypoint) => cmd_open_pane(entrypoint),
            None => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "usage: herdr-lazy open-pane <manage|starter>",
            )),
        },
        "restore" => {
            let previous = rest.contains(&"--previous");
            let targets: Vec<&str> = rest
                .iter()
                .copied()
                .filter(|a| !a.starts_with("--"))
                .collect();
            if previous {
                cmd_restore_previous(&targets)
            } else {
                cmd_restore(&targets)
            }
        }
        "update" => {
            let targets: Vec<&str> = rest
                .iter()
                .copied()
                .filter(|a| !a.starts_with("--"))
                .collect();
            cmd_update(&targets)
        }
        "add" => match rest.first() {
            Some(spec) => cmd_add(spec),
            None => {
                eprintln!("usage: herdr-lazy add <owner/repo>");
                Ok(())
            }
        },
        "remove" => match rest.first() {
            Some(spec) => cmd_remove(spec),
            None => {
                eprintln!("usage: herdr-lazy remove <owner/repo>");
                Ok(())
            }
        },
        "lock" => match desired_plugins_result() {
            Ok(desired) => {
                let specs: Vec<Spec> = desired.iter().map(|l| Spec::parse(l)).collect();
                installed_plugins()
                    .map_err(io::Error::other)
                    .and_then(|installed| write_lock(&specs, &installed))
            }
            Err(error) => Err(error),
        },
        _ => {
            print_help();
            Ok(())
        }
    };

    if let Err(e) = result {
        eprintln!("error: {}", e);
        let code = if cmd == "check" && e.kind() == io::ErrorKind::InvalidData {
            2
        } else {
            1
        };
        std::process::exit(code);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_dir_wire_requires_success_and_one_absolute_utf8_path() {
        #[cfg(windows)]
        let path = r"C:\ fixture directory ";
        #[cfg(not(windows))]
        let path = "/ fixture directory ";
        for ending in ["", "\n", "\r\n"] {
            let wire = format!("{path}{ending}");
            assert_eq!(
                parse_config_dir_response(true, wire.as_bytes()),
                Ok(PathBuf::from(path))
            );
            assert!(parse_config_dir_response(false, wire.as_bytes()).is_err());
        }
        for invalid in [
            "",
            "relative",
            "\n",
            " ",
            " /absolute",
            &format!("{path}\n\n"),
            &format!("{path}\r"),
            &format!("{path}\nother"),
            &format!("{path}\u{1b}"),
            &format!("{path}\0"),
        ] {
            assert!(
                parse_config_dir_response(true, invalid.as_bytes()).is_err(),
                "{invalid:?}"
            );
        }
        let mut invalid = path.as_bytes().to_vec();
        invalid.push(0xff);
        assert!(parse_config_dir_response(true, &invalid).is_err());
    }

    /// Verbatim from `herdr plugin list --json` (herdr 0.7.4), trimmed of long arrays.
    const LINKED_LOCAL: &str = r#"{"id":"cli:plugin","result":{"plugins":[{"actions":[{"command":["target/release/herdr-lazy","init"],"contexts":["workspace"],"id":"init","title":"Lazy: install curated defaults"}],"build":[{"command":["cargo","build","--release"]}],"description":"Be lazy","enabled":true,"manifest_path":"/Users/n/work/herdr-lazy/herdr-plugin.toml","min_herdr_version":"0.7.0","name":"herdr-lazy","platforms":["macos"],"plugin_id":"herdr-lazy","plugin_root":"/Users/n/work/herdr-lazy","source":{"kind":"local"},"version":"0.1.0"}],"type":"plugin_list"}}"#;

    const EMPTY: &str = r#"{"id":"cli:plugin","result":{"plugins":[],"type":"plugin_list"}}"#;

    fn installed(name: &str, kind: &str, source_values: &[&str]) -> Installed {
        Installed {
            plugin_id: format!("test.{}", name),
            name: name.to_string(),
            enabled: true,
            source_kind: kind.to_string(),
            slug: None,
            resolved_commit: None,
            source_values: source_values.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    /// As herdr records a github install: `owner` and `repo` are separate fields.
    fn from_github(owner: &str, repo: &str) -> Installed {
        Installed {
            plugin_id: repo.to_string(),
            name: repo.to_string(),
            enabled: true,
            source_kind: "github".to_string(),
            slug: Some(format!("{}/{}", owner, repo)),
            resolved_commit: Some("10e93033263549600e75119c5617dac48137d011".to_string()),
            source_values: vec![owner.to_string(), repo.to_string(), "github".to_string()],
            ..Default::default()
        }
    }

    fn installed_at(owner: &str, repo: &str, ms: u64) -> Installed {
        let mut p = from_github(owner, repo);
        p.installed_unix_ms = Some(ms);
        p
    }

    fn market_entry(name: &str, pushed_at: &str) -> registry::Entry {
        registry::Entry {
            full_name: name.to_string(),
            pushed_at: pushed_at.to_string(),
            ..Default::default()
        }
    }

    /// Verbatim `source` for a real github install (herdr 0.7.4). `owner` and `repo` are
    /// SEPARATE fields — there is no joined "owner/repo" string anywhere in the payload.
    /// Flattening source strings and comparing to "owner/repo" therefore never matches, which
    /// is exactly the bug this test pins down: it silently degraded every github plugin to a
    /// weak name-only match, and weak matches are invisible to `--prune`.
    const GITHUB_INSTALL: &str = r#"{"id":"cli:plugin","result":{"plugins":[{"enabled":true,"name":"herdr-file-viewer","plugin_id":"herdr-file-viewer","plugin_root":"/c/plugins/github/herdr-file-viewer-c993314e2614","source":{"installed_unix_ms":1784546174080,"kind":"github","managed_path":"/c/plugins/github/herdr-file-viewer-c993314e2614","owner":"smarzban","repo":"herdr-file-viewer","resolved_commit":"10e93033263549600e75119c5617dac48137d011"},"version":"1.13.0"}],"type":"plugin_list"}}"#;

    #[test]
    fn parses_github_source_shape() {
        let ps = parse_plugin_list(GITHUB_INSTALL).expect("real github payload should parse");
        assert_eq!(ps[0].slug.as_deref(), Some("smarzban/herdr-file-viewer"));
        assert_eq!(
            ps[0].resolved_commit.as_deref(),
            Some("10e93033263549600e75119c5617dac48137d011")
        );
        assert_eq!(ps[0].source_kind, "github");
    }

    #[test]
    fn parses_herdr_version_floors_and_version_output() {
        let minimum = HerdrVersion::parse("0.7.0").expect("three numeric components");
        assert_eq!(
            HerdrVersion::parse("herdr 0.7.4"),
            Some(HerdrVersion {
                major: 0,
                minor: 7,
                patch: 4,
            })
        );
        assert_eq!(
            HerdrVersion::parse("herdr 0.7.5-preview.2026-07-21"),
            Some(HerdrVersion {
                major: 0,
                minor: 7,
                patch: 5,
            })
        );
        assert!(minimum < HerdrVersion::parse("0.8.0").unwrap());
        assert_eq!(HerdrVersion::parse("herdr unavailable"), None);
        assert_eq!(HerdrVersion::parse("0.7"), None);
        assert_eq!(HerdrVersion::parse("0x.7.4"), None);
        assert_eq!(HerdrVersion::parse("0.7.4oops"), None);
        assert_eq!(HerdrVersion::parse("0.7.4.1"), None);
        assert_eq!(minimum.to_string(), "0.7.0");
    }

    #[test]
    fn parses_the_plugin_herdr_floor() {
        let ps = parse_plugin_list(LINKED_LOCAL).expect("real payload should parse");
        assert_eq!(
            ps[0].min_herdr_version,
            Some(HerdrVersion {
                major: 0,
                minor: 7,
                patch: 0,
            })
        );
    }

    #[test]
    fn github_install_is_a_strong_match() {
        let ps = parse_plugin_list(GITHUB_INSTALL).unwrap();
        assert_eq!(
            ps[0].matches(&Spec::parse("smarzban/herdr-file-viewer")),
            Match::Strong,
            "owner+repo must be joined into a slug, or --prune can never act on github plugins"
        );
    }

    #[test]
    fn slug_match_beats_a_same_named_repo_from_another_owner() {
        let p = from_github("smarzban", "herdr-file-viewer");
        assert_eq!(
            p.matches(&Spec::parse("impostor/herdr-file-viewer")),
            Match::Weak
        );
        assert_eq!(
            p.matches(&Spec::parse("smarzban/herdr-file-viewer")),
            Match::Strong
        );
    }

    #[test]
    fn subdir_spec_matches_its_parent_repo_slug() {
        let p = from_github("owner", "repo");
        assert_eq!(
            p.matches(&Spec::parse("owner/repo/plugins/x")),
            Match::Strong
        );
        // ...but a different repo that merely shares a prefix must not.
        assert_eq!(p.matches(&Spec::parse("owner/repo-other")), Match::None);
    }

    #[test]
    fn parses_real_list_output() {
        let ps = parse_plugin_list(LINKED_LOCAL).expect("real payload should parse");
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].plugin_id, "herdr-lazy");
        assert_eq!(ps[0].name, "herdr-lazy");
        assert_eq!(ps[0].source_kind, "local");
        assert!(ps[0].enabled);
        assert_eq!(ps[0].source_values, vec!["local".to_string()]);
        assert_eq!(ps[0].slug, None, "a local link has no owner/repo");
        assert_eq!(ps[0].resolved_commit, None);
    }

    #[test]
    fn parses_empty_list() {
        assert!(parse_plugin_list(EMPTY).unwrap().is_empty());
    }

    #[test]
    fn rejects_unparseable_output() {
        assert!(parse_plugin_list("No plugins installed.").is_err());
        assert!(parse_plugin_list(r#"{"result":{}}"#).is_err());
    }

    fn at_commit(commit: Option<&str>) -> Installed {
        let mut p = from_github("owner", "repo");
        p.resolved_commit = commit.map(|c| c.to_string());
        p
    }

    /// The bug this pins down: an entry pinned to one commit, but sitting at another, was
    /// reported "present" and never repaired, so `sync` could not actually reproduce a bundle.
    /// `startup` acts only on this set, so it must be exactly "missing or drifted" — an
    /// installed, on-pin plugin appearing here would make every launch do needless work.
    /// `from_github` installs commit `10e9303…`; a pin to any other commit is drift.
    #[test]
    fn pending_work_is_only_missing_and_drifted() {
        const INSTALLED: &str = "10e93033263549600e75119c5617dac48137d011";
        let desired: Vec<Spec> = [
            "owner/here".to_string(),
            "owner/gone".to_string(),
            "owner/moved@deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string(),
            format!("owner/pinned-ok@{}", INSTALLED),
        ]
        .iter()
        .map(|l| Spec::parse(l))
        .collect();
        let installed = vec![
            from_github("owner", "here"),
            from_github("owner", "moved"), // installed at INSTALLED, pinned elsewhere -> drift
            from_github("owner", "pinned-ok"), // installed at exactly its pin -> satisfied
        ];
        let pending = pending_work(&desired, &installed);
        let repos: Vec<String> = pending.iter().map(|s| s.repo.clone()).collect();
        assert!(
            repos.iter().any(|r| r == "owner/gone"),
            "missing is pending"
        );
        assert!(
            repos.iter().any(|r| r == "owner/moved"),
            "drifted pin is pending"
        );
        assert!(
            !repos.iter().any(|r| r == "owner/here"),
            "a satisfied entry is not pending"
        );
        assert!(
            !repos.iter().any(|r| r == "owner/pinned-ok"),
            "an entry sitting on its pin is not pending"
        );
    }

    #[test]
    fn check_reports_local_findings_and_update_hints_together() {
        const DAY_MS: u64 = 86_400_000;
        const INSTALLED_COMMIT: &str = "10e93033263549600e75119c5617dac48137d011";
        let desired = vec![
            Spec::parse("owner/missing"),
            Spec::parse("owner/drifted@deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
            Spec::parse("owner/disabled"),
            Spec::parse("owner/moved"),
            Spec::parse("owner/current"),
            Spec::parse("owner/review@v1"),
        ];
        let mut disabled = installed_at("owner", "disabled", 20_000 * DAY_MS);
        disabled.enabled = false;
        let installed = vec![
            installed_at("owner", "drifted", 20_000 * DAY_MS),
            disabled,
            installed_at("owner", "moved", 20_000 * DAY_MS),
            installed_at("owner", "current", 20_010 * DAY_MS),
            installed_at("owner", "review", 20_000 * DAY_MS),
        ];
        let market = vec![
            market_entry("owner/disabled", "1970-01-01T00:00:00Z"),
            market_entry("owner/moved", "2024-10-05T00:00:00Z"),
            market_entry("owner/current", "1970-01-01T00:00:00Z"),
            market_entry("owner/review", "2024-10-05T00:00:00Z"),
        ];

        let items = check_items(&desired, &installed, &market, true);
        let item = |repo: &str| {
            items
                .iter()
                .find(|item| item.spec.repo == repo)
                .unwrap_or_else(|| panic!("missing check item for {}", repo))
        };

        assert!(item("owner/missing").missing);
        assert_eq!(
            item("owner/drifted").drifted.as_deref(),
            Some(INSTALLED_COMMIT)
        );
        assert!(item("owner/disabled").disabled);
        assert_eq!(item("owner/moved").update, UpdateStatus::MaybeAvailable);
        assert_eq!(item("owner/current").update, UpdateStatus::Current);
        assert!(item("owner/review").pin_unverifiable);
        assert_eq!(item("owner/review").update, UpdateStatus::NotApplicable);
        assert_eq!(
            items.iter().filter(|item| item.healthy()).count(),
            1,
            "only the enabled, current, strongly matched entry is healthy"
        );
    }

    #[test]
    fn quiet_is_reported_without_making_a_current_plugin_unhealthy() {
        const DAY_MS: u64 = 86_400_000;
        let desired = vec![Spec::parse("owner/quiet")];
        let installed = vec![installed_at("owner", "quiet", 10 * DAY_MS)];
        let market = vec![market_entry("owner/quiet", "1970-01-01T00:00:00Z")];

        let items = check_items_at(&desired, &installed, &market, true, 20_000);
        assert!(
            items[0].healthy(),
            "quiet is not a failure or quality score"
        );
        assert!(matches!(
            items[0].maintenance,
            registry::MaintenanceStatus::Known { quiet: true, .. }
        ));
    }

    #[test]
    fn uncertain_marketplace_data_never_reports_current() {
        const DAY_MS: u64 = 86_400_000;
        let desired = vec![Spec::parse("owner/current")];
        let installed = vec![installed_at("owner", "current", 20_000 * DAY_MS)];
        let market = vec![market_entry("owner/current", "1970-01-01T00:00:00Z")];

        let items = check_items(&desired, &installed, &market, false);
        assert_eq!(
            items[0].update,
            UpdateStatus::Unknown("marketplace data is stale or unavailable".to_string())
        );
        assert!(!items[0].healthy());
        assert!(items[0].uncertain());
    }

    #[test]
    fn weak_matches_are_visible_as_identity_uncertainty() {
        let desired = vec![Spec::parse("other/repo")];
        let installed = vec![installed("repo", "local", &[])];
        let items = check_items(&desired, &installed, &[], true);

        assert!(items[0].weak_match);
        assert_eq!(items[0].update, UpdateStatus::NotApplicable);
        assert!(!items[0].healthy());
        assert!(items[0].uncertain());
    }

    #[test]
    fn check_reads_a_legacy_list_without_migrating_it() {
        let root = env::temp_dir().join(format!("herdr-lazy-check-legacy-{}", std::process::id()));
        let current = root.join("current/plugins.list");
        let legacy = root.join("legacy/plugins.list");
        let body = b"# kept in place\nowner/repo\n";
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, body).unwrap();

        let (specs, path) = read_check_specs(&current, Some(&legacy)).unwrap();

        assert_eq!(specs, vec![Spec::parse("owner/repo")]);
        assert_eq!(path, legacy);
        assert!(!current.exists(), "read-only check must not create a list");
        assert_eq!(fs::read(&legacy).unwrap(), body);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn manage_observes_legacy_only_for_a_missing_default_list() {
        let current = scratch_lock("manage-legacy").with_file_name("plugins.list");
        let legacy = current.with_file_name("old").join("plugins.list");
        let observe = || observe_bundle_at(current.clone(), Some(&legacy));
        assert!(observe().unwrap().contents.is_none());
        fs::create_dir(legacy.parent().unwrap()).unwrap();
        fs::write(&legacy, [0xff]).unwrap();
        assert!(observe().is_err());
        fs::write(&legacy, "org/beta@v1\n").unwrap();
        let before = observe().unwrap();
        assert_eq!(before.lines(), &["org/beta@v1"]);
        assert!(before.from_legacy);
        assert!(!current.exists());
        assert!(observe_bundle_at(current.clone(), None)
            .unwrap()
            .contents
            .is_none());

        fs::copy(&legacy, &current).unwrap();
        let after = observe().unwrap();
        assert_eq!(after.lines(), before.lines());
        assert!(after != before);
        fs::write(&current, "").unwrap();
        fs::write(&legacy, [0xff]).unwrap();
        assert_eq!(observe().unwrap().contents, Some(vec![]));
        clean_scratch_lock(&current);
    }

    #[test]
    fn nothing_pending_when_everything_matches() {
        let desired = vec![Spec::parse("owner/a"), Spec::parse("owner/b")];
        let installed = vec![from_github("owner", "a"), from_github("owner", "b")];
        assert!(pending_work(&desired, &installed).is_empty());
    }

    #[test]
    fn a_pinned_entry_at_the_wrong_commit_is_drift() {
        let spec = Spec::parse("owner/repo@a8f86ec4103bc367b52e547b492483f3b792a952");
        let p = at_commit(Some("f32b0825f12543c1d03e54fb10d1741c40d66cdc"));
        assert_eq!(
            pin_state(&spec, &p),
            PinState::Drifted {
                have: "f32b0825f12543c1d03e54fb10d1741c40d66cdc".to_string()
            }
        );
    }

    #[test]
    fn a_pinned_entry_at_the_right_commit_is_satisfied() {
        let sha = "a8f86ec4103bc367b52e547b492483f3b792a952";
        assert_eq!(
            pin_state(
                &Spec::parse(&format!("owner/repo@{}", sha)),
                &at_commit(Some(sha))
            ),
            PinState::Satisfied
        );
        // An abbreviated pin is satisfied by the full commit it prefixes.
        assert_eq!(
            pin_state(&Spec::parse("owner/repo@a8f86ec"), &at_commit(Some(sha))),
            PinState::Satisfied
        );
        // ...but a similar-looking prefix that does not match is still drift.
        assert!(matches!(
            pin_state(&Spec::parse("owner/repo@a8f86ff"), &at_commit(Some(sha))),
            PinState::Drifted { .. }
        ));
    }

    #[test]
    fn an_unpinned_entry_never_drifts() {
        assert_eq!(
            pin_state(&Spec::parse("owner/repo"), &at_commit(Some("f32b0825f125"))),
            PinState::Satisfied
        );
    }

    /// Tags and branches resolve to a commit at install time and are not echoed back, so there
    /// is nothing to compare — say so rather than reinstalling on every sync.
    #[test]
    fn tag_and_branch_pins_are_unverifiable() {
        for r in ["v1.13.0", "main", "release-2"] {
            assert_eq!(
                pin_state(
                    &Spec::parse(&format!("owner/repo@{}", r)),
                    &at_commit(Some("f32b0825f125"))
                ),
                PinState::Unverifiable,
                "{} should be unverifiable",
                r
            );
        }
        // A local link has no commit at all.
        assert_eq!(
            pin_state(&Spec::parse("owner/repo@a8f86ec4103b"), &at_commit(None)),
            PinState::Unverifiable
        );
    }

    #[test]
    fn commit_refs_are_told_apart_from_names() {
        assert!(is_commit_ref("a8f86ec"));
        assert!(is_commit_ref("a8f86ec4103bc367b52e547b492483f3b792a952"));
        assert!(!is_commit_ref("v1.0.0"));
        assert!(!is_commit_ref("main"));
        assert!(!is_commit_ref("abc123"), "too short to be unambiguous");
        // `deadbee` is hex and 7 chars — a legitimate abbreviated commit, and also a plausible
        // branch name. Treating it as a commit is the safe reading: it gets verified.
        assert!(is_commit_ref("deadbee"));
    }

    #[test]
    fn short_abbreviates_shas_but_not_tags() {
        assert_eq!(
            short("10e93033263549600e75119c5617dac48137d011"),
            "10e930332635"
        );
        // A `--ref` may be a tag or branch; truncating those would be misleading.
        assert_eq!(short("v1.13.0"), "v1.13.0");
        assert_eq!(short("release-candidate-2"), "release-candidate-2");
        assert_eq!(short("abc123"), "abc123");
    }

    /// `update` must leave pinned entries alone: a pin says "this commit", and moving it
    /// silently would make the lockfile disagree with the bundle.
    #[test]
    fn pinned_entries_are_distinguishable_from_floating_ones() {
        let bundle = ["owner/a", "owner/b@9f3c1ab", "owner/c"];
        let specs: Vec<Spec> = bundle.iter().map(|l| Spec::parse(l)).collect();
        let floating: Vec<&str> = specs
            .iter()
            .filter(|s| s.reference.is_none())
            .map(|s| s.repo.as_str())
            .collect();
        assert_eq!(floating, vec!["owner/a", "owner/c"]);
    }

    /// herdr has a first-class binding type for actions but none for panes, so panes go
    /// through `type = "shell"` and the CLI. Getting this wrong writes a config line herdr
    /// silently ignores — the user presses the key and nothing happens, with no error.
    #[test]
    fn actions_and_panes_produce_different_bindings() {
        let (kind, cmd) =
            BindTarget::Action("projects".into()).toml_fields("cloudmanic.herdr-plus");
        assert_eq!(kind, "plugin_action");
        assert_eq!(cmd, "cloudmanic.herdr-plus.projects");

        let (kind, cmd) = BindTarget::Pane("list".into()).toml_fields("triage");
        assert_eq!(
            kind, "shell",
            "herdr has no keybinding type for opening a pane"
        );
        assert_eq!(
            cmd,
            "herdr plugin pane open --plugin triage --entrypoint list"
        );
    }

    #[test]
    fn a_bind_target_reports_its_id() {
        assert_eq!(BindTarget::Action("a".into()).id(), "a");
        assert_eq!(BindTarget::Pane("p".into()).id(), "p");
    }

    /// Refusing on a conflict is the whole safety story for writing to someone's herdr
    /// config: a second `[[keys.command]]` on the same key silently shadows the first, and
    /// the user would have no idea which binding they lost.
    #[test]
    fn existing_bindings_are_detected() {
        let config = r#"
onboarding = false

[[keys.command]]
key = "prefix+shift+l"
type = "plugin_action"
command = "herdr-lazy.manage"

# a commented-out one must not count
# key = "prefix+shift+z"

[[keys.command]]
key   =    "ctrl+alt+g"
command = "something.else"
"#;
        let keys = bound_keys(config);
        assert!(keys.contains(&"prefix+shift+l".to_string()));
        assert!(
            keys.contains(&"ctrl+alt+g".to_string()),
            "whitespace around = must not hide a binding"
        );
        assert!(
            !keys.contains(&"prefix+shift+z".to_string()),
            "a commented line is not a binding"
        );
    }

    #[test]
    fn an_empty_config_has_no_bindings() {
        assert!(bound_keys("").is_empty());
        assert!(bound_keys("onboarding = false\n[ui]\nx = 1\n").is_empty());
    }

    #[test]
    fn only_a_missing_bind_config_is_treated_as_empty() {
        let config = scratch_lock("bind-config-read").with_file_name("config.toml");
        assert_eq!(read_bind_config(&config).unwrap(), "");

        fs::write(&config, vec![b'x'; MAX_LOCAL_INPUT_BYTES as usize + 1]).unwrap();
        let before = fs::read(&config).unwrap();
        let error = read_bind_config(&config).unwrap_err();
        assert!(error.contains("exceeds 65536 bytes"));
        assert_eq!(fs::read(&config).unwrap(), before);
        clean_scratch_lock(&config);
    }

    /// The config path comes from the socket herdr itself told us about, so a user with
    /// XDG_CONFIG_HOME pointed elsewhere does not get a second config file herdr never reads.
    #[test]
    fn config_path_sits_beside_the_socket() {
        // Safety: single-threaded test, and the variable is read immediately.
        unsafe { env::set_var("HERDR_SOCKET_PATH", "/somewhere/odd/herdr.sock") };
        assert_eq!(
            herdr_config_path(),
            Some(PathBuf::from("/somewhere/odd/config.toml"))
        );
        unsafe { env::remove_var("HERDR_SOCKET_PATH") };
        assert_eq!(herdr_config_path(), None, "no socket, no guessing");
    }

    #[test]
    fn the_lock_always_sits_beside_the_list() {
        // Wherever the list is moved, the lock follows into the same directory, so a dotfiles
        // user gets both in their repo rather than the lock stranded in herdr's config dir.
        assert_eq!(
            lock_beside(Path::new("/home/me/dotfiles/herdr/plugins.list")),
            Path::new("/home/me/dotfiles/herdr/plugins.lock")
        );
        assert_eq!(
            lock_beside(Path::new("plugins.list")),
            Path::new("plugins.lock")
        );
    }

    #[test]
    fn lock_history_uses_numeric_suffixes_next_to_the_active_lock() {
        let lock = Path::new("/home/me/dotfiles/herdr/plugins.lock");
        assert_eq!(
            lock_history_beside(lock, 1),
            Path::new("/home/me/dotfiles/herdr/plugins.lock.1")
        );
        assert_eq!(
            lock_history_beside(lock, MAX_PREVIOUS_LOCKFILES),
            Path::new("/home/me/dotfiles/herdr/plugins.lock.3")
        );
    }

    fn scratch_lock(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("herdr-lazy-lock-{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("plugins.lock")
    }

    fn clean_scratch_lock(lock: &Path) {
        if let Some(dir) = lock.parent() {
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn merging_profile_entries_is_idempotent_and_updates_only_conflicting_repos() {
        let dir = env::temp_dir().join(format!("herdr-lazy-profile-merge-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let list = dir.join("plugins.list");
        fs::write(
            &list,
            "# keep this comment\nowner/existing@old\nowner/untouched\n",
        )
        .unwrap();

        let profile = vec![
            Spec::parse("owner/existing@new"),
            Spec::parse("owner/additional"),
        ];
        assert_eq!(
            merge_specs_into_list(&list, &profile).unwrap(),
            ListMergeResult {
                added: 1,
                updated: 1,
            }
        );
        assert_eq!(
            fs::read_to_string(&list).unwrap(),
            "# keep this comment\nowner/existing@new\nowner/untouched\nowner/additional\n"
        );
        assert_eq!(
            merge_specs_into_list(&list, &profile).unwrap(),
            ListMergeResult::default()
        );
        assert_eq!(
            fs::read_to_string(&list).unwrap(),
            "# keep this comment\nowner/existing@new\nowner/untouched\nowner/additional\n"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn changed_locks_rotate_and_drop_the_oldest_snapshot() {
        let lock = scratch_lock("rotation");
        for body in ["one\n", "two\n", "three\n", "four\n", "five\n"] {
            assert!(write_lock_contents(&lock, body).unwrap());
        }

        assert_eq!(fs::read_to_string(&lock).unwrap(), "five\n");
        assert_eq!(
            fs::read_to_string(lock_history_beside(&lock, 1)).unwrap(),
            "four\n"
        );
        assert_eq!(
            fs::read_to_string(lock_history_beside(&lock, 2)).unwrap(),
            "three\n"
        );
        assert_eq!(
            fs::read_to_string(lock_history_beside(&lock, 3)).unwrap(),
            "two\n"
        );
        assert!(!lock.with_file_name("plugins.lock.4").exists());
        clean_scratch_lock(&lock);
    }

    #[test]
    fn identical_locks_do_not_consume_history_slots() {
        let lock = scratch_lock("unchanged");
        assert!(write_lock_contents(&lock, "one\n").unwrap());
        assert!(!write_lock_contents(&lock, "one\n").unwrap());
        assert!(!lock_history_beside(&lock, 1).exists());

        assert!(write_lock_contents(&lock, "two\n").unwrap());
        assert!(!write_lock_contents(&lock, "two\n").unwrap());
        assert_eq!(
            fs::read_to_string(lock_history_beside(&lock, 1)).unwrap(),
            "one\n"
        );
        clean_scratch_lock(&lock);
    }

    #[test]
    fn hardlinked_history_rejects_noop_and_restore_without_touching_the_family() {
        let lock = scratch_lock("hardlinked-history");
        let history = lock_history_beside(&lock, 1);
        let external = lock.with_file_name("external");
        fs::write(&lock, "owner/current\n").unwrap();
        fs::write(&external, "owner/old\n").unwrap();
        fs::hard_link(&external, &history).unwrap();

        let error = write_lock_contents(&lock, "owner/current\n").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        let error = lock_specs_from(&lock, true).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&lock).unwrap(), b"owner/current\n");
        assert_eq!(fs::read(&history).unwrap(), b"owner/old\n");
        assert_eq!(fs::read(&external).unwrap(), b"owner/old\n");
        clean_scratch_lock(&lock);
    }

    #[test]
    fn oversized_lock_write_preserves_active_and_history() {
        let lock = scratch_lock("oversized-write");
        let history = lock_history_beside(&lock, 1);
        fs::write(&lock, "known-good\n").unwrap();
        fs::write(&history, "older-good\n").unwrap();
        let oversized = "x".repeat(MAX_LOCAL_INPUT_BYTES as usize + 1);

        let error = write_lock_contents(&lock, &oversized).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&lock).unwrap(), "known-good\n");
        assert_eq!(fs::read_to_string(&history).unwrap(), "older-good\n");
        clean_scratch_lock(&lock);
    }

    #[test]
    fn oversized_existing_lock_preserves_every_history_slot() {
        let lock = scratch_lock("oversized-existing-lock");
        let oversized = vec![b'x'; MAX_LOCAL_INPUT_BYTES as usize + 1];
        fs::write(&lock, &oversized).unwrap();
        for generation in 1..=MAX_PREVIOUS_LOCKFILES {
            fs::write(
                lock_history_beside(&lock, generation),
                format!("history-{generation}\n"),
            )
            .unwrap();
        }

        let error = write_lock_contents(&lock, "replacement\n").unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read(&lock).unwrap(), oversized);
        for generation in 1..=MAX_PREVIOUS_LOCKFILES {
            assert_eq!(
                fs::read_to_string(lock_history_beside(&lock, generation)).unwrap(),
                format!("history-{generation}\n")
            );
        }
        clean_scratch_lock(&lock);
    }

    #[test]
    fn oversized_saved_snapshot_aborts_before_rotating_any_slot() {
        let lock = scratch_lock("oversized-saved-snapshot");
        fs::write(&lock, "active\n").unwrap();
        let snapshots = [
            b"history-1\n".to_vec(),
            vec![b'x'; MAX_LOCAL_INPUT_BYTES as usize + 1],
            b"history-3\n".to_vec(),
        ];
        for (index, snapshot) in snapshots.iter().enumerate() {
            fs::write(lock_history_beside(&lock, index + 1), snapshot).unwrap();
        }

        let error = write_lock_contents(&lock, "replacement\n").unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&lock).unwrap(), "active\n");
        for (index, snapshot) in snapshots.iter().enumerate() {
            assert_eq!(
                fs::read(lock_history_beside(&lock, index + 1)).unwrap(),
                *snapshot
            );
        }
        clean_scratch_lock(&lock);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_history_slot_aborts_before_rotating_any_slot() {
        use std::os::unix::fs::symlink;

        let lock = scratch_lock("symlinked-history");
        let first = lock_history_beside(&lock, 1);
        let alias = lock_history_beside(&lock, 2);
        let last = lock_history_beside(&lock, 3);
        fs::write(&lock, "active\n").unwrap();
        fs::write(&first, "history-1\n").unwrap();
        symlink(lock.file_name().unwrap(), &alias).unwrap();
        fs::write(&last, "history-3\n").unwrap();

        let error = write_lock_contents(&lock, "replacement\n").unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_link(&alias).unwrap(), Path::new("plugins.lock"));
        assert_eq!(fs::read_to_string(&lock).unwrap(), "active\n");
        assert_eq!(fs::read_to_string(&first).unwrap(), "history-1\n");
        assert_eq!(fs::read_to_string(&last).unwrap(), "history-3\n");
        clean_scratch_lock(&lock);
    }

    #[cfg(unix)]
    #[test]
    fn active_lock_link_to_history_aborts_before_rotating_any_slot() {
        use std::os::unix::fs::symlink;

        let lock = scratch_lock("active-lock-links-to-history");
        let first = lock_history_beside(&lock, 1);
        let second = lock_history_beside(&lock, 2);
        fs::write(&first, "active\n").unwrap();
        fs::write(&second, "history-2\n").unwrap();
        symlink(first.file_name().unwrap(), &lock).unwrap();

        let error = write_lock_contents(&lock, "replacement\n").unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_link(&lock).unwrap(), Path::new("plugins.lock.1"));
        assert_eq!(fs::read_to_string(&first).unwrap(), "active\n");
        assert_eq!(fs::read_to_string(&second).unwrap(), "history-2\n");
        clean_scratch_lock(&lock);
    }

    #[test]
    fn adopted_init_proposal_deduplicates_extras_before_its_only_write() {
        let extra = extras::Extra {
            id: "fixture".to_string(),
            category: "test".to_string(),
            description: "fixture extra".to_string(),
            plugins: vec!["owner/pinned".to_string(), "owner/new".to_string()],
            source: extras::Source::Bundled,
        };
        let proposal = append_extras_to_body("# adopted\nowner/pinned@v1\n".to_string(), &[extra]);

        assert_eq!(
            proposal,
            "# adopted\nowner/pinned@v1\n\n# extra: fixture — fixture extra\nowner/new\n"
        );
    }

    #[test]
    fn oversized_legacy_list_is_an_error_not_an_empty_migration() {
        let current = scratch_lock("oversized-legacy").with_file_name("current.list");
        let legacy = current.with_file_name("legacy.list");
        let oversized = vec![b'x'; MAX_LOCAL_INPUT_BYTES as usize + 1];
        fs::write(&legacy, &oversized).unwrap();

        let error = migrate_legacy_bundle_at(&current, &legacy).unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!current.exists());
        assert_eq!(fs::read(&legacy).unwrap(), oversized);
        clean_scratch_lock(&current);
    }

    #[test]
    fn bounded_list_writer_refuses_to_create_an_unreadable_result() {
        let list = scratch_lock("oversized-list-write").with_file_name("plugins.list");
        fs::write(&list, "known-good\n").unwrap();
        let oversized = "x".repeat(MAX_LOCAL_INPUT_BYTES as usize + 1);

        let error = write_local_text(&list, &oversized, "plugin list").unwrap_err();

        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(fs::read_to_string(&list).unwrap(), "known-good\n");
        clean_scratch_lock(&list);
    }

    #[cfg(unix)]
    #[test]
    fn bounded_direct_list_write_keeps_existing_symlink_and_inode() {
        use std::os::unix::fs::{symlink, MetadataExt};

        let list = scratch_lock("symlink-write").with_file_name("plugins.list");
        let target = list.with_file_name("dotfiles.list");
        fs::write(&target, "old\n").unwrap();
        let original = fs::metadata(&target).unwrap().ino();
        symlink("dotfiles.list", &list).unwrap();

        write_local_text(&list, "new\n", "plugin list").unwrap();

        assert!(fs::symlink_metadata(&list)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&list).unwrap(), Path::new("dotfiles.list"));
        assert_eq!(fs::read_to_string(&target).unwrap(), "new\n");
        assert_eq!(fs::metadata(&target).unwrap().ino(), original);
        clean_scratch_lock(&list);
    }

    #[cfg(unix)]
    #[test]
    fn legacy_atomic_writer_replaces_the_leaf_not_the_symlink_target() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let path = scratch_lock("atomic-modes");
        let target = path.with_file_name("target");
        fs::write(&target, "old\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o400)).unwrap();
        symlink("target", &path).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;

        write_bytes_atomically(&path, b"private\n").unwrap();
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_file());
        assert_eq!(mode(&path), 0o400);
        assert_eq!(fs::read(&path).unwrap(), b"private\n");
        assert_eq!(fs::read(&target).unwrap(), b"old\n");
        clean_scratch_lock(&path);
    }

    #[cfg(unix)]
    #[test]
    fn failed_direct_write_preserves_symlink_and_target() {
        use std::os::unix::fs::symlink;

        let list = scratch_lock("symlink-write-error").with_file_name("plugins.list");
        let target = list.with_file_name("dotfiles-dir");
        fs::create_dir(&target).unwrap();
        symlink("dotfiles-dir", &list).unwrap();

        assert!(write_local_text(&list, "new\n", "plugin list").is_err());

        assert!(fs::symlink_metadata(&list)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_link(&list).unwrap(), Path::new("dotfiles-dir"));
        assert!(target.is_dir());
        let entries: Vec<_> = fs::read_dir(list.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(
            entries.len(),
            2,
            "failed direct write must not create another entry"
        );
        clean_scratch_lock(&list);
    }

    #[test]
    fn rejected_bind_preserves_config_and_existing_backup() {
        let config = scratch_lock("bind-preflight").with_file_name("config.toml");
        let backup = config.with_extension("toml.herdr-lazy-backup");
        let existing = "x".repeat(MAX_LOCAL_INPUT_BYTES as usize);
        fs::write(&config, &existing).unwrap();
        fs::write(&backup, "prior-backup\n").unwrap();

        let error = bind_action_at(
            &config,
            "example.plugin",
            &BindTarget::Action("run".to_string()),
            "prefix+x",
        )
        .unwrap_err();

        assert!(error.contains("exceeds 65536 bytes"));
        assert_eq!(fs::read_to_string(&config).unwrap(), existing);
        assert_eq!(fs::read_to_string(&backup).unwrap(), "prior-backup\n");
        clean_scratch_lock(&config);
    }

    #[test]
    fn local_text_reader_rejects_nonregular_handles() {
        let directory = scratch_lock("nonregular-read")
            .parent()
            .unwrap()
            .to_path_buf();
        let error = read_local_text(&directory, "plugin list").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("not a regular file"));
        let _ = fs::remove_dir_all(directory);
    }

    #[cfg(windows)]
    #[test]
    fn local_text_reader_preserves_locked_file_open_error() {
        use std::os::windows::fs::OpenOptionsExt;

        let path = scratch_lock("shared-locked-read");
        fs::write(&path, "owner/repo@main\n").unwrap();
        let blocker = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();

        let plain_error = fs::File::open(&path).unwrap_err();
        let reader_error = read_local_text(&path, "plugin list").unwrap_err();
        assert_eq!(reader_error.raw_os_error(), plain_error.raw_os_error());

        drop(blocker);
        clean_scratch_lock(&path);
    }

    #[cfg(unix)]
    #[test]
    fn local_text_reader_opens_fifo_without_blocking_then_rejects_it() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::time::{Duration, Instant};

        let fifo = scratch_lock("fifo-read").with_file_name("plugins.list.fifo");
        let path = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        let start = Instant::now();
        let error = read_local_text(&fifo, "plugin list").unwrap_err();
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("not a regular file"));
        clean_scratch_lock(&fifo);
    }

    #[test]
    fn previous_lock_specs_are_read_without_touching_the_active_lock() {
        let lock = scratch_lock("read-previous");
        fs::write(&lock, "owner/current@1111111\n").unwrap();
        fs::write(
            lock_history_beside(&lock, 1),
            "# previous\nowner/old@2222222\n",
        )
        .unwrap();

        assert_eq!(
            lock_specs_from(&lock, true).unwrap(),
            vec![Spec::parse("owner/old@2222222")]
        );
        assert_eq!(
            lock_specs_from(&lock, false).unwrap(),
            vec![Spec::parse("owner/current@1111111")]
        );
        clean_scratch_lock(&lock);
    }

    #[test]
    fn restoring_previous_uses_the_snapshot_without_rewriting_the_active_lock() {
        let lock = scratch_lock("restore-previous");
        let previous = lock_history_beside(&lock, 1);
        let active_body = "owner/current@1111111\n";
        fs::write(&lock, active_body).unwrap();
        fs::write(
            &previous,
            "owner/repo@10e93033263549600e75119c5617dac48137d011\n",
        )
        .unwrap();

        restore_from_lock(&lock, &[], true, Some(vec![from_github("owner", "repo")])).unwrap();

        assert_eq!(fs::read_to_string(&lock).unwrap(), active_body);
        clean_scratch_lock(&lock);
    }

    #[test]
    fn a_missing_lockfile_returns_not_found() {
        let lock = scratch_lock("missing");
        let error = lock_specs_from(&lock, false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        clean_scratch_lock(&lock);
    }

    #[test]
    fn spec_parses_ref_pin() {
        assert_eq!(
            Spec::parse("owner/repo@abc123"),
            Spec {
                repo: "owner/repo".into(),
                reference: Some("abc123".into())
            }
        );
        assert_eq!(Spec::parse("owner/repo").reference, None);
        assert_eq!(Spec::parse("owner/repo/sub").repo, "owner/repo/sub");
        assert_eq!(Spec::parse("owner/repo").display(), "owner/repo");
        assert_eq!(Spec::parse("owner/repo@v1").display(), "owner/repo@v1");
        // Degenerate forms must not silently produce an empty repo or empty --ref.
        assert_eq!(Spec::parse("owner/repo@").reference, None);
    }

    /// The bug the old substring matcher had: bundle `owner/herdr-lazy` counted an installed
    /// `herdr-lazy-extra` as satisfied, so the real plugin was never installed.
    #[test]
    fn prefix_names_do_not_match() {
        let extra = installed("herdr-lazy-extra", "github", &["owner/herdr-lazy-extra"]);
        assert_eq!(extra.matches(&Spec::parse("owner/herdr-lazy")), Match::None);
    }

    #[test]
    fn source_slug_is_a_strong_match() {
        let p = installed("anything", "github", &["github", "owner/repo"]);
        assert_eq!(p.matches(&Spec::parse("owner/repo")), Match::Strong);
        // A pin must not change identity — same repo, same plugin.
        assert_eq!(
            p.matches(&Spec::parse("owner/repo@deadbeef")),
            Match::Strong
        );
    }

    #[test]
    fn source_clone_urls_are_strong_matches() {
        for url in [
            "https://github.com/owner/repo",
            "https://github.com/owner/repo.git",
            "git@github.com:owner/repo.git",
        ] {
            assert_eq!(
                installed("x", "git", &[url]).matches(&Spec::parse("owner/repo")),
                Match::Strong,
                "{} should strongly match",
                url
            );
        }
        // A different owner shares the repo leaf but is NOT the same plugin.
        assert_eq!(
            installed("x", "git", &["https://github.com/other/repo"])
                .matches(&Spec::parse("owner/repo")),
            Match::None
        );
    }

    /// Name-only agreement is a guess: a manifest `name` need not equal the repo name.
    #[test]
    fn name_only_agreement_is_weak() {
        let p = installed("repo", "local", &["local"]);
        assert_eq!(p.matches(&Spec::parse("owner/repo")), Match::Weak);
    }

    #[test]
    fn matching_is_case_insensitive() {
        let p = installed("X", "github", &["Owner/Repo"]);
        assert_eq!(p.matches(&Spec::parse("owner/repo")), Match::Strong);
    }

    #[test]
    fn unrelated_plugin_does_not_match() {
        let p = installed("something-else", "github", &["other/thing"]);
        assert_eq!(p.matches(&Spec::parse("owner/repo")), Match::None);
    }

    #[test]
    fn subdir_specs_match_their_source() {
        let p = installed("wm", "github", &["owner/repo/plugins/wm"]);
        assert_eq!(
            p.matches(&Spec::parse("owner/repo/plugins/wm")),
            Match::Strong
        );
    }

    /// The bootstrap fires only on a machine that has plainly never been set up. Getting this
    /// wrong installs five plugins on someone who did not ask — the one thing it must not do.
    #[test]
    fn only_a_machine_with_nothing_but_herdr_lazy_is_a_first_run() {
        let me = installed("herdr-lazy", "github", &["natori-hrj/herdr-lazy"]);
        let me = Installed {
            plugin_id: "herdr-lazy".to_string(),
            ..me
        };
        assert!(is_first_run(&[]), "a herdr with no plugins at all");
        assert!(is_first_run(std::slice::from_ref(&me)), "only herdr-lazy");
        assert!(
            !is_first_run(&[me, from_github("cloudmanic", "herdr-plus")]),
            "a hand-built setup must be left alone"
        );
    }

    #[test]
    fn first_run_does_not_start_auto_sync_on_the_same_startup() {
        assert!(!should_run_auto_sync(BootstrapResult::Completed, true));
        assert!(!should_run_auto_sync(BootstrapResult::Completed, false));
        assert!(!should_run_auto_sync(BootstrapResult::Failed, true));
        assert!(should_run_auto_sync(BootstrapResult::NotNeeded, true));
        assert!(!should_run_auto_sync(BootstrapResult::NotNeeded, false));
    }

    #[test]
    fn failed_first_run_list_write_is_atomic_and_reported() {
        let path = env::temp_dir().join(format!(
            "herdr-lazy-bootstrap-failure-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();

        assert!(write_first_run_list(&path).is_err());
        assert!(path.is_dir(), "a failed write must not replace the target");

        fs::remove_dir_all(path).unwrap();
    }

    #[test]
    fn first_run_install_hint_is_actionable_without_promising_auto_install() {
        let hint = first_run_install_hint();
        assert!(hint.contains(&format!(
            "{} recommended plugins are waiting",
            pending_default_plugin_count()
        )));
        assert!(hint.contains("nothing was installed automatically"));
        let next = first_run_next_step("press prefix+shift+l to open the manage pane");
        assert!(next.contains("herdr-lazy sync"));
        assert!(next.contains("press `I` to install them all"));
    }

    /// Verbatim shape of a plugin that supports Windows: herdr lists every declared entry,
    /// including the ones gated elsewhere, and each carries its own `platforms`.
    const WINDOWS_TWINS: &str = r#"{"id":"cli:plugin","result":{"plugins":[{"plugin_id":"herdr-lazy","name":"herdr-lazy","enabled":true,"source":{"kind":"github","owner":"natori-hrj","repo":"herdr-lazy"},"actions":[{"id":"probe","title":"Lazy: probe CLI bridge","platforms":["linux","macos"],"command":["./target/release/herdr-lazy","probe"]},{"id":"probe-windows","title":"Lazy: probe CLI bridge","platforms":["windows"],"command":["powershell","-Command","probe"]},{"id":"everywhere","title":"No platforms declared"}],"panes":[{"id":"manage","title":"herdr-lazy","placement":"overlay","platforms":["linux","macos"]},{"id":"manage-windows","title":"herdr-lazy","placement":"overlay","platforms":["windows"]}]}],"type":"plugin_list"}}"#;

    /// The listing is not filtered by herdr, so it is filtered here. Other plugins may still
    /// declare platform-specific entries, and half of those refuse to run elsewhere.
    #[test]
    fn entries_for_other_platforms_are_not_shown() {
        let ps = parse_plugin_list(WINDOWS_TWINS).expect("payload should parse");
        let ids: Vec<&str> = ps[0].actions.iter().map(|(id, _)| id.as_str()).collect();
        let panes: Vec<&str> = ps[0].panes.iter().map(|(id, _, _)| id.as_str()).collect();

        // An entry declaring no platforms runs everywhere, which is how most manifests read.
        assert!(ids.contains(&"everywhere"));
        if cfg!(target_os = "windows") {
            assert_eq!(ids, vec!["probe-windows", "everywhere"]);
            assert_eq!(panes, vec!["manage-windows"]);
        } else {
            assert_eq!(ids, vec!["probe", "everywhere"]);
            assert_eq!(panes, vec!["manage"]);
        }
    }

    /// `init` and the first-run bootstrap write the same file, so a new machine and an explicit
    /// init cannot disagree about what the curated set is.
    #[test]
    fn the_bootstrap_writes_the_same_list_init_does() {
        let body = default_bundle_body(&[]);
        for d in DEFAULT_BUNDLE {
            assert!(body.contains(d), "{} missing from the default list", d);
        }
        assert!(!body.contains("# extra:"), "no extras unless asked for");
        assert_eq!(
            read_lines(Path::new("/nonexistent")).len(),
            0,
            "sanity: a missing list reads as empty"
        );
    }

    #[test]
    fn chosen_extras_are_appended_under_their_own_comment() {
        let body = default_bundle_body(&[extra(&["owner/new"])]);
        assert!(body.contains("# extra: worktrunk — switch worktrees from a picker"));
        assert!(body.contains("owner/new"));
    }

    fn extra(plugins: &[&str]) -> extras::Extra {
        extras::Extra {
            id: "worktrunk".to_string(),
            source: extras::Source::Bundled,
            category: "worktree".to_string(),
            description: "switch worktrees from a picker".to_string(),
            plugins: plugins.iter().map(|p| p.to_string()).collect(),
        }
    }

    #[test]
    fn an_extra_only_adds_what_the_list_does_not_have() {
        let existing = vec!["owner/have".to_string()];
        assert_eq!(
            fresh_plugins(&extra(&["owner/have", "owner/new"]), &existing),
            vec!["owner/new".to_string()]
        );
    }

    /// Applying an extra twice must be a no-op, not a second copy of its entries.
    #[test]
    fn an_extra_already_listed_adds_nothing() {
        let existing = vec!["owner/have".to_string()];
        assert!(fresh_plugins(&extra(&["owner/have"]), &existing).is_empty());
    }

    /// A pinned entry is the same plugin. Re-adding it unpinned would undo the pin, which is
    /// the one way this feature could take something away from a user rather than add to it.
    #[test]
    fn a_pinned_entry_counts_as_already_listed() {
        let existing = vec!["owner/have@v1.2.0".to_string()];
        assert!(fresh_plugins(&extra(&["owner/have"]), &existing).is_empty());
    }

    #[test]
    fn extras_preserve_pins_across_repo_case_changes_but_keep_distinct_paths() {
        let existing = vec!["Org/Tool@v1".into(), "Org/Tool/Pane@v2".into()];
        let additions = extra(&[
            "org/tool",
            "org/tool/Pane",
            "org/tool/pane@v3",
            "ORG/Tool/pane",
        ]);
        assert_eq!(fresh_plugins(&additions, &existing), ["org/tool/pane@v3"]);
    }

    /// A path of our own in the temp directory, named after the test so two never collide.
    fn scratch_list(name: &str) -> PathBuf {
        let p = env::temp_dir().join(format!("herdr-lazy-{}-{}.list", std::process::id(), name));
        let _ = fs::remove_file(&p);
        p
    }

    #[test]
    fn applying_an_extra_appends_it_under_a_comment_naming_it() {
        let p = scratch_list("append");
        fs::write(&p, "owner/already\n").unwrap();
        let added = add_extra_at(&p, &extra(&["owner/already", "owner/new"])).unwrap();
        assert_eq!(added, vec!["owner/new".to_string()]);
        assert_eq!(
            fs::read_to_string(&p).unwrap(),
            "owner/already\n\n# extra: worktrunk — switch worktrees from a picker\nowner/new\n"
        );
        let _ = fs::remove_file(&p);
    }

    /// The picker cannot stop someone pressing enter twice, so the write has to be idempotent —
    /// no duplicate entry, and no orphan comment with nothing under it.
    #[test]
    fn applying_the_same_extra_twice_changes_nothing_the_second_time() {
        let p = scratch_list("twice");
        let e = extra(&["owner/new"]);
        add_extra_at(&p, &e).unwrap();
        let after_first = fs::read_to_string(&p).unwrap();
        assert!(add_extra_at(&p, &e).unwrap().is_empty());
        assert_eq!(fs::read_to_string(&p).unwrap(), after_first);
        let _ = fs::remove_file(&p);
    }

    /// Applied to a list that does not exist yet, the file must not open with a blank line.
    #[test]
    fn a_list_created_by_an_extra_starts_with_the_comment() {
        let p = scratch_list("fresh");
        add_extra_at(&p, &extra(&["owner/new"])).unwrap();
        assert!(fs::read_to_string(&p).unwrap().starts_with("# extra: "));
        let _ = fs::remove_file(&p);
    }

    /// Both writers of the list use this one line, so it is worth pinning down.
    #[test]
    fn the_extra_comment_names_the_extra_and_what_it_is_for() {
        assert_eq!(
            extra(&["owner/repo"]).header(),
            "# extra: worktrunk — switch worktrees from a picker"
        );
    }

    /// Returns `(table, platforms, program)` for every entry in the manifest, where
    /// `program` is the first element of `command` and `platforms` is empty when the
    /// entry declares none.
    ///
    /// Hand-rolled rather than pulling in a TOML parser: the shapes here are flat
    /// single-line arrays, and the project keeps its dependency list at one.
    struct ManifestEntry {
        table: String,
        id: String,
        platforms: Vec<String>,
        program: String,
    }

    impl ManifestEntry {
        fn declares(&self, platform: &str) -> bool {
            self.platforms.iter().any(|p| p == platform)
        }
        /// No `platforms` means every platform, which is how most entries are written.
        fn everywhere(&self) -> bool {
            self.platforms.is_empty()
        }
    }

    fn manifest_entries(src: &str) -> Vec<ManifestEntry> {
        fn array_items(line: &str) -> Vec<String> {
            let mut out = Vec::new();
            let rest = match line.split_once('[') {
                Some((_, r)) => r,
                None => return out,
            };
            let mut chars = rest.chars();
            let mut cur = String::new();
            let mut inside = false;
            for c in chars.by_ref() {
                match c {
                    '"' if inside => {
                        out.push(std::mem::take(&mut cur));
                        inside = false;
                    }
                    '"' => inside = true,
                    ']' if !inside => break,
                    _ if inside => cur.push(c),
                    _ => {}
                }
            }
            out
        }

        /// `id = "probe"` -> `probe`
        fn quoted_value(line: &str) -> String {
            line.split('"').nth(1).unwrap_or_default().to_string()
        }

        let mut entries: Vec<ManifestEntry> = Vec::new();
        for raw in src.lines() {
            let line = raw.trim();
            if line.starts_with('#') {
                continue;
            }
            if line.starts_with("[[") {
                entries.push(ManifestEntry {
                    table: line.trim_matches(|c| c == '[' || c == ']').to_string(),
                    id: String::new(),
                    platforms: Vec::new(),
                    program: String::new(),
                });
                continue;
            }
            let Some(last) = entries.last_mut() else {
                continue;
            };
            if line.starts_with("platforms") {
                last.platforms = array_items(line);
            } else if line.starts_with("command") {
                last.program = array_items(line).first().cloned().unwrap_or_default();
            } else if line.starts_with("id") {
                last.id = quoted_value(line);
            }
        }
        entries
    }

    /// Every Windows-reachable command must name something the Windows launcher can spawn.
    /// Since the manifest floor includes Herdr 0.9.0, relative commands are resolved from the
    /// plugin root. The only platform-specific command left is the PowerShell build step.
    #[test]
    fn every_windows_reachable_command_names_a_program_windows_can_spawn() {
        for e in manifest_entries(include_str!("../herdr-plugin.toml")) {
            if !(e.everywhere() || e.declares("windows")) || e.program.is_empty() {
                continue;
            }
            let (table, program) = (&e.table, &e.program);
            assert!(
                !program.starts_with('/'),
                "[[{table}]] command `{program}` is a POSIX absolute path that Windows cannot run"
            );
        }
    }

    #[test]
    fn runtime_manifest_entries_are_shared_across_platforms() {
        let entries = manifest_entries(include_str!("../herdr-plugin.toml"));

        for table in ["startup", "events", "actions", "panes"] {
            assert!(
                entries
                    .iter()
                    .filter(|entry| entry.table == table)
                    .all(ManifestEntry::everywhere),
                "[[{table}]] should not need platform twins"
            );
        }
        assert!(
            entries.iter().all(|entry| !entry.id.ends_with("-windows")),
            "runtime entry ids should not carry a Windows suffix"
        );
    }

    #[test]
    fn from_takes_a_repo_in_either_form() {
        assert_eq!(from_arg(&["--from", "owner/repo"]), Some("owner/repo"));
        assert_eq!(from_arg(&["--from=owner/repo@v1"]), Some("owner/repo@v1"));
        assert_eq!(from_arg(&["init", "--force"]), None);
        // A flag is not a value: `--from --force` must not adopt a repo called "--force".
        assert_eq!(from_arg(&["--from", "--force"]), None);
        assert_eq!(from_arg(&["--from"]), None);
    }

    /// The guard that stops a fetched HTML error page — or any file that is not a plugin list —
    /// being written over someone's list.
    #[test]
    fn only_owner_repo_lines_count_as_entries() {
        assert!(looks_like_entry("owner/repo"));
        assert!(looks_like_entry("owner/repo@v1.2.0"));
        assert!(looks_like_entry("owner/repo/plugins/sub"));
        assert!(!looks_like_entry("<!DOCTYPE html>"));
        assert!(!looks_like_entry("404: Not Found"));
        assert!(!looks_like_entry("just-a-name"));
        assert!(!looks_like_entry("/leading"));
        assert!(!looks_like_entry("trailing/"));
        assert!(!looks_like_entry("--config/repo"));
        assert!(!looks_like_entry("owner//repo"));
        assert!(!looks_like_entry("owner/../repo"));
        assert!(!looks_like_entry("owner/repo@bad ref"));
        assert!(!looks_like_entry(""));
    }

    #[test]
    fn add_rejects_an_option_shaped_repository_before_touching_the_list() {
        let error = add_to_list("--config/repo").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn comments_and_blanks_are_not_entries() {
        assert!(is_entry_line("owner/repo"));
        assert!(!is_entry_line("# a comment"));
        assert!(!is_entry_line("   "));
    }

    /// probe is the first thing someone runs when filing a bug, so what it says about the
    /// payload has to be right — the count is the whole reason not to print the payload.
    #[test]
    fn probe_summarises_the_plugin_list_instead_of_printing_it() {
        assert_eq!(plugin_summary(LINKED_LOCAL), "(1 plugins, 0 from github)");
        assert!(plugin_summary("not json at all").starts_with("(could not be parsed"));
    }

    #[test]
    fn probe_says_whether_a_file_is_there_and_how_big() {
        let p = scratch_list("probe");
        assert_eq!(file_note(&p), "(missing)");
        fs::write(&p, "# a comment\nowner/one\nowner/two\n").unwrap();
        assert_eq!(file_note(&p), "(2 entries)", "comments are not entries");
        let _ = fs::remove_file(&p);
    }

    #[test]
    fn the_manage_pane_cannot_disable_herdr_lazy_itself() {
        let error = set_plugin_enabled(PLUGIN_ID, false).expect_err("self-disable must be refused");
        assert!(error.contains("cannot disable it from this pane"));
        assert!(error.contains("herdr plugin disable herdr-lazy"));
    }

    #[test]
    fn enabling_and_disabling_use_native_herdr_commands() {
        let mut seen = Vec::new();
        assert_eq!(
            set_plugin_enabled_with("example", true, |args| {
                seen = args.iter().map(|arg| arg.to_string()).collect();
                Ok((true, String::new(), String::new()))
            }),
            Ok(())
        );
        assert_eq!(seen, ["plugin", "enable", "example"]);

        let mut seen = Vec::new();
        assert_eq!(
            set_plugin_enabled_with("example", false, |args| {
                seen = args.iter().map(|arg| arg.to_string()).collect();
                Ok((true, String::new(), String::new()))
            }),
            Ok(())
        );
        assert_eq!(seen, ["plugin", "disable", "example"]);
    }

    #[test]
    fn plugin_state_errors_preserve_herdr_output() {
        let error = set_plugin_enabled_with("example", false, |_| {
            Ok((false, String::new(), "plugin is missing\n".to_string()))
        })
        .expect_err("a failed herdr command must be reported");
        assert_eq!(error, "could not disable example: plugin is missing");

        let error = set_plugin_enabled_with("example", true, |_| {
            Ok((false, "cannot enable it\n".to_string(), String::new()))
        })
        .expect_err("a stdout error must also be reported");
        assert_eq!(error, "could not enable example: cannot enable it");
    }

    #[test]
    fn plugin_logs_use_herdrs_native_list_command_and_preserve_output() {
        let mut seen = Vec::new();
        let output = plugin_logs_with("example.plugin", |args| {
            seen = args.iter().map(|arg| arg.to_string()).collect();
            Ok((
                true,
                "{\"result\":{\"logs\":[]}}\n".to_string(),
                String::new(),
            ))
        })
        .expect("a successful log query returns its native response");

        assert_eq!(
            seen,
            [
                "plugin",
                "log",
                "list",
                "--plugin",
                "example.plugin",
                "--limit",
                PLUGIN_LOG_LIMIT,
            ]
        );
        assert_eq!(output, "{\"result\":{\"logs\":[]}}\n");
    }

    #[test]
    fn plugin_log_errors_preserve_herdr_output() {
        let error = plugin_logs_with("example", |_| {
            Ok((
                false,
                String::new(),
                "plugin is not installed\n".to_string(),
            ))
        })
        .expect_err("a failed herdr command must be reported");
        assert_eq!(
            error,
            "could not read logs for example: plugin is not installed"
        );

        let error = plugin_logs_with("example", |_| {
            Ok((false, "could not reach server\n".to_string(), String::new()))
        })
        .expect_err("stdout errors must also be reported");
        assert_eq!(
            error,
            "could not read logs for example: could not reach server"
        );

        let error = plugin_logs_with("example", |_| {
            Ok((
                false,
                "response details\n".to_string(),
                "request failed\n".to_string(),
            ))
        })
        .expect_err("both herdr streams must be reported");
        assert_eq!(
            error,
            "could not read logs for example: stderr:\nrequest failed\nstdout:\nresponse details"
        );

        let error = plugin_logs_with("example", |_| {
            Err(io::Error::new(io::ErrorKind::NotFound, "herdr missing"))
        })
        .expect_err("an unavailable herdr binary must be reported");
        assert_eq!(error, "could not run herdr: herdr missing");
    }

    /// The failure this project designs around: a bare `cargo build` cannot run under herdr's
    /// build PATH, which excludes `~/.cargo/bin`.
    ///
    /// Unix only. See `classify_build` — on Windows herdr resolves cargo fine, so there is
    /// nothing to warn about and this whole check stands down.
    #[test]
    #[cfg(not(target_os = "windows"))]
    fn a_bare_cargo_build_is_the_thing_that_cannot_install() {
        let toml = "id = \"x\"\n\n[[build]]\ncommand = [\"cargo\", \"build\", \"--release\"]\n";
        assert_eq!(classify_build(toml), BuildCheck::NeedsCargoOnPath);
    }

    /// The warning is about a Unix PATH, so on Windows it must never fire.
    #[test]
    #[cfg(target_os = "windows")]
    fn windows_is_never_warned_about_cargo() {
        let toml = "[[build]]\ncommand = [\"cargo\", \"build\", \"--release\"]\n";
        assert_eq!(classify_build(toml), BuildCheck::Fine);
    }

    /// This project's own manifest must read as fine: the Unix build goes through a script that
    /// looks for cargo in the places the PATH does not have, which is the whole point of it.
    #[test]
    fn a_build_routed_through_a_script_is_not_flagged() {
        assert_eq!(
            classify_build(include_str!("../herdr-plugin.toml")),
            BuildCheck::Fine
        );
    }

    #[test]
    fn a_plugin_with_no_build_step_is_fine() {
        assert_eq!(
            classify_build("id = \"x\"\nname = \"x\"\n"),
            BuildCheck::Fine
        );
    }

    /// Being wrong in the cautious direction is worse than silence here — it would send someone
    /// away from a plugin that works. Anything unreadable stays quiet.
    #[test]
    fn an_unreadable_build_is_not_a_warning() {
        // Routed through a shell, which may well find cargo itself.
        let via_sh = "[[build]]\ncommand = [\"/bin/sh\", \"-c\", \"cargo build --release\"]\n";
        assert_eq!(classify_build(via_sh), BuildCheck::Fine);
        assert_eq!(classify_build(""), BuildCheck::Fine);
        assert_eq!(classify_build("not toml at all"), BuildCheck::Fine);
    }

    /// A cargo build gated to another platform does not fail *here*, and `platforms` may be
    /// written on either side of `command` — so the entry is judged only once it is complete.
    #[test]
    #[cfg(not(target_os = "windows"))]
    fn a_cargo_build_for_another_platform_is_not_a_warning_here() {
        let other = if cfg!(target_os = "windows") {
            "linux"
        } else {
            "windows"
        };
        let before = format!(
            "[[build]]\nplatforms = [\"{}\"]\ncommand = [\"cargo\", \"build\"]\n",
            other
        );
        let after = format!(
            "[[build]]\ncommand = [\"cargo\", \"build\"]\nplatforms = [\"{}\"]\n",
            other
        );
        assert_eq!(classify_build(&before), BuildCheck::Fine);
        assert_eq!(
            classify_build(&after),
            BuildCheck::Fine,
            "the platform line after the command must still count"
        );

        // And the same entry gated to this platform is still caught.
        let here = format!(
            "[[build]]\ncommand = [\"cargo\", \"build\"]\nplatforms = [\"{}\"]\n",
            current_platform()
        );
        assert_eq!(classify_build(&here), BuildCheck::NeedsCargoOnPath);
    }

    /// Live check against real manifests in the marketplace — run manually, not in CI.
    #[test]
    #[ignore]
    #[cfg(not(target_os = "windows"))]
    fn live_manifests_classify_as_expected() {
        for (repo, want) in [
            ("yuk1ty/herdr-spreader", BuildCheck::NeedsCargoOnPath),
            ("cloudmanic/herdr-plus", BuildCheck::Fine),
            ("smarzban/herdr-file-viewer", BuildCheck::Fine),
            ("razajamil/herdr-plugin-workspace-manager", BuildCheck::Fine),
            ("persiyanov/herdr-reviewr", BuildCheck::Fine),
        ] {
            assert_eq!(build_check(repo), want, "{}", repo);
        }
    }

    /// A subdirectory entry is hosted by its parent repository. Asking about the subdirectory
    /// would report a healthy plugin as missing, which is the one thing `doctor` must not do.
    #[test]
    fn doctor_asks_about_the_repository_an_entry_lives_in() {
        assert_eq!(repo_root("owner/repo"), "owner/repo");
        assert_eq!(repo_root("owner/repo/plugins/wm"), "owner/repo");
        assert_eq!(repo_root("owner"), "owner");
    }

    /// A dead network must never look like a deleted repository. Run manually: it needs one.
    #[test]
    #[ignore]
    fn live_repo_existence_tells_the_three_cases_apart() {
        assert_eq!(github::repo_exists("cloudmanic/herdr-plus"), Some(true));
        assert_eq!(
            github::repo_exists("natori-hrj/definitely-not-a-real-repo-xyz"),
            Some(false)
        );
        // A transferred repository redirects, and `plugin install` follows the same redirect.
        assert_eq!(github::repo_exists("ogulcancelik/herdr"), Some(true));
    }

    /// The floor herdr enforces and the floor the README promises have to be the same number.
    #[test]
    fn the_readme_and_the_manifest_agree_on_the_herdr_floor() {
        let floor = include_str!("../herdr-plugin.toml")
            .lines()
            .find(|l| l.trim_start().starts_with("min_herdr_version"))
            .and_then(|l| l.split('"').nth(1))
            .expect("the manifest declares a floor");
        let promised = format!("Requires herdr ≥ {}", floor);
        assert!(
            include_str!("../README.md").contains(&promised),
            "README does not say `{}`",
            promised
        );
    }

    #[test]
    fn bounded_reader_rejects_input_above_the_limit() {
        let exact = std::io::Cursor::new(b"1234");
        assert_eq!(read_limited(exact, 4).unwrap(), Some(b"1234".to_vec()));

        let oversized = std::io::Cursor::new(b"12345");
        assert_eq!(read_limited(oversized, 4).unwrap(), None);
    }
}
