use crate::backup;
use crate::cache;
use crate::error::{Error, Result, StaleCache};
use crate::github;
use crate::install;
use crate::repo::RepoSlug;
use crate::version::{InstalledVersion, Update, parse_current, parse_tag};
use semver::Version;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::time::Duration;
use time::OffsetDateTime;

const DEFAULT_CACHE_TTL_SECS: u64 = 24 * 60 * 60;
const DEFAULT_NETWORK_TIMEOUT_SECS: u64 = 5;
const DEFAULT_DOWNLOAD_TIMEOUT_SECS: u64 = 60;

/// Env var that forces the passive `notify_if_outdated` notice even when stderr is not
/// a TTY. Fleet-wide (owned by renew, not any single consumer) - the same variable
/// works for every CLI built on renew. For testing/debugging the notify path.
const FORCE_NOTIFY_ENV: &str = "RENEW_FORCE_NOTIFY";

/// True when `RENEW_FORCE_NOTIFY` is set to a truthy value (present, non-empty, and not
/// `0`/`false`). Only bypasses the TTY gate; the Some/None/Err handling is unchanged
/// (so an up-to-date binary still prints nothing, and a check error still degrades).
fn force_notify() -> bool {
    match std::env::var(FORCE_NOTIFY_ENV) {
        Ok(v) => {
            let v = v.trim();
            !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")
        }
        Err(_) => false,
    }
}

/// XDG data dir, honoring `$XDG_DATA_HOME` and falling back to `$HOME/.local/share`.
///
/// We deliberately do NOT use the `dirs` config/data helpers: those honor
/// `$XDG_CONFIG_HOME` / `$XDG_DATA_HOME` only on Linux. On macOS they resolve via system
/// APIs and return `~/Library/...`, ignoring the env vars. These helpers resolve to the
/// same XDG layout on every platform.
pub fn xdg_data_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("XDG_DATA_HOME") {
        let path = PathBuf::from(dir);
        if path.is_absolute() {
            return Some(path);
        }
    }
    dirs::home_dir().map(|h| h.join(".local").join("share"))
}

