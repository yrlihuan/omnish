use anyhow::{Context, Result};
use omnish_common::config::ProxyConfig;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Instant;

/// Per-host transfer cooldown (60 seconds).
/// Short enough to allow quick retries on failure, long enough to prevent
/// multiple clients on the same machine from hammering the daemon concurrently.
const TRANSFER_COOLDOWN: std::time::Duration = std::time::Duration::from_secs(60);

/// Grace period after daemon startup before responding to UpdateCheck requests.
/// Gives the daemon time to finish its own update cycle first.
const STARTUP_GRACE: std::time::Duration = std::time::Duration::from_secs(60);

pub(crate) fn update_client(proxy: &ProxyConfig) -> Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder();
    if let Some(url) = &proxy.http_proxy {
        let proxy = reqwest::Proxy::all(url)?
            .no_proxy(proxy.no_proxy.as_deref().and_then(reqwest::NoProxy::from_string));
        builder = builder.proxy(proxy);
    }
    Ok(builder.build()?)
}

// A tagged daemon uses its own GitHub release. Development builds do not
// have corresponding tags, and custom endpoints must be used as configured.
fn deploy_release_url(source: &str, version: &str) -> String {
    if source.starts_with("https://api.github.com/repos/")
        && version.split('.').count() == 3
        && version.split('.').all(|part| part.parse::<u64>().is_ok())
    {
        if let Some(prefix) = source.strip_suffix("/releases/latest") {
            return format!("{prefix}/releases/tags/v{version}");
        }
    }
    source.to_owned()
}

/// Manages the package cache at ~/.omnish/updates/{os}-{arch}/
pub struct UpdateCache {
    cache_dir: PathBuf,
    /// Cached latest version per platform - refreshed by `scan_updates()`
    latest_versions: Mutex<HashMap<(String, String), String>>,
    /// Known client platforms - populated by UpdateCheck messages
    known_platforms: Mutex<HashSet<(String, String)>>,
    /// Per-host transfer lock: only one transfer per host within cooldown period
    transfer_locks: Mutex<HashMap<String, Instant>>,
    /// When the cache was created (daemon startup time)
    startup_time: Instant,
}

impl UpdateCache {
    pub fn new(omnish_dir: &Path) -> Self {
        let cache_dir = omnish_dir.join("updates");

        // Seed local hostname into transfer_locks so local clients wait
        // TRANSFER_COOLDOWN after daemon startup before downloading updates.
        let mut initial_locks = HashMap::new();
        if let Ok(hostname) = nix::unistd::gethostname() {
            if let Ok(name) = hostname.into_string() {
                initial_locks.insert(name, Instant::now());
            }
        }

        let cache = Self {
            cache_dir,
            latest_versions: Mutex::new(HashMap::new()),
            known_platforms: Mutex::new(HashSet::new()),
            transfer_locks: Mutex::new(initial_locks),
            startup_time: Instant::now(),
        };
        cache.scan_updates();
        cache
    }

    /// Whether the startup grace period has elapsed.
    pub fn past_startup_grace(&self) -> bool {
        self.startup_time.elapsed() >= STARTUP_GRACE
    }

    /// Return the directory for a given platform
    fn platform_dir(&self, os: &str, arch: &str) -> PathBuf {
        self.cache_dir.join(format!("{}-{}", os, arch))
    }

    /// Find the cached package for a platform, return (version, path) if exists.
    /// When multiple versions are cached, returns the one with the highest semver.
    pub fn cached_package(&self, os: &str, arch: &str) -> Option<(String, PathBuf)> {
        self.cached_package_best(os, arch, None)
    }

