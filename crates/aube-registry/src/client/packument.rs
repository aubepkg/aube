use super::body::{check_body_cap, is_retriable_status, retry_after_from};
use super::cache::*;
use super::parse::parse_full_response_with;
use super::{
    PACKUMENT_ACCEPT, PACKUMENT_FULL_ACCEPT, RegistryClient, force_full_packument,
    parse_full_response,
};
use crate::{Error, NetworkMode, Packument};
use std::path::{Path, PathBuf};

/// Byte offsets of each release in a full packument cache file, so a later
/// resolution reads the file without parsing it. Keyed on the file's length
/// and BLAKE3 digest only: the vlt-style benchmark (and any backup/restore or
/// `cp -a` of the cache) gives the same bytes a new inode and mtime, and the
/// digest already proves the offsets still point at the same content.
#[derive(serde::Serialize, serde::Deserialize)]
struct CachedResolutionIndex {
    source_len: u64,
    source_digest: String,
    fetched_at: u64,
    max_age_secs: Option<u64>,
    index: crate::resolution::ResolutionIndex,
}

/// The full-cache envelope, with the packument projected to the fields
/// resolution reads and every release left as a slice of the file.
#[derive(serde::Deserialize)]
struct CachedRawResolution<'a> {
    etag: Option<String>,
    last_modified: Option<String>,
    fetched_at: u64,
    #[serde(default)]
    max_age_secs: Option<u64>,
    #[serde(borrow)]
    packument: crate::resolution::RawResolutionPackument<'a>,
}

/// A full packument cache file this process just wrote from a 200 response.
pub(super) struct FreshFullCacheWrite {
    path: PathBuf,
    content: bytes::Bytes,
}

fn resolution_index_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".resolution-index-v2");
    PathBuf::from(name)
}

fn source_stamp(path: &Path) -> Option<(u64, u128, u64)> {
    let metadata = std::fs::metadata(path).ok()?;
    let modified = metadata
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt;
        metadata.ino()
    };
    #[cfg(not(unix))]
    let inode = 0;
    Some((metadata.len(), modified, inode))
}

/// Record where each release sits in `content`, the exact bytes of the full
/// cache file at `path`. Best effort: a failed write only costs the next
/// reader a full parse.
fn write_resolution_index(
    path: &Path,
    content: &bytes::Bytes,
    fetched_at: u64,
    max_age_secs: Option<u64>,
    packument: &crate::ResolutionPackument,
) {
    let Some(index) = packument.index(content) else {
        return;
    };
    let cached_index = CachedResolutionIndex {
        source_len: content.len() as u64,
        source_digest: blake3::hash(content).to_hex().to_string(),
        fetched_at,
        max_age_secs,
        index,
    };
    if let Ok(bytes) = sonic_rs::to_vec(&cached_index) {
        let _ = aube_util::fs_atomic::atomic_write(&resolution_index_path(path), &bytes);
    }
}

/// Project a cache file this process just wrote, and index it so the next
/// run's lookup skips the parse. The projection replaces the one the caller
/// would otherwise make of the response body, so it costs no extra parse.
fn resolution_from_fresh_write(written: FreshFullCacheWrite) -> Option<crate::ResolutionPackument> {
    let cached = sonic_rs::from_slice::<CachedRawResolution>(&written.content).ok()?;
    let (fetched_at, max_age_secs) = (cached.fetched_at, cached.max_age_secs);
    let packument = cached.packument.into_resolution(&written.content).ok()?;
    write_resolution_index(
        &written.path,
        &written.content,
        fetched_at,
        max_age_secs,
        &packument,
    );
    Some(packument)
}

/// Runs [`resolution_from_fresh_write`] on the blocking pool: it decodes the
/// whole response and writes the index file, which must not stall an async
/// worker. `None` (including a failed task) leaves the caller's raw decode.
async fn resolution_from_fresh_write_blocking(
    written: Option<FreshFullCacheWrite>,
) -> Option<crate::ResolutionPackument> {
    let written = written?;
    tokio::task::spawn_blocking(move || resolution_from_fresh_write(written))
        .await
        .ok()
        .flatten()
}

impl RegistryClient {
    /// Read fresh metadata without decoding every release's dependency maps.
    /// Uses the existing registry-partitioned cache and freshness policy.
    pub fn cached_resolution_packument(
        &self,
        name: &str,
        cache_dir: &Path,
    ) -> CachedResolutionPackumentLookup {
        let Some(path) = packument_full_cache_path(cache_dir, name, self.config.registry_for(name))
        else {
            return Default::default();
        };
        let before = source_stamp(&path);
        let Ok(content) = std::fs::read(&path) else {
            return Default::default();
        };
        let content = bytes::Bytes::from(content);
        // The stamp only guards against a rewrite racing the read; whether
        // the index matches is decided by length and digest.
        let unchanged = before.is_some_and(|stamp| source_stamp(&path) == Some(stamp));
        if unchanged
            && let Ok(raw) = std::fs::read(resolution_index_path(&path))
            && let Ok(cached) = sonic_rs::from_slice::<CachedResolutionIndex>(&raw)
            && cached.source_len == content.len() as u64
            && cached.source_digest == blake3::hash(&content).to_hex().as_str()
            && self.trust_cached_packument(cached.fetched_at, cached.max_age_secs)
            && let Some(packument) = cached.index.into_resolution(&content)
        {
            return CachedResolutionPackumentLookup {
                packument: Some(packument),
                revalidation: Default::default(),
            };
        }
        let Ok(cached) = sonic_rs::from_slice::<CachedRawResolution>(&content) else {
            return Default::default();
        };
        if self.trust_cached_packument(cached.fetched_at, cached.max_age_secs) {
            let packument = cached.packument.into_resolution(&content).ok();
            if unchanged
                && source_stamp(&path) == before
                && let Some(packument) = packument.as_ref()
            {
                write_resolution_index(
                    &path,
                    &content,
                    cached.fetched_at,
                    cached.max_age_secs,
                    packument,
                );
            }
            return CachedResolutionPackumentLookup {
                packument,
                revalidation: Default::default(),
            };
        }
        let Some(packument) = cached.packument.into_packument() else {
            return Default::default();
        };
        CachedResolutionPackumentLookup {
            packument: None,
            revalidation: CachedPackumentLookup {
                packument: None,
                stale: true,
                cached: Some(CachedPackumentLookupEntry::Full(CachedFullPackumentTyped {
                    etag: cached.etag,
                    last_modified: cached.last_modified,
                    fetched_at: cached.fetched_at,
                    max_age_secs: cached.max_age_secs,
                    packument,
                })),
            },
        }
    }

    /// One release's metadata from the full cache, however old the entry is.
    ///
    /// A published release never changes, so a stale entry (including a
    /// capped primer seed, which is written stale on purpose) still says what
    /// that release declares. Only its version list may be out of date, so
    /// this must not stand in for a lookup that picks a version.
    pub fn cached_full_release_metadata(
        &self,
        name: &str,
        cache_dir: &Path,
        version: &str,
    ) -> Option<crate::VersionMetadata> {
        let path = packument_full_cache_path(cache_dir, name, self.config.registry_for(name))?;
        let content = bytes::Bytes::from(std::fs::read(&path).ok()?);
        let indexed = std::fs::read(resolution_index_path(&path))
            .ok()
            .and_then(|raw| sonic_rs::from_slice::<CachedResolutionIndex>(&raw).ok())
            .filter(|cached| {
                cached.source_len == content.len() as u64
                    && cached.source_digest == blake3::hash(&content).to_hex().as_str()
            })
            .and_then(|cached| cached.index.into_resolution(&content));
        let packument = match indexed {
            Some(packument) => packument,
            None => sonic_rs::from_slice::<CachedRawResolution>(&content)
                .ok()?
                .packument
                .into_resolution(&content)
                .ok()?,
        };
        packument.versions.get(version)?.metadata().ok().cloned()
    }