/// Last-resort token for `TokenSource::EnvAuto`: whatever `gh auth token` prints.
///
/// Private repos 404 anonymously, and most engineers are logged in to `gh` but do not
/// export `GH_TOKEN`, so without this the update check against a private repo can never
/// succeed for them. A missing `gh`, a logged-out `gh`, or empty output all mean "no
/// token", never an error: a public repo still works anonymously.
fn gh_cli_token(timeout: Duration) -> Option<String> {
    use std::io::Read;
    use std::process::Stdio;
    use std::time::Instant;

    // Always ask for the github.com credential: every request renew makes goes to
    // `api_base` (api.github.com by default), so a `GH_HOST` pointing at a GitHub
    // Enterprise host must never cause that host's token to be sent there.
    let mut child = std::process::Command::new("gh")
        .args(["auth", "token", "--hostname", "github.com"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    // Bound the wait: a stalled `gh` or credential store must not block the update
    // check before its own network timeouts even apply.
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait().ok()? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    if !status.success() {
        return None;
    }
    let mut buf = String::new();
    child.stdout.take()?.read_to_string(&mut buf).ok()?;
    let token = buf.trim().to_string();
    (!token.is_empty()).then_some(token)
}

#[derive(Debug, Clone)]
pub(crate) enum TokenSource {
    EnvAuto,
    Explicit(Option<String>),
}

/// Why a refresh fell through to the cache.
///
/// The distinction is the whole point: a peer holding the refresh lock means a check IS
/// happening, so the cache may still report. Anything else means no check happened, and
/// a cache entry can only add context to the failure.
enum Fallback {
    LockHeld,
    Failed(Error),
}

#[derive(Debug, Clone)]
pub struct Renew {
    pub(crate) repo: RepoSlug,
    pub(crate) bin: String,
    pub(crate) current: Version,
    pub(crate) cache_ttl: Duration,
    pub(crate) cache_dir: PathBuf,
    pub(crate) data_dir: PathBuf,
    pub(crate) install_path: Option<PathBuf>,
    pub(crate) token: TokenSource,
    pub(crate) network_timeout: Duration,
    pub(crate) download_timeout: Duration,
    /// GitHub API root. Defaults to the public one; injectable so every failure path
    /// this type owns is reachable in a test without a network.
    pub(crate) api_base: String,
}

impl Renew {
    pub fn new(repo: impl AsRef<str>, bin: impl AsRef<str>, current: impl AsRef<str>) -> Result<Self> {
        let repo = RepoSlug::parse(repo.as_ref())?;
        let bin = bin.as_ref().to_string();
        let current = parse_current(current.as_ref())?;

        let cache_dir = dirs::cache_dir().unwrap_or_else(|| PathBuf::from(".cache")).join(&bin);

        let data_dir = xdg_data_dir()
            .unwrap_or_else(|| PathBuf::from(".local/share"))
            .join(&bin);

        Ok(Self {
            repo,
            bin,
            current,
            cache_ttl: Duration::from_secs(DEFAULT_CACHE_TTL_SECS),
            cache_dir,
            data_dir,
            install_path: None,
            token: TokenSource::EnvAuto,
            network_timeout: Duration::from_secs(DEFAULT_NETWORK_TIMEOUT_SECS),
            download_timeout: Duration::from_secs(DEFAULT_DOWNLOAD_TIMEOUT_SECS),
            api_base: github::GITHUB_API_BASE.to_string(),
        })
    }

    pub fn with_cache_ttl(mut self, ttl: Duration) -> Self {
        self.cache_ttl = ttl;
        self
    }

    pub fn with_network_timeout(mut self, timeout: Duration) -> Self {
        self.network_timeout = timeout;
        self
    }

    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.token = TokenSource::Explicit(token);
        self
    }

    pub fn with_install_path(mut self, path: PathBuf) -> Self {
        self.install_path = Some(path);
        self
    }

    pub fn with_data_dir(mut self, dir: PathBuf) -> Self {
        self.data_dir = dir;
        self
    }

    pub fn with_cache_dir(mut self, dir: PathBuf) -> Self {
        self.cache_dir = dir;
        self
    }

    pub(crate) fn resolve_token(&self) -> Option<String> {
        match &self.token {
            TokenSource::EnvAuto => std::env::var("GH_TOKEN")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| std::env::var("GITHUB_TOKEN").ok().filter(|s| !s.is_empty()))
                .or_else(|| gh_cli_token(self.network_timeout)),
            TokenSource::Explicit(t) => t.clone(),
        }
    }

    /// Returns `Some(Update)` if a newer release exists, `None` if already current.
    /// Honors the cache; only hits GitHub if cache is stale or absent.
    pub fn check_latest(&self) -> Result<Option<Update>> {
        log::debug!(
            "check_latest: repo={} bin={} current={} ttl={}s",
            self.repo.as_path(),
            self.bin,
            self.current,
            self.cache_ttl.as_secs()
        );

        if let Some(cached) = cache::load(&self.cache_dir) {
            if cached.is_fresh(self.cache_ttl) {
                if let Some(result) = self.compare_cached(&cached) {
                    log::debug!("check_latest: cache hit, latest={}", cached.latest_version);
                    return result;
                }
                log::debug!("check_latest: cache hit but pre-schema-bump entry, refreshing to self-heal");
            } else {
                log::debug!("check_latest: cache stale, refreshing");
            }
        }

        self.refresh_and_compare()
    }

    /// Force a network call, bypassing the cache. Still updates the cache afterward.
    pub fn check_latest_refresh(&self) -> Result<Option<Update>> {
        log::debug!("check_latest_refresh: {}", self.repo.as_path());
        self.refresh_and_compare()
    }

    /// Compare a cache entry against `current`, using ONLY data the entry actually
    /// carries. Returns `None`, rather than a partial `Update`, when the entry predates
    /// the `published-at`/`release-url` schema bump (or is otherwise missing either
    /// field): a caller treats that exactly like "no cache" rather than rendering a
    /// report with data it does not have. This replaces the placeholder epoch timestamp
    /// and empty URL this function used to fabricate for every cache-hit `Update`.
    fn compare_cached(&self, entry: &cache::CacheEntry) -> Option<Result<Option<Update>>> {
        let published_at = entry.published_at?;
        let release_url = entry.release_url.clone()?;
        Some(match parse_tag(&entry.latest_version) {
            Ok(latest) if latest > self.current => Ok(Some(Update {
                current: self.current.clone(),
                latest: latest.clone(),
                tag: format!("v{latest}"),
                release_url,
                published_at,
            })),
            Ok(_) => Ok(None),
            Err(e) => Err(e),
        })
    }

    fn refresh_and_compare(&self) -> Result<Option<Update>> {
        let lock_path = cache::lock_path(&self.cache_dir);
        let _ = std::fs::create_dir_all(&self.cache_dir);

        // Acquire a non-blocking exclusive lock to serialize network calls.
        // If the lock is held (another process is refreshing), fall through to
        // whatever is in the cache (possibly stale) rather than blocking.
        // Every other outcome here means no check happened, which is an error.
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path);

        let lock_file = match lock_file {
            Ok(f) => f,
            Err(e) => {
                log::warn!("cache: could not open lock file: {e}; the check cannot run");
                return self.fallback_to_cache(Fallback::Failed(Error::Io(e)));
            }
        };

        // try_lock is available on File in Rust 1.89+
        match lock_file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                log::debug!("check_latest: lock held by another process, using existing cache");
                return self.fallback_to_cache(Fallback::LockHeld);
            }
            Err(std::fs::TryLockError::Error(e)) => {
                log::warn!("check_latest: could not acquire lock: {e}; the check cannot run");
                return self.fallback_to_cache(Fallback::Failed(Error::Io(e)));
            }
        }

        let token = self.resolve_token();
        let result = github::latest_release(
            &self.api_base,
            &self.repo.as_path(),
            token.as_deref(),
            self.network_timeout,
        );

        let info = match result {
            Ok(info) => info,
            Err(e) => {
                log::warn!("check_latest: network error: {e}; the check did not succeed");
                return self.fallback_to_cache(Fallback::Failed(e));
            }
        };

        let latest = match parse_tag(&info.tag_name) {
            Ok(v) => v,
            Err(e) => {
                log::warn!("check_latest: bad tag {}: {e}", info.tag_name);
                return Err(e);
            }
        };

        // Fail rather than fabricate: `Update`/`CacheEntry` both need an honest date, and
        // this used to silently default an unparseable GitHub timestamp to right now,
        // for both the report and the cache entry it seeds.
        let published_at = match crate::timefmt::parse_rfc3339(&info.published_at) {
            Ok(dt) => dt,
            Err(source) => {
                log::warn!(
                    "check_latest: unparseable release date {:?}: {source}",
                    info.published_at
                );
                return Err(Error::InvalidPublishedAt {
                    value: info.published_at.clone(),
                    source,
                });
            }
        };

        let entry = cache::CacheEntry {
            latest_version: latest.to_string(),
            checked_at: OffsetDateTime::now_utc(),
            published_at: Some(published_at),
            release_url: Some(info.html_url.clone()),
        };
        if let Err(e) = cache::save(&self.cache_dir, &entry) {
            log::warn!("check_latest: could not save cache: {e}");
        }

        if latest > self.current {
            Ok(Some(Update {
                current: self.current.clone(),
                latest,
                tag: info.tag_name,
                release_url: info.html_url,
                published_at,
            }))
        } else {
            Ok(None)
        }
    }

    /// Handle a refresh that did not reach the network, per [`Fallback`].
    ///
    /// Never `Ok(None)`: reporting "up to date" from a check that did not happen is the
    /// defect this function exists to prevent, and all four of its callers shared it.
    /// The only success it can return is `Ok(Some(update))` under lock contention: "an
    /// update exists" does not stop being true because a peer is refreshing, so a stale
    /// cache may still inform. "You are current" is the cache voting, and it never gets
    /// to cast that vote.
    fn fallback_to_cache(&self, why: Fallback) -> Result<Option<Update>> {
        let cached = cache::load(&self.cache_dir);
        match why {
            Fallback::LockHeld => match cached.as_ref().and_then(|c| self.compare_cached(c)) {
                // The one thing a stale cache may still assert: a newer release exists.
                Some(Ok(Some(update))) => Ok(Some(update)),
                // A cached tag we cannot parse is a broken entry, reported as itself.
                Some(Err(e)) => Err(e),
                // Everything else is the cache having nothing it is entitled to say: an
                // entry that merely names the current version (`Ok(None)` - the cache
                // VOTING that the user is up to date), a pre-schema-bump entry unusable
                // for a report (no `published_at`/`release_url`, so `compare_cached`
                // yields `None`), or no cache file at all. A check that did not happen
                // cannot report "(latest)".
                Some(Ok(None)) | None => Err(Error::CheckFailed {
                    stale: cached.map(|c| StaleCache {
                        latest_version: c.latest_version,
                        checked_at: c.checked_at,
                    }),
                    source: Box::new(Error::Io(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "another process is refreshing the update cache",
                    ))),
                }),
            },
            Fallback::Failed(cause) => Err(Error::CheckFailed {
                stale: cached.map(|c| StaleCache {
                    latest_version: c.latest_version,
                    checked_at: c.checked_at,
                }),
                source: Box::new(cause),
            }),
        }
    }

    /// Verify the install path is writable without doing a full install.
    ///
    /// Writability is a property of the target's PARENT DIRECTORY, not the target file:
    /// the replace step ([`install::replace_in_place`] via `self_replace` / atomic rename)
    /// writes a sibling temp file in the parent and renames it over the target. We therefore
    /// probe by writing and removing a sentinel in the parent, and NEVER open the target for
    /// writing. On Linux the target is frequently the running executable, and opening a
    /// running binary `O_WRONLY` fails with `ETXTBSY` ("text file busy") even though the
    /// rename-based replace would succeed - so an in-place write probe would spuriously abort
    /// every in-place self-update.
    pub fn preflight(&self) -> Result<()> {
        let path = self.resolve_install_path()?;
        log::debug!("preflight: path={:?}", path);
        let parent = path
            .parent()
            .ok_or_else(|| Error::InstallPath {
                path: path.clone(),
                source: std::io::Error::new(std::io::ErrorKind::InvalidInput, "install path has no parent"),
            })?
            .to_path_buf();
        let sentinel_name = path
            .file_name()
            .map(|n| format!("{}.preflight", n.to_string_lossy()))
            .unwrap_or_else(|| ".preflight".to_string());
        let sentinel = parent.join(sentinel_name);
        std::fs::write(&sentinel, b"").map_err(|e| Error::InstallPath {
            path: path.clone(),
            source: e,
        })?;
        let _ = std::fs::remove_file(&sentinel);
        Ok(())
    }

    /// Download, verify, extract, backup, and atomically replace the binary.
    pub fn install_latest(&self) -> Result<InstalledVersion> {
        log::debug!(
            "install_latest: repo={} download_timeout={}s",
            self.repo.as_path(),
            self.download_timeout.as_secs()
        );
        let install_path = self.resolve_install_path()?;
        self.preflight()?;
        let token = self.resolve_token();
        let info = github::latest_release(
            &self.api_base,
            &self.repo.as_path(),
            token.as_deref(),
            self.network_timeout,
        )?;
        install::run(
            &self.repo.as_path(),
            &self.bin,
            &self.current,
            &info,
            &install_path,
            &self.cache_dir,
            &self.data_dir,
            token.as_deref(),
            self.download_timeout,
        )
    }

    /// Install a specific version, fetched by its tag (not necessarily the latest).
    pub fn install_version(&self, version: &Version) -> Result<InstalledVersion> {
        let tag = format!("v{version}");
        log::debug!("install_version: {} on {}", tag, self.repo.as_path());
        let install_path = self.resolve_install_path()?;
        self.preflight()?;
        let token = self.resolve_token();
        let info = github::release_by_tag(
            &self.api_base,
            &self.repo.as_path(),
            &tag,
            token.as_deref(),
            self.network_timeout,
        )?;
        install::run(
            &self.repo.as_path(),
            &self.bin,
            &self.current,
            &info,
            &install_path,
            &self.cache_dir,
            &self.data_dir,
            token.as_deref(),
            self.download_timeout,
        )
    }

    /// Restore the backup; consumes (deletes) it.
    pub fn revert(&self) -> Result<InstalledVersion> {
        let install_path = self.resolve_install_path()?;
        let backup_dir = install::backup_dir_for(&install_path, &self.data_dir);
        log::debug!("revert: backup_dir={:?}", backup_dir);
        if !backup::exists(&backup_dir) {
            return Err(Error::NoBackup);
        }
        let meta = backup::restore(&backup_dir, &install_path)?;
        let from = parse_tag(&meta.version)?;
        let to = self.current.clone();
        Ok(InstalledVersion {
            from,
            to,
            path: install_path,
        })
    }

    /// Whether a backup exists for the current install path.
    pub fn has_backup(&self) -> bool {
        let Ok(install_path) = self.resolve_install_path() else {
            return false;
        };
        let dir = install::backup_dir_for(&install_path, &self.data_dir);
        backup::exists(&dir)
    }

    /// If a newer version is available and stderr is a TTY, print a notice.
    /// Swallows all errors.
    pub fn notify_if_outdated(&self) {
        if !force_notify() && !std::io::stderr().is_terminal() {
            return;
        }
        match self.check_latest() {
            Ok(Some(update)) => {
                eprintln!(
                    "{}: new version {} available (currently {})  \u{2192} {} update install",
                    self.bin, update.latest, update.current, self.bin
                );
            }
            Ok(None) => {}
            Err(e) => {
                log::debug!("notify_if_outdated: suppressed error: {e}");
            }
        }
    }

    pub(crate) fn resolve_install_path(&self) -> Result<PathBuf> {
        match &self.install_path {
            Some(p) => Ok(p.clone()),
            None => std::env::current_exe().map_err(Error::Io),
        }
    }
}

#[cfg(test)]
mod tests;