    /// Find a cached package for a platform.
    /// If `prefer_version` is set and a matching package exists, return it;
    /// otherwise return the highest version.
    fn cached_package_best(&self, os: &str, arch: &str, prefer_version: Option<&str>) -> Option<(String, PathBuf)> {
        let dir = self.platform_dir(os, arch);
        if !dir.exists() {
            return None;
        }
        let mut best: Option<(String, PathBuf)> = None;
        let mut preferred: Option<(String, PathBuf)> = None;
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if let Some(version) = omnish_common::update::extract_version(&name, os, arch) {
                    // Skip corrupt/incomplete packages (e.g. a zero-byte file left
                    // by an interrupted copy). This keeps a bad package invisible to
                    // dedup and install, so the next cycle re-copies a good source.
                    if !omnish_common::update::is_valid_package(&entry.path()) {
                        continue;
                    }
                    if let Some(pv) = prefer_version {
                        if omnish_common::update::compare_versions(&version, pv) == std::cmp::Ordering::Equal {
                            preferred = Some((version.clone(), entry.path()));
                        }
                    }
                    let dominated = best.as_ref().is_some_and(|(v, _)| {
                        omnish_common::update::compare_versions(&version, v) != std::cmp::Ordering::Greater
                    });
                    if !dominated {
                        best = Some((version, entry.path()));
                    }
                }
            }
        }
        preferred.or(best)
    }


    /// Check if a newer version is available (uses cached scan results).
    pub fn check_update(&self, os: &str, arch: &str, current_version: &str) -> Option<String> {
        let versions = self.latest_versions.lock().unwrap();
        let cached_version = versions.get(&(os.to_string(), arch.to_string()))?;
        if omnish_common::update::compare_versions(cached_version, current_version) == std::cmp::Ordering::Greater {
            Some(cached_version.clone())
        } else {
            None
        }
    }

    /// Check if a newer version is available and return (version, checksum).
    /// Prefers a package matching the daemon's own version; falls back to latest.
    pub fn check_update_with_checksum(&self, os: &str, arch: &str, current_version: &str) -> Option<(String, String)> {
        let daemon_version = omnish_common::VERSION;
        let (version, path) = self.cached_package_best(os, arch, Some(daemon_version))?;
        if omnish_common::update::compare_versions(&version, current_version) != std::cmp::Ordering::Greater {
            return None;
        }
        let checksum = omnish_common::update::checksum(&path).unwrap_or_default();
        Some((version, checksum))
    }

    /// Record a client platform from an UpdateCheck message.
    pub fn register_platform(&self, os: &str, arch: &str) {
        self.known_platforms.lock().unwrap().insert((os.to_string(), arch.to_string()));
    }

    /// Return all known client platforms (for the auto-update task to download).
    pub fn known_platforms(&self) -> HashSet<(String, String)> {
        self.known_platforms.lock().unwrap().clone()
    }

    /// Try to acquire transfer lock for a host.
    /// Returns true if this host may proceed (no other transfer in the last 5 minutes).
    pub fn try_acquire_transfer(&self, hostname: &str) -> bool {
        let now = Instant::now();
        let mut locks = self.transfer_locks.lock().unwrap();
        if let Some(last) = locks.get(hostname) {
            if now.duration_since(*last) < TRANSFER_COOLDOWN {
                return false;
            }
        }
        locks.insert(hostname.to_string(), now);
        true
    }

    /// Scan the updates directory and refresh the latest version per platform.
    pub fn scan_updates(&self) {
        let mut versions = HashMap::new();
        if let Ok(entries) = std::fs::read_dir(&self.cache_dir) {
            for entry in entries.flatten() {
                if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let dir_name = entry.file_name().to_string_lossy().to_string();
                // Parse "{os}-{arch}" directory name
                if let Some((os, arch)) = dir_name.split_once('-') {
                    if let Some((version, _)) = self.cached_package(os, arch) {
                        versions.insert((os.to_string(), arch.to_string()), version);
                    }
                }
            }
        }
        *self.latest_versions.lock().unwrap() = versions;
    }

    /// Cache a package file for the daemon's own platform after self-update.
    /// Copies the tar.gz from the source path into the cache directory.
    /// Keeps the latest `MAX_CACHED_PACKAGES` versions, removing older ones.
    pub fn cache_package(&self, os: &str, arch: &str, version: &str, source: &Path) -> Result<()> {
        let dir = self.platform_dir(os, arch);
        std::fs::create_dir_all(&dir)?;
        let dest = dir.join(format!("omnish-{}-{}-{}.tar.gz", version, os, arch));
        std::fs::copy(source, &dest)?;
        tracing::info!("cached update package: {}", dest.display());
        omnish_common::update::prune_packages(&dir, os, arch, omnish_common::update::MAX_CACHED_PACKAGES);
        Ok(())
    }


    /// Fill a cache miss on an explicit deploy, independently of the scheduled
    /// auto-update job. Do not start an upgrade or fall back from a local source
    /// to a public release.
    pub(crate) async fn fetch_for_deploy(
        &self,
        os: &str,
        arch: &str,
        source: &str,
        proxy: &ProxyConfig,
    ) -> Result<()> {
        if self.cached_package(os, arch).is_some() {
            return Ok(());
        }
        let version = omnish_common::VERSION;
        if source.starts_with("https://") || source.starts_with("http://") {
            let client = update_client(proxy)?;
            let url = deploy_release_url(source, version);
            let platforms = [(os.to_owned(), arch.to_owned())];
            let (_, _, result) = self.download_from_github(&url, &platforms, &client)
                .await.pop().context("missing release response")?;
            result?;
        } else {
            self.cache_from_local_dir(Path::new(source), os, arch, Some(version))
                .with_context(|| format!("reading package directory {source}"))?;
        }
        anyhow::ensure!(self.cached_package(os, arch).is_some(),
            "no valid matching archive in the configured update source");
        self.scan_updates();
        Ok(())
    }

    /// Download a platform package from a local directory.
    /// Finds the highest version in the source, then copies it to the cache
    /// (tmp first, then atomic rename).
    pub fn download_from_local_dir(&self, source_dir: &Path, os: &str, arch: &str) -> Result<bool> {
        self.cache_from_local_dir(source_dir, os, arch, None)
    }

    fn cache_from_local_dir(
        &self, source_dir: &Path, os: &str, arch: &str, preferred: Option<&str>,
    ) -> Result<bool> {
        let suffix = format!("-{}-{}.tar.gz", os, arch);
        // Scan all matching files to find the highest version
        let mut best: Option<(String, PathBuf)> = None;
        let entries = std::fs::read_dir(source_dir)?;
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("omnish-") && name.ends_with(&suffix) {
                if let Some(version) = omnish_common::update::extract_version(&name, os, arch) {
                    if preferred == Some(version.as_str()) {
                        best = Some((version, entry.path()));
                        break;
                    }
                    let dominated = best.as_ref().is_some_and(|(v, _)| {
                        omnish_common::update::compare_versions(&version, v) != std::cmp::Ordering::Greater
                    });
                    if !dominated {
                        best = Some((version, entry.path()));
                    }
                }
            }
        }
        let (version, source_path) = match best {
            Some(b) => b,
            None => return Ok(false),
        };
        // Check if we already have this version cached
        if let Some((cached_ver, _)) = self.cached_package(os, arch) {
            if omnish_common::update::compare_versions(&cached_ver, &version) != std::cmp::Ordering::Less {
                return Ok(false); // Already have same or newer
            }
        }
        // Copy to tmp, then mv to target
        let filename = source_path.file_name().unwrap().to_string_lossy().to_string();
        let platform_dir = self.platform_dir(os, arch);
        std::fs::create_dir_all(&platform_dir)?;
        let tmp = tempfile::NamedTempFile::new_in(&platform_dir)?;
        std::fs::copy(&source_path, tmp.path())?;
        // The source may be a partially-written file (e.g. mid-scp). Validate the
        // copy before publishing it, otherwise a corrupt package gets cached and
        // every later cycle fails to install it.
        if !omnish_common::update::is_valid_package(tmp.path()) {
            tracing::warn!(
                "skipped incomplete update package {} (source likely still being copied)",
                source_path.display()
            );
            return Ok(false);
        }
        let dest = platform_dir.join(&filename);
        tmp.persist(&dest)?;
        tracing::info!("cached update package: {}", dest.display());
        omnish_common::update::prune_packages(&platform_dir, os, arch, omnish_common::update::MAX_CACHED_PACKAGES);
        Ok(true)
    }

    /// Download platform packages from a GitHub releases API endpoint.
    ///
    /// `api_url` should be e.g. `https://api.github.com/repos/owner/repo/releases/latest`.
    /// Fetches the release JSON, finds matching assets for each (os, arch) pair,
    /// and downloads them to the cache.
    pub async fn download_from_github(
        &self,
        api_url: &str,
        platforms: &[(String, String)],
        client: &reqwest::Client,
    ) -> Vec<(String, String, anyhow::Result<bool>)> {
        let mut results = Vec::new();

        // Fetch release metadata
        let resp = match client
            .get(api_url)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "omnish-daemon")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                for (os, arch) in platforms {
                    results.push((os.clone(), arch.clone(), Err(anyhow::anyhow!("request failed: {}", e))));
                }
                return results;
            }
        };

        if !resp.status().is_success() {
            let status = resp.status();
            for (os, arch) in platforms {
                results.push((os.clone(), arch.clone(), Err(anyhow::anyhow!("HTTP {}", status))));
            }
            return results;
        }

        let body: serde_json::Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                for (os, arch) in platforms {
                    results.push((os.clone(), arch.clone(), Err(anyhow::anyhow!("json parse: {}", e))));
                }
                return results;
            }
        };

        // Extract version from tag_name (strip leading 'v')
        let tag = body["tag_name"].as_str().unwrap_or("");
        let version = tag.strip_prefix('v').unwrap_or(tag);
        if version.is_empty() {
            for (os, arch) in platforms {
                results.push((os.clone(), arch.clone(), Err(anyhow::anyhow!("no tag_name in release"))));
            }
            return results;
        }

        let assets = match body["assets"].as_array() {
            Some(a) => a,
            None => {
                for (os, arch) in platforms {
                    results.push((os.clone(), arch.clone(), Err(anyhow::anyhow!("no assets in release"))));
                }
                return results;
            }
        };

        // Map platform names to GitHub asset OS names
        fn github_os(os: &str) -> &str {
            match os {
                "macos" => "macos",
                _ => os,
            }
        }

        for (os, arch) in platforms {
            let suffix = format!("-{}-{}.tar.gz", github_os(os), arch);
            // Find matching asset
            let asset = assets.iter().find(|a| {
                a["name"].as_str().is_some_and(|n| n.starts_with("omnish-") && n.ends_with(&suffix))
            });
            let asset = match asset {
                Some(a) => a,
                None => {
                    // No asset for this platform - not an error
                    results.push((os.clone(), arch.clone(), Ok(false)));
                    continue;
                }
            };

            let asset_name = asset["name"].as_str().unwrap_or("");
            let asset_version = match omnish_common::update::extract_version(asset_name, github_os(os), arch) {
                Some(v) => v,
                None => {
                    results.push((os.clone(), arch.clone(), Err(anyhow::anyhow!("cannot parse version from {}", asset_name))));
                    continue;
                }
            };

            // Check if we already have this version cached
            if let Some((cached_ver, _)) = self.cached_package(os, arch) {
                if omnish_common::update::compare_versions(&cached_ver, &asset_version) != std::cmp::Ordering::Less {
                    results.push((os.clone(), arch.clone(), Ok(false)));
                    continue;
                }
            }

            let download_url = match asset["browser_download_url"].as_str() {
                Some(u) => u,
                None => {
                    results.push((os.clone(), arch.clone(), Err(anyhow::anyhow!("no download URL for {}", asset_name))));
                    continue;
                }
            };

            // Download to tmp, then atomic rename
            let platform_dir = self.platform_dir(os, arch);
            if let Err(e) = std::fs::create_dir_all(&platform_dir) {
                results.push((os.clone(), arch.clone(), Err(e.into())));
                continue;
            }
            let dl_result: anyhow::Result<bool> = async {
                anyhow::ensure!(!asset_name.contains('/'), "invalid release asset name");
                let tmp = tempfile::NamedTempFile::new_in(&platform_dir)?;
                let resp = client.get(download_url)
                    .header("User-Agent", "omnish-daemon")
                    .send()
                    .await?;
                if !resp.status().is_success() {
                    anyhow::bail!("download HTTP {}", resp.status());
                }
                let bytes = resp.bytes().await?;
                tokio::fs::write(tmp.path(), &bytes).await?;
                // Reject truncated/corrupt downloads before publishing.
                if !omnish_common::update::is_valid_package(tmp.path()) {
                    anyhow::bail!("downloaded package failed integrity check");
                }
                let dest = platform_dir.join(asset_name);
                tmp.persist(&dest)?;
                omnish_common::update::prune_packages(
                    &platform_dir, os, arch, omnish_common::update::MAX_CACHED_PACKAGES,
                );
                tracing::info!("cached update package: {}", dest.display());
                Ok(true)
            }.await;

            results.push((os.clone(), arch.clone(), dl_result));
        }

        results
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Write a minimal but valid gzip file so it passes `is_valid_package`.
    fn write_valid_package(path: &Path) {
        use flate2::{write::GzEncoder, Compression};
        use std::io::Write;
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(b"omnish update package").unwrap();
        let bytes = enc.finish().unwrap();
        std::fs::write(path, &bytes).unwrap();
    }

    #[test]
    fn deployment_pins_github_release_and_preserves_custom_sources() {
        let url = "https://api.github.com/repos/yrlihuan/omnish/releases/latest";
        assert_eq!(
            deploy_release_url(url, "0.9.5"),
            "https://api.github.com/repos/yrlihuan/omnish/releases/tags/v0.9.5"
        );
        assert_eq!(deploy_release_url(url, "0.9.5-2-gaabbcc"), url);
        let custom = "https://mirror.example/releases/latest";
        assert_eq!(deploy_release_url(custom, "0.9.5"), custom);
    }

    #[tokio::test]
    async fn deployment_fetches_matching_asset_and_reports_missing_platform() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = tempfile::tempdir().unwrap();
        let cache = UpdateCache::new(dir.path());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let release = serde_json::json!({
            "tag_name": "v1.2.3",
            "assets": [{
                "name": "omnish-1.2.3-linux-aarch64.tar.gz",
                "browser_download_url": format!("{base}/asset"),
            }]
        }).to_string().into_bytes();
        let archive = dir.path().join("archive");
        write_valid_package(&archive);
        let bytes = std::fs::read(archive).unwrap();
        let server = tokio::spawn(async move {
            for body in [release.clone(), bytes, release] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                while stream.read_line(&mut line).await.unwrap() > 0 && line != "\r\n" {
                    line.clear();
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n", body.len()
                );
                stream.write_all(header.as_bytes()).await.unwrap();
                stream.write_all(&body).await.unwrap();
            }
        });
        let proxy = ProxyConfig::default();
        cache.fetch_for_deploy("linux", "aarch64", &base, &proxy).await.unwrap();
        assert_eq!(cache.check_update("linux", "aarch64", "1.0.0").as_deref(), Some("1.2.3"));
        let err = cache.fetch_for_deploy("macos", "aarch64", &base, &proxy).await.unwrap_err();
        assert!(err.to_string().contains("no valid matching archive"));
        server.await.unwrap();
    }

    #[test]
    fn extract_version_valid() {
        assert_eq!(
            omnish_common::update::extract_version("omnish-0.5.0-linux-x86_64.tar.gz", "linux", "x86_64"),
            Some("0.5.0".to_string())
        );
    }

    #[test]
    fn extract_version_invalid() {
        assert_eq!(
            omnish_common::update::extract_version("other-file.tar.gz", "linux", "x86_64"),
            None
        );
    }

    #[test]
    fn normalize_version_strips_hash() {
        use omnish_common::update::normalize_version;
        assert_eq!(normalize_version("0.8.4-71-gdf067f6"), "0.8.4.71");
        assert_eq!(normalize_version("0.5.0"), "0.5.0");
        assert_eq!(normalize_version("0.8.4-71"), "0.8.4.71");
        assert_eq!(normalize_version("1.0.0-3-gabcdef0"), "1.0.0.3");
    }

    #[test]
    fn compare_versions_semver() {
        use std::cmp::Ordering;
        use omnish_common::update::compare_versions;
        assert_eq!(compare_versions("0.10.0", "0.9.0"), Ordering::Greater);
        assert_eq!(compare_versions("0.5.0", "0.5.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.0.0", "0.99.99"), Ordering::Greater);
        assert_eq!(compare_versions("0.4.0", "0.5.0"), Ordering::Less);
        // git describe versions
        assert_eq!(compare_versions("0.8.4-71-gdf067f6", "0.8.4"), Ordering::Greater);
        assert_eq!(compare_versions("0.8.4-71-gdf067f6", "0.8.4-72-gabcdef0"), Ordering::Less);
        assert_eq!(compare_versions("0.8.4-71-gdf067f6", "0.8.5"), Ordering::Less);
    }

    #[test]
    fn check_update_newer() {
        let dir = tempfile::tempdir().unwrap();

        // Create a fake cached package before constructing cache (scan runs in new())
        let platform_dir = dir.path().join("updates/linux-x86_64");
        std::fs::create_dir_all(&platform_dir).unwrap();
        write_valid_package(&platform_dir.join("omnish-0.5.0-linux-x86_64.tar.gz"));

        let cache = UpdateCache::new(dir.path());
        assert_eq!(cache.check_update("linux", "x86_64", "0.4.0"), Some("0.5.0".to_string()));
        assert_eq!(cache.check_update("linux", "x86_64", "0.5.0"), None);
        assert_eq!(cache.check_update("linux", "x86_64", "0.6.0"), None);
    }

    #[test]
    fn corrupt_cached_package_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let platform_dir = dir.path().join("updates/linux-x86_64");
        std::fs::create_dir_all(&platform_dir).unwrap();
        // A zero-byte package left by an interrupted copy must not be advertised
        // or picked for install.
        std::fs::write(platform_dir.join("omnish-0.9.0-linux-x86_64.tar.gz"), b"").unwrap();

        let cache = UpdateCache::new(dir.path());
        assert_eq!(cache.cached_package("linux", "x86_64"), None);
        assert_eq!(cache.check_update("linux", "x86_64", "0.5.0"), None);
    }

    #[test]
    fn local_dir_skips_incomplete_source() {
        let dir = tempfile::tempdir().unwrap();
        let cache = UpdateCache::new(dir.path());

        // Simulate an in-progress scp: the file has its final name but no content.
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("omnish-0.9.0-linux-x86_64.tar.gz"), b"").unwrap();
        assert!(!cache.download_from_local_dir(source.path(), "linux", "x86_64").unwrap());
        assert_eq!(cache.cached_package("linux", "x86_64"), None);

        // Once the copy completes, the same version is cached and recovers.
        write_valid_package(&source.path().join("omnish-0.9.0-linux-x86_64.tar.gz"));
        assert!(cache.download_from_local_dir(source.path(), "linux", "x86_64").unwrap());
        assert_eq!(
            cache.cached_package("linux", "x86_64").map(|(v, _)| v),
            Some("0.9.0".to_string())
        );
    }

    #[test]
    fn local_dir_recovers_from_corrupt_cache() {
        let dir = tempfile::tempdir().unwrap();
        let platform_dir = dir.path().join("updates/linux-x86_64");
        std::fs::create_dir_all(&platform_dir).unwrap();
        // A previously cached corrupt package with the highest version number.
        std::fs::write(platform_dir.join("omnish-0.9.0-linux-x86_64.tar.gz"), b"").unwrap();
        let cache = UpdateCache::new(dir.path());

        // Source now has the complete package for the same version: it must be
        // re-copied rather than treated as already up to date.
        let source = tempfile::tempdir().unwrap();
        write_valid_package(&source.path().join("omnish-0.9.0-linux-x86_64.tar.gz"));
        assert!(cache.download_from_local_dir(source.path(), "linux", "x86_64").unwrap());
        assert_eq!(
            cache.cached_package("linux", "x86_64").map(|(v, _)| v),
            Some("0.9.0".to_string())
        );
    }

    #[test]
    fn checksum_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.bin");
        std::fs::write(&path, b"hello world").unwrap();
        let sum = omnish_common::update::checksum(&path).unwrap();
        // SHA-256 of "hello world"
        assert_eq!(sum, "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9");
    }
}