    pub fn cached_packument_lookup(&self, name: &str, cache_dir: &Path) -> CachedPackumentLookup {
        let registry_url = self.config.registry_for(name).to_string();
        let Some(cache_path) = packument_cache_path(cache_dir, name, &registry_url) else {
            return CachedPackumentLookup::default();
        };
        let Some(cached) = read_cached_packument(&cache_path) else {
            return CachedPackumentLookup::default();
        };
        if self.trust_cached_packument(cached.fetched_at, cached.max_age_secs) {
            return CachedPackumentLookup {
                packument: Some(cached.packument),
                stale: false,
                cached: None,
            };
        }
        CachedPackumentLookup {
            packument: None,
            stale: true,
            cached: Some(CachedPackumentLookupEntry::Abbreviated(cached)),
        }
    }

    pub fn cached_full_packument_lookup(
        &self,
        name: &str,
        cache_dir: &Path,
    ) -> CachedPackumentLookup {
        let registry_url = self.config.registry_for(name).to_string();
        let Some(cache_path) = packument_full_cache_path(cache_dir, name, &registry_url) else {
            return CachedPackumentLookup::default();
        };
        read_cached_full_packument_typed_lookup(&cache_path, self.force_cache())
    }

    pub fn seed_packument_cache(
        &self,
        name: &str,
        cache_dir: &Path,
        packument: &Packument,
        etag: Option<&str>,
        last_modified: Option<&str>,
        fresh: bool,
    ) {
        let registry_url = self.config.registry_for(name);
        let Some(cache_path) = packument_cache_path(cache_dir, name, registry_url) else {
            return;
        };
        if cache_path.exists() {
            return;
        }
        let cached = CachedPackument {
            etag: etag.map(str::to_owned),
            last_modified: last_modified.map(str::to_owned),
            fetched_at: if fresh { now_secs() } else { 0 },
            max_age_secs: (!fresh).then_some(0),
            packument: packument.clone(),
        };
        if let Err(e) = write_cached_packument(&cache_path, &cached) {
            tracing::debug!(
                "failed to seed packument cache {} from bundled primer: {e}",
                cache_path.display()
            );
        }
    }

    pub fn replace_packument_cache(&self, name: &str, cache_dir: &Path, packument: &Packument) {
        let registry_url = self.config.registry_for(name);
        let Some(cache_path) = packument_cache_path(cache_dir, name, registry_url) else {
            return;
        };
        let cached = CachedPackument {
            etag: None,
            last_modified: None,
            fetched_at: now_secs(),
            max_age_secs: None,
            packument: packument.clone(),
        };
        if let Err(e) = write_cached_packument(&cache_path, &cached) {
            tracing::warn!(
                code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                "failed to write packument cache {}: {e}",
                cache_path.display()
            );
        }
    }

    pub fn seed_full_packument_cache(
        &self,
        name: &str,
        cache_dir: &Path,
        packument: &Packument,
        etag: Option<&str>,
        last_modified: Option<&str>,
        fresh: bool,
    ) {
        let registry_url = self.config.registry_for(name);
        let Some(cache_path) = packument_full_cache_path(cache_dir, name, registry_url) else {
            return;
        };
        if cache_path.exists() {
            return;
        }
        let Ok(packument) = serde_json::to_value(packument) else {
            return;
        };
        let fetched_at = if fresh { now_secs() } else { 0 };
        let max_age_secs = (!fresh).then_some(0);
        if let Err(e) = write_cached_full_packument(
            &cache_path,
            etag,
            last_modified,
            fetched_at,
            max_age_secs,
            &packument,
        ) {
            tracing::debug!(
                "failed to seed full packument cache {} from bundled primer: {e}",
                cache_path.display()
            );
        }
    }
    pub async fn fetch_packument_full_cached(
        &self,
        name: &str,
        cache_dir: &Path,
    ) -> Result<serde_json::Value, Error> {
        self.fetch_packument_full_cached_with(
            name,
            cache_dir,
            false,
            |_| true,
            |bytes| sonic_rs::from_slice(&bytes),
        )
        .await
    }

    async fn fetch_packument_full_cached_with<T>(
        &self,
        name: &str,
        cache_dir: &Path,
        force_refresh: bool,
        can_reuse: impl Fn(&T) -> bool,
        decode: impl Fn(bytes::Bytes) -> Result<T, sonic_rs::Error> + Copy,
    ) -> Result<T, Error>
    where
        T: serde::de::DeserializeOwned + serde::Serialize + Clone,
    {
        self.fetch_packument_full_cached_written(name, cache_dir, force_refresh, can_reuse, decode)
            .await
            .map(|(packument, _)| packument)
    }

    /// [`Self::fetch_packument_full_cached_with`], also returning the cache
    /// file's bytes when this call wrote them from a 200 response.
    async fn fetch_packument_full_cached_written<T>(
        &self,
        name: &str,
        cache_dir: &Path,
        force_refresh: bool,
        can_reuse: impl Fn(&T) -> bool,
        decode: impl Fn(bytes::Bytes) -> Result<T, sonic_rs::Error> + Copy,
    ) -> Result<(T, Option<FreshFullCacheWrite>), Error>
    where
        T: serde::de::DeserializeOwned + serde::Serialize + Clone,
    {
        let registry_url = self.config.registry_for(name).to_string();
        let cache_path = packument_full_cache_path(cache_dir, name, &registry_url)
            .ok_or_else(|| Error::InvalidName(name.to_string()))?;
        let cached = if force_refresh {
            None
        } else {
            read_cached_full_packument::<T>(&cache_path)
        };

        // --prefer-offline / --offline: trust any cached copy regardless of age.
        // --offline additionally forbids falling back to the network on a miss.
        let force_cache = self.force_cache();
        if let Some(c) = cached.as_ref()
            && (force_cache || cached_is_fresh(c.fetched_at, c.max_age_secs))
        {
            return Ok((cached.unwrap().packument, None));
        }
        if self.network_mode == NetworkMode::Offline {
            return Err(Error::Offline(format!("packument for {name}")));
        }

        // Single-flight: same shape as `fetch_packument_cached_with_entry`.
        // See that method's comment for the why. Keyed `full:<registry>:<name>`
        // so the full and corgi paths don't serialize through each other.
        // Released before any retry backoff sleep so waiters don't pay
        // a serialized recovery cost when the winner hits transient errors.
        let (url, registry_url) = self.packument_url(name);
        let sf_key = format!("full:{registry_url}:{name}");
        let sf_mutex = self.packument_singleflight_mutex(sf_key);
        let mut sf_guard = Some(sf_mutex.lock().await);
        let cached = match read_cached_full_packument::<T>(&cache_path) {
            Some(c)
                if (force_cache || cached_is_fresh(c.fetched_at, c.max_age_secs))
                    && can_reuse(&c.packument) =>
            {
                return Ok((c.packument, None));
            }
            recheck if !force_refresh => recheck.or(cached),
            _ => None,
        };
        let started = std::time::Instant::now();

        // Rebuild the conditional request on each retry. Held in a
        // closure so the revalidation headers are consistent across
        // attempts — a 503 retry with stale `If-None-Match` would be
        // a caching bug.
        let cached_ref = cached.as_ref();
        let label = format!("packument {name}");
        let max_attempts = self.fetch_policy.retries.saturating_add(1);
        for attempt in 0..max_attempts {
            let is_last = attempt + 1 >= max_attempts;
            match {
                let mut req = self
                    .authed_get_for_package(&url, registry_url, name)
                    .header("Accept", PACKUMENT_FULL_ACCEPT)
                    // RFC 9218: packument metadata is resolver-blocking,
                    // mark Critical so H2-aware origins prioritize it
                    // ahead of pending tarball frames.
                    .header(
                        "Priority",
                        aube_util::http::priority::header_value(
                            aube_util::http::priority::Urgency::Critical,
                            false,
                        ),
                    );
                if let Some(c) = cached_ref {
                    if let Some(ref etag) = c.etag {
                        req = req.header("If-None-Match", etag);
                    }
                    if let Some(ref lm) = c.last_modified {
                        req = req.header("If-Modified-Since", lm);
                    }
                }
                req
            }
            .send()
            .await
            {
                Ok(resp) if is_retriable_status(resp.status()) && !is_last => {
                    let wait = retry_after_from(&resp)
                        .unwrap_or_else(|| self.fetch_policy.backoff_for_attempt(attempt + 1));
                    tracing::warn!(
                        attempt = attempt + 1,
                        max_attempts,
                        backoff_ms = wait.as_millis() as u64,
                        status = resp.status().as_u16(),
                        label,
                        code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_TRANSIENT,
                        "retrying HTTP request after transient failure",
                    );
                    drop(sf_guard.take());
                    tokio::time::sleep(wait).await;
                }
                Ok(resp) => {
                    if resp.status() == reqwest::StatusCode::NOT_FOUND {
                        self.maybe_record_slow_metadata(&label, started);
                        return Err(Error::NotFound(name.to_string()));
                    }

                    if resp.status() == reqwest::StatusCode::NOT_MODIFIED
                        && let Some(c) = cached.as_ref()
                    {
                        let revalidated_max_age =
                            parse_cache_control_max_age(&resp).or(c.max_age_secs);
                        if let Err(e) = write_cached_full_packument(
                            &cache_path,
                            c.etag.as_deref(),
                            c.last_modified.as_deref(),
                            now_secs(),
                            revalidated_max_age,
                            &c.packument,
                        ) {
                            tracing::warn!(
                                code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                                "failed to write packument cache {}: {e}",
                                cache_path.display()
                            );
                        }
                        self.maybe_record_slow_metadata(&label, started);
                        return Ok((c.packument.clone(), None));
                    }

                    let (etag, last_modified) = extract_cache_headers(&resp);
                    let max_age_secs = parse_cache_control_max_age(&resp);
                    let resp = resp.error_for_status()?;
                    check_body_cap(&resp, self.fetch_policy.packument_max_bytes, &label)?;
                    match parse_full_response_with(resp, decode).await {
                        Ok(packument) => {
                            let written = match write_cached_full_packument(
                                &cache_path,
                                etag.as_deref(),
                                last_modified.as_deref(),
                                now_secs(),
                                max_age_secs,
                                &packument,
                            ) {
                                Ok(content) => Some(FreshFullCacheWrite {
                                    path: cache_path.clone(),
                                    content: content.into(),
                                }),
                                Err(e) => {
                                    tracing::warn!(
                                        code =
                                            aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                                        "failed to write packument cache {}: {e}",
                                        cache_path.display()
                                    );
                                    None
                                }
                            };
                            self.maybe_record_slow_metadata(&label, started);
                            return Ok((packument, written));
                        }
                        Err(err) if !is_last => {
                            self.fall_back_from_h2_flood(&err);
                            let wait = self.fetch_policy.backoff_for_attempt(attempt + 1);
                            tracing::warn!(
                                    attempt = attempt + 1,
                                    max_attempts,
                                    backoff_ms = wait.as_millis() as u64,
                                    error = %err,
                                    label,
                                    code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_BODY_DECODE,
                            "retrying HTTP request after response body decode error",
                                );
                            drop(sf_guard.take());
                            tokio::time::sleep(wait).await;
                        }
                        Err(err) => {
                            self.fall_back_from_h2_flood(&err);
                            return Err(err);
                        }
                    }
                }
                Err(err) if !is_last => {
                    let wait = self.fetch_policy.backoff_for_attempt(attempt + 1);
                    tracing::warn!(
                        attempt = attempt + 1,
                        max_attempts,
                        backoff_ms = wait.as_millis() as u64,
                        error = %err,
                        label,
                        code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_TRANSPORT,
                        "retrying HTTP request after transport error",
                    );
                    drop(sf_guard.take());
                    tokio::time::sleep(wait).await;
                }
                Err(err) => return Err(err.into()),
            }
        }
        unreachable!("retry loop exited without returning; max_attempts was {max_attempts}")
    }

    /// Fetch the full (non-corgi) packument for a package and parse it
    /// into [`Packument`]. Unlike [`Self::fetch_packument_cached`], the
    /// result includes the `time` map — needed for
    /// `--resolution-mode=time-based`. Shares on-disk cache layout with
    /// [`Self::fetch_packument_full_cached`] so callers pay one network
    /// fetch for both the `aube view`-style full JSON and the time map.
    ///
    /// Hot path on warm cache: reads the cache file once and uses
    /// `sonic-rs` to deserialize the wrapper directly into the typed
    /// [`Packument`] shape in a single pass. This avoids the older
    /// `serde_json::Value` + `serde_json::from_value` round-trip, which
    /// walked the cached JSON twice on every resolver read.
    pub async fn fetch_packument_with_time_cached(
        &self,
        name: &str,
        cache_dir: &Path,
    ) -> Result<Packument, Error> {
        // Fast path: try the warm-cache read first. Matches the
        // freshness window logic in `fetch_packument_full_cached`
        // exactly so the two APIs share revalidation behavior.
        let registry_url = self.config.registry_for(name).to_string();
        let cache_path = packument_full_cache_path(cache_dir, name, &registry_url)
            .ok_or_else(|| Error::InvalidName(name.to_string()))?;
        let force_cache = self.force_cache();
        if let Some(packument) = read_cached_full_packument_typed(&cache_path, force_cache) {
            return Ok(packument);
        }

        // Keep the complete response in the shared cache, but decode the
        // install shape directly instead of building an intermediate JSON tree.
        let raw = self
            .fetch_packument_full_cached_with(
                name,
                cache_dir,
                false,
                |_| true,
                RawPackument::from_bytes,
            )
            .await?;
        sonic_rs::from_slice(&raw.0)
            .map_err(|e| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
    }

    pub async fn fetch_packument_with_time_cached_after_lookup(
        &self,
        name: &str,
        cache_dir: &Path,
        lookup: CachedPackumentLookup,
    ) -> Result<Packument, Error> {
        match lookup.cached {
            Some(CachedPackumentLookupEntry::Full(cached)) => {
                self.revalidate_full_packument_typed(name, cache_dir, cached)
                    .await
            }
            _ => self.fetch_packument_with_time_cached(name, cache_dir).await,
        }
    }

    /// Fetch complete selection and trust history while deferring dependency
    /// metadata decoding until a release is selected. Uses the canonical full
    /// cache and the same conditional requests, single-flight gate, and retries.
    pub async fn fetch_resolution_packument_after_lookup(
        &self,
        name: &str,
        cache_dir: &Path,
        lookup: CachedPackumentLookup,
    ) -> Result<crate::ResolutionPackument, Error> {
        if let Some(CachedPackumentLookupEntry::Full(cached)) = lookup.cached {
            return self
                .revalidate_full_packument_typed(name, cache_dir, cached)
                .await
                .map(Into::into);
        }
        let (raw, written) = self
            .fetch_packument_full_cached_written(
                name,
                cache_dir,
                false,
                |_| true,
                RawPackument::from_bytes,
            )
            .await?;
        if let Some(packument) = resolution_from_fresh_write_blocking(written).await {
            return Ok(packument);
        }
        raw.into_resolution()
            .map_err(|e| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
    }

    /// Refresh an incomplete inventory without validators, preserving its disk
    /// entry until a response replaces it through the normal atomic cache write.
    /// A required version allows a fresh inventory written by a concurrent
    /// request to satisfy this refresh. `None` forces an unconditional request.
    /// Offline mode still forbids the request.
    pub async fn refresh_resolution_packument(
        &self,
        name: &str,
        cache_dir: &Path,
        required_version: Option<&str>,
    ) -> Result<crate::ResolutionPackument, Error> {
        let (raw, written) = self
            .fetch_packument_full_cached_written(
                name,
                cache_dir,
                true,
                |raw: &RawPackument| {
                    required_version
                        .is_some_and(|version| sonic_rs::get(&raw.0, ["versions", version]).is_ok())
                },
                RawPackument::from_bytes,
            )
            .await?;
        if let Some(packument) = resolution_from_fresh_write_blocking(written).await {
            return Ok(packument);
        }
        raw.into_resolution()
            .map_err(|e| Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e)))
    }

    /// Fetch the compact trust history (`time` map plus per-version trust
    /// evidence) for a package, backed by its own small on-disk cache.
    ///
    /// The lockfile trust-policy validator calls this once per package
    /// *name* in the locked graph. It hits the same full-packument
    /// endpoint as [`Self::fetch_packument_with_time_cached`], but
    /// decodes only the fields the no-downgrade check reads and caches
    /// that compact shape instead of the multi-megabyte raw document —
    /// cold validations skip the `serde_json::Value` round-trip and the
    /// full-packument cache write, warm revalidations re-read kilobytes
    /// instead of megabytes per name.
    pub async fn fetch_trust_history_cached(
        &self,
        name: &str,
        cache_dir: &Path,
    ) -> Result<crate::PackumentTrustHistory, Error> {
        let cache_registry_url = self.config.registry_for(name).to_string();
        // Same per-origin/name file layout as the packument caches;
        // only the cache root differs (`trust-history-v1/`).
        let cache_path = packument_full_cache_path(cache_dir, name, &cache_registry_url)
            .ok_or_else(|| Error::InvalidName(name.to_string()))?;
        let force_cache = self.force_cache();
        let cached = read_cached_trust_history(&cache_path);
        if let Some(c) = &cached
            && (force_cache || cached_is_fresh(c.fetched_at, c.max_age_secs))
        {
            return Ok(c.history.clone());
        }
        if self.network_mode == NetworkMode::Offline {
            // A stale entry beats failing outright: offline installs
            // can't revalidate anything, and the caller already decided
            // offline installs may proceed.
            if let Some(c) = cached {
                return Ok(c.history);
            }
            return Err(Error::Offline(format!("trust history for {name}")));
        }

        let (url, registry_url) = self.packument_url(name);
        let etag = cached.as_ref().and_then(|c| c.etag.clone());
        let last_modified = cached.as_ref().and_then(|c| c.last_modified.clone());
        let label = format!("trust history {name}");
        let started = std::time::Instant::now();
        // Single attempt loop covering send *and* body decode, matching
        // `fetch_packument_full_cached`: a truncated or malformed body on
        // an otherwise-successful response is retriable, and letting it
        // through would abort trust validation for the whole install.
        let max_attempts = self.fetch_policy.retries.saturating_add(1);
        for attempt in 0..max_attempts {
            let is_last = attempt + 1 >= max_attempts;
            let resp = match {
                let mut req = self
                    .authed_get_for_package(&url, registry_url, name)
                    .header("Accept", PACKUMENT_FULL_ACCEPT);
                if let Some(ref etag) = etag {
                    req = req.header("If-None-Match", etag);
                }
                if let Some(ref lm) = last_modified {
                    req = req.header("If-Modified-Since", lm);
                }
                req
            }
            .send()
            .await
            {
                Ok(resp) if is_retriable_status(resp.status()) && !is_last => {
                    let wait = retry_after_from(&resp)
                        .unwrap_or_else(|| self.fetch_policy.backoff_for_attempt(attempt + 1));
                    tracing::warn!(
                        attempt = attempt + 1,
                        max_attempts,
                        backoff_ms = wait.as_millis() as u64,
                        status = resp.status().as_u16(),
                        label,
                        code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_TRANSIENT,
                        "retrying HTTP request after transient failure",
                    );
                    tokio::time::sleep(wait).await;
                    continue;
                }
                Ok(resp) => resp,
                Err(_) if !is_last => {
                    let wait = self.fetch_policy.backoff_for_attempt(attempt + 1);
                    tokio::time::sleep(wait).await;
                    continue;
                }
                Err(e) => return Err(e.into()),
            };

            if resp.status() == reqwest::StatusCode::NOT_FOUND {
                self.maybe_record_slow_metadata(&label, started);
                return Err(Error::NotFound(name.to_string()));
            }
            if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
                if let Some(mut c) = cached {
                    c.max_age_secs = parse_cache_control_max_age(&resp).or(c.max_age_secs);
                    c.fetched_at = now_secs();
                    if let Err(e) = write_cached_trust_history(&cache_path, &c) {
                        tracing::warn!(
                            code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                            "failed to write trust-history cache {}: {e}",
                            cache_path.display()
                        );
                    }
                    self.maybe_record_slow_metadata(&label, started);
                    return Ok(c.history);
                }
                // 304 without a cached entry means we never sent
                // conditional headers — a misbehaving registry. Treat as
                // a hard error rather than parsing the empty body.
                return Err(Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "registry returned 304 for unconditional trust-history request: {name}"
                    ),
                )));
            }

            let resp = resp.error_for_status()?;
            check_body_cap(
                &resp,
                self.fetch_policy.packument_max_bytes,
                "packument-trust-history",
            )?;
            let (etag, last_modified) = extract_cache_headers(&resp);
            let max_age_secs = parse_cache_control_max_age(&resp);
            match parse_full_response::<crate::PackumentTrustHistory>(resp).await {
                Ok(history) => {
                    let to_cache = CachedTrustHistory {
                        schema: TRUST_HISTORY_SCHEMA,
                        etag,
                        last_modified,
                        fetched_at: now_secs(),
                        max_age_secs,
                        history,
                    };
                    if let Err(e) = write_cached_trust_history(&cache_path, &to_cache) {
                        tracing::warn!(
                            code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                            "failed to write trust-history cache {}: {e}",
                            cache_path.display()
                        );
                    }
                    self.maybe_record_slow_metadata(&label, started);
                    return Ok(to_cache.history);
                }
                Err(err) if !is_last => {
                    self.fall_back_from_h2_flood(&err);
                    let wait = self.fetch_policy.backoff_for_attempt(attempt + 1);
                    tracing::warn!(
                        attempt = attempt + 1,
                        max_attempts,
                        backoff_ms = wait.as_millis() as u64,
                        label,
                        error = %err,
                        code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_TRANSIENT,
                        "retrying HTTP request after body read failure",
                    );
                    tokio::time::sleep(wait).await;
                }
                Err(err) => {
                    self.fall_back_from_h2_flood(&err);
                    return Err(err);
                }
            }
        }
        unreachable!("retry loop exited without returning; max_attempts was {max_attempts}")
    }

    pub(super) async fn revalidate_full_packument_typed(
        &self,
        name: &str,
        cache_dir: &Path,
        cached: CachedFullPackumentTyped,
    ) -> Result<Packument, Error> {
        let force_cache = self.force_cache();
        if force_cache || cached_is_fresh(cached.fetched_at, cached.max_age_secs) {
            return Ok(cached.packument);
        }
        if self.network_mode == NetworkMode::Offline {
            return Err(Error::Offline(format!("packument for {name}")));
        }

        let registry_url = self.config.registry_for(name).to_string();
        let cache_path = packument_full_cache_path(cache_dir, name, &registry_url)
            .ok_or_else(|| Error::InvalidName(name.to_string()))?;
        let (url, registry_url) = self.packument_url(name);

        // Single-flight: see `fetch_packument_cached_with_entry`.
        // Coalesce concurrent revalidations for the same name into one
        // network conditional-GET; later waiters re-read the warm cache.
        // Released before any retry backoff sleep so waiters don't pay
        // a serialized recovery cost when the winner hits transient errors.
        let sf_key = format!("full:{registry_url}:{name}");
        let sf_mutex = self.packument_singleflight_mutex(sf_key);
        let mut sf_guard = Some(sf_mutex.lock().await);
        // A waiter only needs to decode releases when another request has
        // refreshed the cache. Stale entries retain the typed snapshot above.
        if let Some(refreshed) = read_cached_full_packument_raw(&cache_path)
            && (force_cache || cached_is_fresh(refreshed.fetched_at, refreshed.max_age_secs))
            && let Ok(packument) = sonic_rs::from_slice(&refreshed.packument.0)
        {
            return Ok(packument);
        }

        let label = format!("packument {name}");
        let started = std::time::Instant::now();
        let max_attempts = self.fetch_policy.retries.saturating_add(1);

        for attempt in 0..max_attempts {
            let is_last = attempt + 1 >= max_attempts;
            match {
                let mut req = self
                    .authed_get_for_package(&url, registry_url, name)
                    .header("Accept", PACKUMENT_FULL_ACCEPT);
                if let Some(ref etag) = cached.etag {
                    req = req.header("If-None-Match", etag);
                }
                if let Some(ref lm) = cached.last_modified {
                    req = req.header("If-Modified-Since", lm);
                }
                req
            }
            .send()
            .await
            {
                Ok(resp) if is_retriable_status(resp.status()) && !is_last => {
                    let wait = retry_after_from(&resp)
                        .unwrap_or_else(|| self.fetch_policy.backoff_for_attempt(attempt + 1));
                    tracing::warn!(
                        attempt = attempt + 1,
                        max_attempts,
                        backoff_ms = wait.as_millis() as u64,
                        status = resp.status().as_u16(),
                        label,
                        code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_TRANSIENT,
                        "retrying HTTP request after transient failure",
                    );
                    drop(sf_guard.take());
                    tokio::time::sleep(wait).await;
                }
                Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
                    self.maybe_record_slow_metadata(&label, started);
                    return Err(Error::NotFound(name.to_string()));
                }
                Ok(resp) if resp.status() == reqwest::StatusCode::NOT_MODIFIED => {
                    let revalidated_max_age =
                        parse_cache_control_max_age(&resp).or(cached.max_age_secs);
                    let to_cache =
                        if let Some(to_cache) = read_cached_full_packument_raw(&cache_path) {
                            to_cache
                        } else {
                            let packument = sonic_rs::to_vec(&cached.packument).map_err(|e| {
                                Error::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
                            })?;
                            CachedFullPackument {
                                etag: cached.etag.clone(),
                                last_modified: cached.last_modified.clone(),
                                fetched_at: cached.fetched_at,
                                max_age_secs: cached.max_age_secs,
                                packument: RawPackument(bytes::Bytes::from(packument)),
                            }
                        };
                    if let Err(e) = write_cached_full_packument(
                        &cache_path,
                        to_cache.etag.as_deref(),
                        to_cache.last_modified.as_deref(),
                        now_secs(),
                        revalidated_max_age,
                        &to_cache.packument,
                    ) {
                        tracing::warn!(
                            code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                            "failed to write packument cache {}: {e}",
                            cache_path.display()
                        );
                    }
                    self.maybe_record_slow_metadata(&label, started);
                    return Ok(cached.packument);
                }
                Ok(resp) => {
                    let (etag, last_modified) = extract_cache_headers(&resp);
                    let max_age_secs = parse_cache_control_max_age(&resp);
                    let resp = resp.error_for_status()?;
                    check_body_cap(&resp, self.fetch_policy.packument_max_bytes, &label)?;
                    match parse_full_response::<serde_json::Value>(resp).await {
                        Ok(value) => {
                            if let Err(e) = write_cached_full_packument(
                                &cache_path,
                                etag.as_deref(),
                                last_modified.as_deref(),
                                now_secs(),
                                max_age_secs,
                                &value,
                            ) {
                                tracing::warn!(
                                    code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                                    "failed to write packument cache {}: {e}",
                                    cache_path.display()
                                );
                            }
                            let packument: Packument =
                                serde_json::from_value(value).map_err(|e| {
                                    Error::Io(std::io::Error::new(
                                        std::io::ErrorKind::InvalidData,
                                        e,
                                    ))
                                })?;
                            self.maybe_record_slow_metadata(&label, started);
                            return Ok(packument);
                        }
                        Err(err) if !is_last => {
                            self.fall_back_from_h2_flood(&err);
                            let wait = self.fetch_policy.backoff_for_attempt(attempt + 1);
                            tracing::warn!(
                                    attempt = attempt + 1,
                                    max_attempts,
                                    backoff_ms = wait.as_millis() as u64,
                                    error = %err,
                                    label,
                                    code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_BODY_DECODE,
                            "retrying HTTP request after response body decode error",
                                );
                            drop(sf_guard.take());
                            tokio::time::sleep(wait).await;
                        }
                        Err(err) => {
                            self.fall_back_from_h2_flood(&err);
                            return Err(err);
                        }
                    }
                }
                Err(err) if !is_last => {
                    let wait = self.fetch_policy.backoff_for_attempt(attempt + 1);
                    tracing::warn!(
                        attempt = attempt + 1,
                        max_attempts,
                        backoff_ms = wait.as_millis() as u64,
                        error = %err,
                        label,
                        code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_TRANSPORT,
                        "retrying HTTP request after transport error",
                    );
                    drop(sf_guard.take());
                    tokio::time::sleep(wait).await;
                }
                Err(err) => return Err(err.into()),
            }
        }
        unreachable!("retry loop exited without returning; max_attempts was {max_attempts}")
    }

    /// Fetch the abbreviated packument for a package (corgi format).
    pub async fn fetch_packument(&self, name: &str) -> Result<Packument, Error> {
        self.fetch_packument_uncached(name, false).await
    }

    /// Fetch the full packument (with the `time` map) without touching the
    /// disk cache. npmjs.org omits `time` from corgi responses, so callers
    /// that need publish times but must see the registry's current state
    /// (`update`, `dedupe`) use this instead of [`Self::fetch_packument`].
    pub async fn fetch_packument_with_time(&self, name: &str) -> Result<Packument, Error> {
        self.fetch_packument_uncached(name, true).await
    }

    async fn fetch_packument_uncached(&self, name: &str, full: bool) -> Result<Packument, Error> {
        if self.network_mode == NetworkMode::Offline {
            return Err(Error::Offline(format!("packument for {name}")));
        }
        let (url, registry_url) = self.packument_url(name);
        let label = format!("packument {name}");
        let _diag_full =
            aube_util::diag::Span::new(aube_util::diag::Category::Registry, "fetch_packument")
                .with_meta_fn(|| format!(r#"{{"name":{}}}"#, aube_util::diag::jstr(name)));
        let max_attempts = self.fetch_policy.retries.saturating_add(1);
        let started = std::time::Instant::now();
        for attempt in 0..max_attempts {
            let is_last = attempt + 1 >= max_attempts;
            let _diag_attempt = aube_util::diag::Span::new(
                aube_util::diag::Category::Registry,
                "packument_http_attempt",
            )
            .with_meta_fn(|| {
                format!(
                    r#"{{"name":{},"attempt":{}}}"#,
                    aube_util::diag::jstr(name),
                    attempt + 1
                )
            });
            let _attempt_send_t0 = std::time::Instant::now();
            match {
                let req = self
                    .authed_get_for_package(&url, registry_url, name)
                    // RFC 9218: packument metadata is resolver-blocking,
                    // mark Critical so Cloudflare/Fastly H2 schedulers
                    // prioritize it ahead of pending tarball frames on
                    // the shared connection.
                    .header(
                        "Priority",
                        aube_util::http::priority::header_value(
                            aube_util::http::priority::Urgency::Critical,
                            false,
                        ),
                    );
                if full {
                    req.header("Accept", PACKUMENT_FULL_ACCEPT)
                } else if force_full_packument() {
                    req
                } else {
                    req.header("Accept", PACKUMENT_ACCEPT)
                }
            }
            .send()
            .await
            {
                Ok(resp) if is_retriable_status(resp.status()) && !is_last => {
                    let wait = retry_after_from(&resp)
                        .unwrap_or_else(|| self.fetch_policy.backoff_for_attempt(attempt + 1));
                    tracing::warn!(
                        attempt = attempt + 1,
                        max_attempts,
                        backoff_ms = wait.as_millis() as u64,
                        status = resp.status().as_u16(),
                        label,
                        code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_TRANSIENT,
                        "retrying HTTP request after transient failure",
                    );
                    tokio::time::sleep(wait).await;
                }
                Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
                    self.maybe_record_slow_metadata(&label, started);
                    return Err(Error::NotFound(name.to_string()));
                }
                Ok(resp) => {
                    aube_util::diag::event_lazy(
                        aube_util::diag::Category::Registry,
                        "packument_first_byte",
                        _attempt_send_t0.elapsed(),
                        || {
                            format!(
                                r#"{{"name":{},"status":{}}}"#,
                                aube_util::diag::jstr(name),
                                resp.status().as_u16()
                            )
                        },
                    );
                    let _diag_parse = aube_util::diag::Span::new(
                        aube_util::diag::Category::Registry,
                        "packument_body_parse",
                    )
                    .with_meta_fn(|| format!(r#"{{"name":{}}}"#, aube_util::diag::jstr(name)));
                    let resp = resp.error_for_status()?;
                    check_body_cap(&resp, self.fetch_policy.packument_max_bytes, &label)?;
                    match parse_full_response::<Packument>(resp).await {
                        Ok(packument) => {
                            drop(_diag_parse);
                            self.maybe_record_slow_metadata(&label, started);
                            return Ok(packument);
                        }
                        Err(err) if !is_last => {
                            self.fall_back_from_h2_flood(&err);
                            let wait = self.fetch_policy.backoff_for_attempt(attempt + 1);
                            tracing::warn!(
                                    attempt = attempt + 1,
                                    max_attempts,
                                    backoff_ms = wait.as_millis() as u64,
                                    error = %err,
                                    label,
                                    code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_BODY_DECODE,
                            "retrying HTTP request after response body decode error",
                                );
                            tokio::time::sleep(wait).await;
                        }
                        Err(err) => {
                            self.fall_back_from_h2_flood(&err);
                            return Err(err);
                        }
                    }
                }
                Err(err) if !is_last => {
                    let wait = self.fetch_policy.backoff_for_attempt(attempt + 1);
                    tracing::warn!(
                        attempt = attempt + 1,
                        max_attempts,
                        backoff_ms = wait.as_millis() as u64,
                        error = %err,
                        label,
                        code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_TRANSPORT,
                        "retrying HTTP request after transport error",
                    );
                    tokio::time::sleep(wait).await;
                }
                Err(err) => return Err(err.into()),
            }
        }
        unreachable!("retry loop exited without returning; max_attempts was {max_attempts}")
    }

    /// Fetch a packument using a disk-backed cache:
    ///   - If a cached entry exists and is younger than PACKUMENT_TTL_SECS, return it
    ///     immediately (no network).
    ///   - Otherwise, send a conditional request with If-None-Match/If-Modified-Since.
    ///     On 304, refresh the cache timestamp and return the cached body.
    ///   - On 200, write the new packument to disk.
    pub async fn fetch_packument_cached(
        &self,
        name: &str,
        cache_dir: &Path,
    ) -> Result<Packument, Error> {
        let registry_url = self.config.registry_for(name).to_string();
        let cache_path = packument_cache_path(cache_dir, name, &registry_url)
            .ok_or_else(|| Error::InvalidName(name.to_string()))?;
        let cached = read_cached_packument(&cache_path);
        self.fetch_packument_cached_with_entry(name, cache_path, cached)
            .await
    }

    pub async fn fetch_packument_cached_after_lookup(
        &self,
        name: &str,
        cache_dir: &Path,
        lookup: CachedPackumentLookup,
    ) -> Result<Packument, Error> {
        let registry_url = self.config.registry_for(name).to_string();
        let cache_path = packument_cache_path(cache_dir, name, &registry_url)
            .ok_or_else(|| Error::InvalidName(name.to_string()))?;
        let cached = match lookup.cached {
            Some(CachedPackumentLookupEntry::Abbreviated(cached)) => Some(cached),
            _ => read_cached_packument(&cache_path),
        };
        self.fetch_packument_cached_with_entry(name, cache_path, cached)
            .await
    }

    pub(super) async fn fetch_packument_cached_with_entry(
        &self,
        name: &str,
        cache_path: PathBuf,
        cached: Option<CachedPackument>,
    ) -> Result<Packument, Error> {
        // Fast path: trust the cache if it's still fresh.
        // Move out of the wrapper to avoid cloning the Packument.
        // --prefer-offline / --offline extend "fresh" to "any cached entry"
        // so we skip revalidation and, for --offline, the network entirely.
        let force_cache = self.force_cache();
        if let Some(c) = cached.as_ref()
            && (force_cache || cached_is_fresh(c.fetched_at, c.max_age_secs))
        {
            return Ok(cached.unwrap().packument);
        }
        if self.network_mode == NetworkMode::Offline {
            return Err(Error::Offline(format!("packument for {name}")));
        }

        // Single-flight: when a pre-resolver speculative prefetch and
        // the resolver's BFS both ask for the same name within the
        // same install, the first one to land here does the network
        // fetch + cache write. The second one blocks on the per-name
        // tokio Mutex and re-reads the (now warm) disk cache on
        // wake-up, skipping the duplicate GET entirely. Keyed by
        // `corgi:<registry>:<name>` so corgi and full caches stay
        // independent. Drops the std lock immediately — only the
        // tokio Mutex is held across the network await.
        //
        // Released before any retry backoff sleep so a winner stuck
        // in exponential backoff against a flaky registry doesn't
        // serialize the recovery of N concurrent waiters behind it.
        let (url, registry_url) = self.packument_url(name);
        let sf_key = format!("corgi:{registry_url}:{name}");
        let sf_mutex = self.packument_singleflight_mutex(sf_key);
        let mut sf_guard = Some(sf_mutex.lock().await);
        // Re-read the cache under the lock — another task may have
        // populated it while we waited. Costs one disk read per
        // coalesced caller but saves a full HTTP round-trip.
        let cached = match read_cached_packument(&cache_path) {
            Some(c) if force_cache || cached_is_fresh(c.fetched_at, c.max_age_secs) => {
                return Ok(c.packument);
            }
            recheck => recheck.or(cached),
        };

        // Normally we ask for the abbreviated (corgi) response so we
        // get a smaller payload. See `force_full_packument()` for why
        // this escape hatch exists — it is strictly a BATS/fixture
        // workaround, never a user-facing tunable.
        //
        // Revalidation headers are rebuilt per attempt (same contract
        // as `fetch_packument_full_cached`) so retries on 503 keep
        // using the correct `If-None-Match` / `If-Modified-Since`
        // without silently stripping cache hints.
        let cached_ref = cached.as_ref();
        let label = format!("packument {name}");
        let max_attempts = self.fetch_policy.retries.saturating_add(1);
        let started = std::time::Instant::now();
        for attempt in 0..max_attempts {
            let is_last = attempt + 1 >= max_attempts;
            match {
                let mut req = self
                    .authed_get_for_package(&url, registry_url, name)
                    .header(
                        "Priority",
                        aube_util::http::priority::header_value(
                            aube_util::http::priority::Urgency::Critical,
                            false,
                        ),
                    );
                if !force_full_packument() {
                    req = req.header("Accept", PACKUMENT_ACCEPT);
                }
                if let Some(c) = cached_ref {
                    if let Some(ref etag) = c.etag {
                        req = req.header("If-None-Match", etag);
                    }
                    if let Some(ref lm) = c.last_modified {
                        req = req.header("If-Modified-Since", lm);
                    }
                }
                req
            }
            .send()
            .await
            {
                Ok(resp) if is_retriable_status(resp.status()) && !is_last => {
                    let wait = retry_after_from(&resp)
                        .unwrap_or_else(|| self.fetch_policy.backoff_for_attempt(attempt + 1));
                    tracing::warn!(
                        attempt = attempt + 1,
                        max_attempts,
                        backoff_ms = wait.as_millis() as u64,
                        status = resp.status().as_u16(),
                        label,
                        code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_TRANSIENT,
                        "retrying HTTP request after transient failure",
                    );
                    drop(sf_guard.take());
                    tokio::time::sleep(wait).await;
                }
                Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
                    self.maybe_record_slow_metadata(&label, started);
                    return Err(Error::NotFound(name.to_string()));
                }
                Ok(resp)
                    if resp.status() == reqwest::StatusCode::NOT_MODIFIED && cached.is_some() =>
                {
                    let c = cached.as_ref().unwrap();
                    let revalidated_max_age = parse_cache_control_max_age(&resp).or(c.max_age_secs);
                    let to_cache = CachedPackument {
                        etag: c.etag.clone(),
                        last_modified: c.last_modified.clone(),
                        fetched_at: now_secs(),
                        max_age_secs: revalidated_max_age,
                        packument: c.packument.clone(),
                    };
                    if let Err(e) = write_cached_packument(&cache_path, &to_cache) {
                        tracing::warn!(
                            code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                            "failed to write packument cache {}: {e}",
                            cache_path.display()
                        );
                    }
                    self.maybe_record_slow_metadata(&label, started);
                    return Ok(c.packument.clone());
                }
                Ok(resp) => {
                    let (etag, last_modified) = extract_cache_headers(&resp);
                    let max_age_secs = parse_cache_control_max_age(&resp);

                    let resp = resp.error_for_status()?;
                    check_body_cap(&resp, self.fetch_policy.packument_max_bytes, &label)?;
                    match parse_full_response::<Packument>(resp).await {
                        Ok(packument) => {
                            let to_cache = CachedPackument {
                                etag,
                                last_modified,
                                fetched_at: now_secs(),
                                max_age_secs,
                                packument: packument.clone(),
                            };
                            if let Err(e) = write_cached_packument(&cache_path, &to_cache) {
                                tracing::warn!(
                                    code = aube_codes::warnings::WARN_AUBE_PACKUMENT_CACHE_WRITE,
                                    "failed to write packument cache {}: {e}",
                                    cache_path.display()
                                );
                            }
                            self.maybe_record_slow_metadata(&label, started);
                            return Ok(packument);
                        }
                        Err(err) if !is_last => {
                            self.fall_back_from_h2_flood(&err);
                            let wait = self.fetch_policy.backoff_for_attempt(attempt + 1);
                            tracing::warn!(
                                    attempt = attempt + 1,
                                    max_attempts,
                                    backoff_ms = wait.as_millis() as u64,
                                    error = %err,
                                    label,
                                    code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_BODY_DECODE,
                            "retrying HTTP request after response body decode error",
                                );
                            drop(sf_guard.take());
                            tokio::time::sleep(wait).await;
                        }
                        Err(err) => {
                            self.fall_back_from_h2_flood(&err);
                            return Err(err);
                        }
                    }
                }
                Err(err) if !is_last => {
                    let wait = self.fetch_policy.backoff_for_attempt(attempt + 1);
                    tracing::warn!(
                        attempt = attempt + 1,
                        max_attempts,
                        backoff_ms = wait.as_millis() as u64,
                        error = %err,
                        label,
                        code = aube_codes::warnings::WARN_AUBE_HTTP_RETRY_TRANSPORT,
                        "retrying HTTP request after transport error",
                    );
                    drop(sf_guard.take());
                    tokio::time::sleep(wait).await;
                }
                Err(err) => return Err(err.into()),
            }
        }
        unreachable!("retry loop exited without returning; max_attempts was {max_attempts}")
    }
}

#[cfg(test)]
mod resolution_index_tests {
    use super::*;

    #[test]
    fn derived_index_tracks_the_full_cache_and_invalidates_after_rewrite() {
        let cache = tempfile::tempdir().unwrap();
        let client = RegistryClient::new("https://registry.npmjs.org/");
        let first: Packument = serde_json::from_value(serde_json::json!({
            "name": "index-demo",
            "versions": {
                "1.0.0": {"name": "index-demo", "version": "1.0.0", "dependencies": {"child": "^1"}},
                "1.1.0": {"name": "index-demo", "version": "1.1.0", "deprecated": "old", "approver": {"name": "reviewer"}}
            },
            "dist-tags": {"latest": "1.0.0"},
            "time": {"1.0.0": "2024-01-01T00:00:00.000Z", "1.1.0": "2024-02-01T00:00:00.000Z"}
        }))
        .unwrap();
        client.seed_full_packument_cache("index-demo", cache.path(), &first, None, None, true);
        let path = packument_full_cache_path(
            cache.path(),
            "index-demo",
            client.config.registry_for("index-demo"),
        )
        .unwrap();
        let dotted_package_path = packument_full_cache_path(
            cache.path(),
            "index-demo.resolution-index-v2",
            client.config.registry_for("index-demo.resolution-index-v2"),
        )
        .unwrap();
        assert_ne!(resolution_index_path(&path), dotted_package_path);
        let initial = client
            .cached_resolution_packument("index-demo", cache.path())
            .packument
            .unwrap();
        assert!(resolution_index_path(&path).exists());
        assert!(initial.versions["1.1.0"].is_deprecated());
        assert_eq!(
            initial.versions["1.0.0"].metadata().unwrap().dependencies["child"],
            "^1"
        );
        let indexed = client
            .cached_resolution_packument("index-demo", cache.path())
            .packument
            .unwrap();
        assert_eq!(indexed.time, initial.time);
        assert_eq!(indexed.versions.len(), 2);
        assert_eq!(
            serde_json::to_value(indexed.versions["1.1.0"].trust_metadata()).unwrap(),
            serde_json::to_value(initial.versions["1.1.0"].trust_metadata()).unwrap()
        );

        let second: Packument = serde_json::from_value(serde_json::json!({
            "name": "index-demo",
            "versions": {"2.0.0": {"name": "index-demo", "version": "2.0.0"}},
            "dist-tags": {"latest": "2.0.0"}
        }))
        .unwrap();
        write_cached_full_packument(&path, None, None, now_secs(), None, &second).unwrap();
        let after_rewrite = client
            .cached_resolution_packument("index-demo", cache.path())
            .packument
            .unwrap();
        assert!(after_rewrite.versions.contains_key("2.0.0"));
        assert!(!after_rewrite.versions.contains_key("1.0.0"));
    }

    #[test]
    fn stale_v1_index_without_npm_user_approver_is_not_read() {
        let cache = tempfile::tempdir().unwrap();
        let client = RegistryClient::new("https://registry.npmjs.org/");
        let packument: Packument = serde_json::from_value(serde_json::json!({
            "name": "index-demo",
            "versions": {"1.0.0": {
                "name": "index-demo",
                "version": "1.0.0",
                "_npmUser": {"approver": {"name": "reviewer"}}
            }},
            "time": {"1.0.0": "2024-01-01T00:00:00.000Z"}
        }))
        .unwrap();
        client.seed_full_packument_cache("index-demo", cache.path(), &packument, None, None, true);
        let path = packument_full_cache_path(
            cache.path(),
            "index-demo",
            client.config.registry_for("index-demo"),
        )
        .unwrap();
        let mut v1 = path.as_os_str().to_owned();
        v1.push(".resolution-index-v1");
        std::fs::write(PathBuf::from(v1), b"stale index without approver").unwrap();

        let lookup = client
            .cached_resolution_packument("index-demo", cache.path())
            .packument
            .unwrap();
        assert!(
            lookup.versions["1.0.0"]
                .trust_metadata()
                .npm_user
                .as_ref()
                .and_then(|u| u.approver.as_ref())
                .is_some()
        );
        assert!(resolution_index_path(&path).exists());
    }

    #[test]
    fn derived_index_rejects_same_length_rewrite_with_unchanged_timestamp() {
        let cache = tempfile::tempdir().unwrap();
        let client = RegistryClient::new("https://registry.npmjs.org/");
        let packument: Packument = serde_json::from_value(serde_json::json!({
            "name": "index-demo",
            "versions": {"1.0.0": {"name": "index-demo", "version": "1.0.0"}},
            "dist-tags": {"latest": "1.0.0"}
        }))
        .unwrap();
        client.seed_full_packument_cache("index-demo", cache.path(), &packument, None, None, true);
        let path = packument_full_cache_path(
            cache.path(),
            "index-demo",
            client.config.registry_for("index-demo"),
        )
        .unwrap();
        let initial = client
            .cached_resolution_packument("index-demo", cache.path())
            .packument
            .unwrap();
        assert!(initial.versions.contains_key("1.0.0"));
        assert!(resolution_index_path(&path).exists());

        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let original = std::fs::read_to_string(&path).unwrap();
        let rewritten = original.replace("1.0.0", "2.0.0");
        assert_eq!(original.len(), rewritten.len());
        std::fs::write(&path, rewritten).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(std::fs::FileTimes::new().set_modified(modified))
            .unwrap();

        let after_rewrite = client
            .cached_resolution_packument("index-demo", cache.path())
            .packument
            .unwrap();
        assert!(after_rewrite.versions.contains_key("2.0.0"));
        assert!(!after_rewrite.versions.contains_key("1.0.0"));
    }

    /// A restored or copied cache gives the same bytes a new inode and mtime.
    /// The index still matches by length and digest, so it is read as is.
    #[cfg(unix)]
    #[test]
    fn derived_index_survives_a_copy_of_the_cache() {
        use std::os::unix::fs::MetadataExt;
        let cache = tempfile::tempdir().unwrap();
        let client = RegistryClient::new("https://registry.npmjs.org/");
        let packument: Packument = serde_json::from_value(serde_json::json!({
            "name": "index-demo",
            "versions": {"1.0.0": {"name": "index-demo", "version": "1.0.0", "dependencies": {"child": "^1"}}},
            "dist-tags": {"latest": "1.0.0"}
        }))
        .unwrap();
        client.seed_full_packument_cache("index-demo", cache.path(), &packument, None, None, true);
        let path = packument_full_cache_path(
            cache.path(),
            "index-demo",
            client.config.registry_for("index-demo"),
        )
        .unwrap();
        client
            .cached_resolution_packument("index-demo", cache.path())
            .packument
            .unwrap();
        let index_path = resolution_index_path(&path);
        assert!(index_path.exists());

        let copy = path.with_extension("copy");
        std::fs::copy(&path, &copy).unwrap();
        std::fs::rename(&copy, &path).unwrap();
        let index_inode = std::fs::metadata(&index_path).unwrap().ino();

        let restored = client
            .cached_resolution_packument("index-demo", cache.path())
            .packument
            .unwrap();
        assert_eq!(
            restored.versions["1.0.0"].metadata().unwrap().dependencies["child"],
            "^1"
        );
        // The fallback parse rewrites the index atomically, giving it a new
        // inode; reading it leaves the file alone.
        assert_eq!(std::fs::metadata(&index_path).unwrap().ino(), index_inode);
    }

    /// The first resolution of a package fetches it; the index written with
    /// the cache lets the next process skip parsing the file.
    #[tokio::test]
    async fn network_resolution_fetch_indexes_the_cache_it_writes() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/demo"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("Cache-Control", "max-age=300")
                    .set_body_json(serde_json::json!({
                        "name": "demo",
                        "versions": {
                            "1.0.0": {"name": "demo", "version": "1.0.0", "dependencies": {"child": "^1"}},
                            "1.1.0": {"name": "demo", "version": "1.1.0", "deprecated": "old"}
                        },
                        "dist-tags": {"latest": "1.0.0"},
                        "time": {"1.0.0": "2024-01-01T00:00:00.000Z"}
                    })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = RegistryClient::new(&format!("{}/", server.uri()));
        let cache = tempfile::tempdir().unwrap();
        let fetched = client
            .fetch_resolution_packument_after_lookup("demo", cache.path(), Default::default())
            .await
            .unwrap();
        assert_eq!(
            fetched.versions["1.0.0"].metadata().unwrap().dependencies["child"],
            "^1"
        );
        let path =
            packument_full_cache_path(cache.path(), "demo", client.config.registry_for("demo"))
                .unwrap();
        let raw = std::fs::read(resolution_index_path(&path)).unwrap();
        let index: CachedResolutionIndex = sonic_rs::from_slice(&raw).unwrap();
        let content = bytes::Bytes::from(std::fs::read(&path).unwrap());
        assert_eq!(index.source_len, content.len() as u64);
        assert_eq!(
            index.source_digest,
            blake3::hash(&content).to_hex().as_str()
        );
        assert_eq!(index.max_age_secs, Some(300));
        let indexed = index.index.into_resolution(&content).unwrap();
        assert_eq!(indexed.versions.len(), 2);
        assert!(indexed.versions["1.1.0"].is_deprecated());
        assert_eq!(indexed.time, fetched.time);
    }
}
