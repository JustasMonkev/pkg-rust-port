use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::error::PkgError;
use crate::fsx::plus_x;
use crate::package::{TargetBinary, TargetBinaryProvider};
use crate::target::NodeTarget;

const PKG_FETCH_VERSION: &str = "3.6.3";
const PKG_FETCH_RELEASE_BASE_URL: &str = "https://github.com/yao-pkg/pkg-fetch/releases/download";
// Node versions patched by @yao-pkg/pkg-fetch 3.6.3 (`patches/patches.json`).
// Prebuilt release binaries exist only for v14 and newer; older entries are
// reachable solely through the external `--build` source-build boundary.
const SUPPORTED_NODE_VERSIONS: &[&str] = &[
    "8.17.0", "10.24.1", "12.22.11", "14.21.3", "16.20.2", "18.20.8", "20.20.2", "22.22.3",
    "24.15.0", "26.2.0",
];

/// Kind of pkg-fetch cache artifact.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BinaryKind {
    /// Binary downloaded from the pkg-fetch GitHub release cache.
    Fetched,
    /// Binary built locally from patched Node.js source.
    Built,
}

/// Requirement emitted when a target must be supplied by a source-built
/// pkg-fetch binary.
///
/// The Rust port does not build Node.js from source. A force-build target is
/// complete only when an external pkg-fetch-compatible builder has placed the
/// expected `built-*` artifact in the cache.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SourceBuildRequirement {
    /// Target that requested a built binary.
    pub target: NodeTarget,
    /// Exact cache path the external builder must create.
    pub built_path: PathBuf,
}

impl SourceBuildRequirement {
    /// Human-readable explanation suitable for CLI/cache errors.
    #[must_use]
    pub fn message(&self) -> String {
        format!(
            "source build required for force-build target {}; run pkg-fetch's source build workflow externally and place the built binary at {}",
            self.target,
            self.built_path.display()
        )
    }
}

impl BinaryKind {
    fn prefix(self) -> &'static str {
        match self {
            Self::Fetched => "fetched",
            Self::Built => "built",
        }
    }
}

/// Cache-backed provider for pkg-fetch target binaries.
///
/// # Example
///
/// ```
/// let cache = pkg_rust::PkgFetchCache::new(std::env::temp_dir());
/// let defaults = pkg_rust::TargetDefaults::host("node18");
/// let target = pkg_rust::parse_targets("linux-x64", &defaults)
///     .map_err(|error| pkg_rust::PkgError::Fetch(error.to_string()))?
///     .targets
///     .remove(0);
/// let path = cache.binary_path(&target, pkg_rust::BinaryKind::Fetched)?;
/// assert!(path.to_string_lossy().contains("fetched-v18.20.8-linux-x64"));
/// # Ok::<(), pkg_rust::PkgError>(())
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PkgFetchCache {
    root: PathBuf,
    download_on_miss: bool,
    allow_unverified_built_cache: bool,
}

impl PkgFetchCache {
    /// Create an offline cache provider rooted at `root`.
    ///
    /// Use [`PkgFetchCache::with_downloads`] to enable GitHub release downloads
    /// when neither fetched nor built cache entries exist.
    #[must_use]
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            download_on_miss: false,
            allow_unverified_built_cache: false,
        }
    }

    /// Enable downloading fetched binaries on cache misses.
    ///
    /// # Example
    ///
    /// ```
    /// let cache = pkg_rust::PkgFetchCache::new(std::env::temp_dir()).with_downloads();
    /// let defaults = pkg_rust::TargetDefaults::host("node18");
    /// let target = pkg_rust::parse_targets("linux-x64", &defaults)
    ///     .map_err(|error| pkg_rust::PkgError::Fetch(error.to_string()))?
    ///     .targets
    ///     .remove(0);
    /// let path = cache.binary_path(&target, pkg_rust::BinaryKind::Fetched)?;
    /// assert!(path.to_string_lossy().contains("v3.6"));
    /// # Ok::<(), pkg_rust::PkgError>(())
    /// ```
    #[must_use]
    pub fn with_downloads(mut self) -> Self {
        self.download_on_miss = true;
        self
    }

    /// Allow reading unverified `built-*` cache artifacts.
    ///
    /// Built cache entries are local build products and do not have embedded
    /// pkg-fetch release hashes. They are therefore disabled by default so a
    /// poisoned reusable cache cannot silently replace the trusted base
    /// executable. Callers that deliberately manage a private build cache can
    /// opt in to the legacy behavior.
    #[must_use]
    pub fn with_unverified_built_cache(mut self) -> Self {
        self.allow_unverified_built_cache = true;
        self
    }

    /// Create a download-enabled cache provider from `$PKG_CACHE_PATH` or `~/.pkg-cache`.
    ///
    /// Set `PKG_ALLOW_UNVERIFIED_BUILT_CACHE` to a truthy value (`1`, `true`,
    /// `yes`, or `on`) to opt in to reading unverified `built-*` cache
    /// artifacts, matching [`with_unverified_built_cache`](Self::with_unverified_built_cache).
    /// This is the CLI/`PKG_CACHE_PATH` escape hatch for workflows that
    /// deliberately seed a private build cache.
    ///
    /// # Example
    ///
    /// ```
    /// let cache = pkg_rust::PkgFetchCache::default_cache();
    /// assert!(cache.is_ok() || cache.is_err());
    /// ```
    pub fn default_cache() -> Result<Self, PkgError> {
        let allow_unverified_built =
            opt_in_flag_enabled(std::env::var_os("PKG_ALLOW_UNVERIFIED_BUILT_CACHE").as_deref());
        let finalize = |cache: Self| {
            let cache = cache.with_downloads();
            if allow_unverified_built {
                cache.with_unverified_built_cache()
            } else {
                cache
            }
        };
        if let Some(path) = std::env::var_os("PKG_CACHE_PATH") {
            return Ok(finalize(Self::new(path)));
        }
        let Some(home) = std::env::var_os("HOME") else {
            return Err(PkgError::Fetch(
                "HOME is not set and PKG_CACHE_PATH was not provided".to_owned(),
            ));
        };
        Ok(finalize(Self::new(PathBuf::from(home).join(".pkg-cache"))))
    }

    /// Return the cache path for a target and cache artifact kind.
    pub fn binary_path(&self, target: &NodeTarget, kind: BinaryKind) -> Result<PathBuf, PkgError> {
        let node_version = satisfying_node_version(&target.node_range)?;
        Ok(self.cache_dir().join(format!(
            "{}-v{}-{}-{}",
            kind.prefix(),
            node_version,
            target.platform,
            target.arch
        )))
    }

    /// Return the external source-build requirement for `target`.
    ///
    /// This makes the `--build` boundary explicit: the Rust port consumes
    /// pkg-fetch-compatible built cache artifacts, but does not run the
    /// Node.js source build itself.
    pub fn source_build_requirement(
        &self,
        target: &NodeTarget,
    ) -> Result<SourceBuildRequirement, PkgError> {
        Ok(SourceBuildRequirement {
            target: target.clone(),
            built_path: self.binary_path(target, BinaryKind::Built)?,
        })
    }

    /// Download the fetched binary for `target` into the pkg-fetch cache.
    ///
    /// The downloaded file is made executable, SHA-256 verified against the
    /// embedded pkg-fetch expected hash table, then returned as bytes.
    ///
    /// # Example
    ///
    /// ```no_run
    /// let cache = pkg_rust::PkgFetchCache::default_cache()?;
    /// let defaults = pkg_rust::TargetDefaults::host("node18");
    /// let target = pkg_rust::parse_targets("linux-x64", &defaults)
    ///     .map_err(|error| pkg_rust::PkgError::Fetch(error.to_string()))?
    ///     .targets
    ///     .remove(0);
    /// let binary = cache.download_fetched(&target)?;
    /// assert!(!binary.is_empty());
    /// # Ok::<(), pkg_rust::PkgError>(())
    /// ```
    pub fn download_fetched(&self, target: &NodeTarget) -> Result<Vec<u8>, PkgError> {
        self.download_fetched_from_base_url(target, PKG_FETCH_RELEASE_BASE_URL)
    }

    fn download_fetched_from_base_url(
        &self,
        target: &NodeTarget,
        base_url: &str,
    ) -> Result<Vec<u8>, PkgError> {
        let expected = expected_hash(target)?;
        self.download_fetched_from_base_url_with_expected(target, base_url, &expected)
    }

    fn download_fetched_from_base_url_with_expected(
        &self,
        target: &NodeTarget,
        base_url: &str,
        expected_hash: &str,
    ) -> Result<Vec<u8>, PkgError> {
        let url = format!(
            "{}/{}/{}",
            base_url.trim_end_matches('/'),
            tag_from_version(PKG_FETCH_VERSION),
            remote_name(target)?
        );
        let response = reqwest::blocking::get(&url)
            .map_err(|source| PkgError::Fetch(format!("download {url} failed: {source}")))?;
        if !response.status().is_success() {
            return Err(PkgError::Fetch(format!(
                "download {url} failed with HTTP {}",
                response.status()
            )));
        }
        let bytes = response
            .bytes()
            .map_err(|source| PkgError::Fetch(format!("download {url} body failed: {source}")))?;
        self.store_fetched_bytes_with_expected(target, bytes.as_ref(), expected_hash)
    }

    fn store_fetched_bytes_with_expected(
        &self,
        target: &NodeTarget,
        bytes: &[u8],
        expected_hash: &str,
    ) -> Result<Vec<u8>, PkgError> {
        let fetched = self.binary_path(target, BinaryKind::Fetched)?;
        let parent = fetched.parent().ok_or_else(|| {
            PkgError::Fetch(format!("cache path has no parent: {}", fetched.display()))
        })?;
        fs::create_dir_all(parent).map_err(|source| PkgError::Io {
            path: parent.display().to_string(),
            source,
        })?;
        let actual_hash = sha256_hex(bytes);
        if actual_hash != expected_hash {
            return Err(PkgError::Fetch(format!(
                "downloaded binary hash does not match for {}",
                remote_name(target)?
            )));
        }
        let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|source| PkgError::Io {
            path: parent.display().to_string(),
            source,
        })?;
        temp.write_all(bytes).map_err(|source| PkgError::Io {
            path: temp.path().display().to_string(),
            source,
        })?;
        plus_x(temp.path())?;
        temp.persist(&fetched).map_err(|error| PkgError::Io {
            path: fetched.display().to_string(),
            source: error.error,
        })?;
        Ok(bytes.to_vec())
    }

    fn cache_dir(&self) -> PathBuf {
        self.root.join(tag_from_version(PKG_FETCH_VERSION))
    }
}

impl TargetBinaryProvider for PkgFetchCache {
    fn binary_for(&self, target: &NodeTarget) -> Result<Vec<u8>, PkgError> {
        self.binary_artifact_for(target)
            .map(|binary| binary.bytes().to_vec())
    }

    fn binary_artifact_for(&self, target: &NodeTarget) -> Result<TargetBinary, PkgError> {
        let built = self.binary_path(target, BinaryKind::Built)?;
        if target.force_build {
            let requirement = self.source_build_requirement(target)?;
            if requirement.built_path.is_file() {
                return self.read_built_artifact(target, requirement.built_path);
            }
            return Err(PkgError::Fetch(requirement.message()));
        }

        let fetched = self.binary_path(target, BinaryKind::Fetched)?;
        if fetched.is_file() {
            let (bytes, actual_hash) = read_binary_with_sha256(&fetched)?;
            if actual_hash == expected_hash(target)? {
                return Ok(TargetBinary::from_bytes(bytes).with_path(fetched));
            }
            fs::remove_file(&fetched).map_err(|source| PkgError::Io {
                path: fetched.display().to_string(),
                source,
            })?;
        }

        if self.download_on_miss {
            let fetched = self.binary_path(target, BinaryKind::Fetched)?;
            match self.download_fetched(target) {
                Ok(bytes) => {
                    return Ok(TargetBinary::from_bytes(bytes).with_path(fetched));
                }
                Err(download_error) => {
                    // A verified download is preferred, but when it is
                    // unavailable — e.g. targets absent from the embedded SHA
                    // table or offline environments — an explicitly trusted
                    // built cache artifact may still satisfy the request.
                    if self.allow_unverified_built_cache && built.is_file() {
                        return self.read_built_artifact(target, built);
                    }
                    return Err(download_error);
                }
            }
        }

        if built.is_file() {
            return self.read_built_artifact(target, built);
        }

        // DECISION: explicit `new` caches stay offline so tests and callers can
        // opt out of network access; `default_cache` enables downloads for CLI use.
        Err(PkgError::Fetch(format!(
            "no cached binary for target {target}; expected {} or {}",
            fetched.display(),
            built.display()
        )))
    }
}

/// Provider wrapper that serves a base binary a second time from memory.
///
/// With bytecode enabled, the CLI requests the host target's base binary twice
/// per output: once as the output base and once as the bytecode fabricator.
/// Without this wrapper the ~75 MB file is re-read and re-hashed for the second
/// request. Targets listed in `reuse` keep one copy of their first result,
/// which the next request for the same target takes (and removes); every other
/// request goes straight to the inner provider. The stashed copy is the very
/// artifact the inner provider already verified, so verification guarantees
/// are unchanged.
pub(crate) struct ReusingBinaryProvider<'a, P> {
    inner: &'a P,
    reuse: Vec<NodeTarget>,
    stash: std::sync::Mutex<Vec<(NodeTarget, TargetBinary)>>,
}

impl<'a, P: TargetBinaryProvider> ReusingBinaryProvider<'a, P> {
    /// Wrap `inner`, stashing the first artifact fetched for each target in
    /// `reuse` so one later request for that target is served from memory.
    pub(crate) fn new(inner: &'a P, reuse: Vec<NodeTarget>) -> Self {
        Self {
            inner,
            reuse,
            stash: std::sync::Mutex::new(Vec::new()),
        }
    }
}

impl<P: TargetBinaryProvider> TargetBinaryProvider for ReusingBinaryProvider<'_, P> {
    fn binary_for(&self, target: &NodeTarget) -> Result<Vec<u8>, PkgError> {
        self.binary_artifact_for(target)
            .map(|binary| binary.bytes().to_vec())
    }

    fn binary_artifact_for(&self, target: &NodeTarget) -> Result<TargetBinary, PkgError> {
        if !self.reuse.contains(target) {
            return self.inner.binary_artifact_for(target);
        }
        if let Ok(mut stash) = self.stash.lock()
            && let Some(index) = stash.iter().position(|(stashed, _)| stashed == target)
        {
            return Ok(stash.swap_remove(index).1);
        }
        let binary = self.inner.binary_artifact_for(target)?;
        if let Ok(mut stash) = self.stash.lock() {
            stash.push((target.clone(), binary.clone()));
        }
        Ok(binary)
    }
}

impl PkgFetchCache {
    fn read_built_artifact(
        &self,
        target: &NodeTarget,
        path: PathBuf,
    ) -> Result<TargetBinary, PkgError> {
        if !self.allow_unverified_built_cache {
            return Err(PkgError::Fetch(format!(
                "refusing unverified built binary for target {target}; {} has no embedded pkg-fetch hash",
                path.display()
            )));
        }
        read_binary(&path).map(|bytes| TargetBinary::from_bytes(bytes).with_path(path))
    }
}

fn read_binary(path: &Path) -> Result<Vec<u8>, PkgError> {
    fs::read(path).map_err(|source| PkgError::Io {
        path: path.display().to_string(),
        source,
    })
}

/// Chunk size for overlapped read + hash of cached base binaries.
const READ_HASH_CHUNK: usize = 1 << 20;

/// Read `path` fully and return its bytes together with their SHA-256 hex
/// digest.
///
/// Base binaries are ~75 MB, so reading them and then hashing them serially
/// costs two full passes. Instead the file is read in chunks into one
/// preallocated buffer while a scoped helper thread hashes each chunk as soon
/// as it is filled, overlapping disk/page-cache copies with SHA-256. The digest
/// always covers exactly the returned bytes, so verification strength is
/// unchanged.
fn read_binary_with_sha256(path: &Path) -> Result<(Vec<u8>, String), PkgError> {
    let io_error = |source| PkgError::Io {
        path: path.display().to_string(),
        source,
    };
    let mut file = fs::File::open(path).map_err(io_error)?;
    let expected_len = file
        .metadata()
        .ok()
        .and_then(|metadata| usize::try_from(metadata.len()).ok())
        .unwrap_or(0);
    let mut bytes = vec![0_u8; expected_len];
    let (filled, mut hasher) = std::thread::scope(|scope| {
        let (sender, receiver) = std::sync::mpsc::channel::<&[u8]>();
        let hasher = scope.spawn(move || {
            let mut hasher = Sha256::new();
            for chunk in receiver {
                hasher.update(chunk);
            }
            hasher
        });
        let read_result = read_chunks_into(&mut file, &mut bytes, |chunk| {
            // A send only fails if the hasher thread is gone, which is
            // detected when joining it below.
            let _ignored = sender.send(chunk);
        });
        drop(sender);
        let hasher = hasher.join();
        match (read_result, hasher) {
            (Ok(filled), Ok(hasher)) => Ok((filled, hasher)),
            (Err(source), _) => Err(io_error(source)),
            (Ok(_), Err(_panic)) => Err(PkgError::Fetch(format!(
                "hashing {} failed: hasher thread panicked",
                path.display()
            ))),
        }
    })?;
    bytes.truncate(filled);
    if filled == expected_len {
        // The file may have grown since its metadata was read; pick up any
        // trailing bytes so the result matches a plain `fs::read`.
        let mut tail = Vec::new();
        file.read_to_end(&mut tail).map_err(io_error)?;
        hasher.update(&tail);
        bytes.extend_from_slice(&tail);
    }
    Ok((bytes, hex_digest(&hasher.finalize())))
}

/// Fill `buffer` from `reader` chunk by chunk, handing each completed chunk to
/// `on_chunk`. Returns the number of bytes read; fewer than `buffer.len()`
/// means EOF was reached early.
fn read_chunks_into<'buf>(
    reader: &mut impl Read,
    buffer: &'buf mut [u8],
    mut on_chunk: impl FnMut(&'buf [u8]),
) -> std::io::Result<usize> {
    let mut filled = 0;
    for chunk in buffer.chunks_mut(READ_HASH_CHUNK) {
        let mut chunk_filled = 0;
        while chunk_filled < chunk.len() {
            match reader.read(&mut chunk[chunk_filled..]) {
                Ok(0) => break,
                Ok(read) => chunk_filled += read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
        filled += chunk_filled;
        let complete = chunk_filled == chunk.len();
        let chunk: &'buf [u8] = chunk;
        on_chunk(&chunk[..chunk_filled]);
        if !complete {
            break;
        }
    }
    Ok(filled)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex_digest(&Sha256::digest(bytes))
}

fn hex_digest(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn expected_hash(target: &NodeTarget) -> Result<String, PkgError> {
    let node_version = satisfying_node_version(&target.node_range)?;
    let key = format!("node-v{}-{}-{}", node_version, target.platform, target.arch);
    let hashes: BTreeMap<String, String> =
        serde_json::from_str(include_str!("fetch_expected_shas.json")).map_err(|source| {
            PkgError::Fetch(format!(
                "invalid embedded pkg-fetch expected hashes: {source}"
            ))
        })?;
    hashes.get(&key).cloned().ok_or_else(|| {
        PkgError::Fetch(format!(
            "no expected hash is configured for target artifact {key}"
        ))
    })
}

fn remote_name(target: &NodeTarget) -> Result<String, PkgError> {
    let node_version = satisfying_node_version(&target.node_range)?;
    Ok(format!(
        "node-v{}-{}-{}",
        node_version, target.platform, target.arch
    ))
}

/// Interpret an environment-style opt-in flag.
///
/// Returns `true` for `1`, `true`, `yes`, or `on` (case-insensitive, trimmed);
/// `false` for anything else, including unset values.
fn opt_in_flag_enabled(value: Option<&OsStr>) -> bool {
    let Some(value) = value.and_then(OsStr::to_str) else {
        return false;
    };
    matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn tag_from_version(version: &str) -> String {
    let mut parts = version.split('.');
    let major = parts.next().filter(|part| !part.is_empty()).unwrap_or("0");
    let minor = parts.next().filter(|part| !part.is_empty()).unwrap_or("0");
    format!("v{major}.{minor}")
}

pub(crate) fn satisfying_node_version(node_range: &str) -> Result<&'static str, PkgError> {
    if node_range == "latest" {
        return SUPPORTED_NODE_VERSIONS
            .last()
            .copied()
            .ok_or_else(|| PkgError::Fetch("no supported Node versions configured".to_owned()));
    }

    let Some(major) = node_range.strip_prefix("node") else {
        return Err(PkgError::Fetch(format!(
            "node range must start with 'node': {node_range}"
        )));
    };
    SUPPORTED_NODE_VERSIONS
        .iter()
        .rev()
        .copied()
        .find(|version| version.split('.').next() == Some(major))
        .ok_or_else(|| {
            PkgError::Fetch(format!(
                "no available Node version satisfies '{node_range}'"
            ))
        })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::target::{TargetDefaults, parse_targets};

    #[test]
    fn opt_in_flag_recognizes_truthy_values() {
        for value in ["1", "true", "TRUE", " yes ", "On"] {
            assert!(
                opt_in_flag_enabled(Some(OsStr::new(value))),
                "expected {value:?} to enable opt-in"
            );
        }
        for value in ["0", "false", "no", "off", "", "maybe"] {
            assert!(
                !opt_in_flag_enabled(Some(OsStr::new(value))),
                "expected {value:?} to leave opt-in disabled"
            );
        }
        assert!(!opt_in_flag_enabled(None));
    }

    #[test]
    fn stores_fetched_binary_and_verifies_hash() -> Result<(), Box<dyn std::error::Error>> {
        let body = b"downloaded binary";
        let cache = PkgFetchCache::new(temp_root("download-ok"));
        let target = target()?;
        let expected = sha256_hex(body);

        let binary = cache.store_fetched_bytes_with_expected(&target, body, &expected)?;

        assert_eq!(binary, body);
        assert!(cache.binary_path(&target, BinaryKind::Fetched)?.is_file());
        fs::remove_dir_all(cache.root)?;
        Ok(())
    }

    #[test]
    fn removes_stored_download_when_hash_mismatches() -> Result<(), Box<dyn std::error::Error>> {
        let cache = PkgFetchCache::new(temp_root("download-bad"));
        let target = target()?;
        let fetched = cache.binary_path(&target, BinaryKind::Fetched)?;

        let error = cache
            .store_fetched_bytes_with_expected(&target, b"bad binary", "not-the-hash")
            .err();

        assert!(
            matches!(error, Some(PkgError::Fetch(message)) if message.contains("hash does not match"))
        );
        assert!(!fetched.exists());
        fs::remove_dir_all(cache.root)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn download_does_not_follow_preexisting_temporary_symlink()
    -> Result<(), Box<dyn std::error::Error>> {
        let cache = PkgFetchCache::new(temp_root("download-symlink"));
        let _ = fs::remove_dir_all(&cache.root);
        fs::create_dir_all(cache.cache_dir())?;
        let target = target()?;
        let fetched = cache.binary_path(&target, BinaryKind::Fetched)?;
        let victim = cache.root.join("victim");
        fs::write(&victim, b"keep")?;
        std::os::unix::fs::symlink(&victim, format!("{}.downloading", fetched.display()))?;

        let body = b"verified download";
        assert_eq!(
            cache.store_fetched_bytes_with_expected(&target, body, &sha256_hex(body))?,
            body
        );
        assert_eq!(fs::read(&victim)?, b"keep");
        assert_eq!(fs::read(&fetched)?, body);
        fs::remove_dir_all(cache.root)?;
        Ok(())
    }

    #[test]
    fn concurrent_downloads_preserve_verified_cache_and_clean_temporary_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let cache = PkgFetchCache::new(temp_root("download-concurrent"));
        let target = target()?;
        let body = vec![42; 128 * 1024];
        let expected = sha256_hex(&body);
        let barrier = std::sync::Barrier::new(8);
        std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        cache.store_fetched_bytes_with_expected(&target, &body, &expected)
                    })
                })
                .collect();
            for worker in workers {
                assert_eq!(
                    worker.join().map_err(|_| "download worker panicked")??,
                    body
                );
            }
            Ok::<(), Box<dyn std::error::Error>>(())
        })?;
        let fetched = cache.binary_path(&target, BinaryKind::Fetched)?;
        assert!(
            cache
                .store_fetched_bytes_with_expected(&target, b"bad", &expected)
                .is_err()
        );
        assert_eq!(fs::read(&fetched)?, body);
        assert_eq!(fs::read_dir(cache.cache_dir())?.count(), 1);
        fs::remove_dir_all(cache.root)?;
        Ok(())
    }

    #[test]
    fn overlapped_read_and_hash_matches_plain_read() -> Result<(), Box<dyn std::error::Error>> {
        let root = temp_root("read-hash");
        fs::create_dir_all(&root)?;
        for len in [
            0,
            1,
            READ_HASH_CHUNK - 1,
            READ_HASH_CHUNK,
            2 * READ_HASH_CHUNK + 17,
        ] {
            let body = (0..len)
                .map(|index| (index % 251) as u8)
                .collect::<Vec<_>>();
            let path = root.join(format!("binary-{len}"));
            fs::write(&path, &body)?;
            let (bytes, hash) = read_binary_with_sha256(&path)?;
            assert_eq!(bytes, body, "bytes for length {len}");
            assert_eq!(hash, sha256_hex(&body), "hash for length {len}");
        }
        assert!(matches!(
            read_binary_with_sha256(&root.join("missing")),
            Err(PkgError::Io { .. })
        ));
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn chunked_read_handles_short_reads_and_early_eof() -> Result<(), Box<dyn std::error::Error>> {
        // Yields at most 7 bytes per read, then EOF before the buffer is full.
        struct Trickle<'a>(&'a [u8]);
        impl Read for Trickle<'_> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let len = buf.len().min(7).min(self.0.len());
                let (head, tail) = self.0.split_at(len);
                buf[..len].copy_from_slice(head);
                self.0 = tail;
                Ok(len)
            }
        }
        let source = (0..READ_HASH_CHUNK + 100)
            .map(|index| (index % 13) as u8)
            .collect::<Vec<_>>();
        let mut buffer = vec![0_u8; 2 * READ_HASH_CHUNK];
        let mut seen = Vec::new();
        let filled = read_chunks_into(&mut Trickle(&source), &mut buffer, |chunk| {
            seen.extend_from_slice(chunk);
        })?;
        assert_eq!(filled, source.len());
        assert_eq!(seen, source);
        assert_eq!(&buffer[..filled], source.as_slice());
        Ok(())
    }

    #[test]
    fn reusing_provider_serves_listed_target_once_from_memory()
    -> Result<(), Box<dyn std::error::Error>> {
        struct Counting(std::sync::atomic::AtomicUsize);
        impl TargetBinaryProvider for Counting {
            fn binary_for(&self, _target: &NodeTarget) -> Result<Vec<u8>, PkgError> {
                let call = self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Ok(vec![u8::try_from(call).unwrap_or(u8::MAX)])
            }
        }
        let inner = Counting(std::sync::atomic::AtomicUsize::new(0));
        let reused = target()?;
        let mut other = reused.clone();
        other.force_build = true;
        let provider = ReusingBinaryProvider::new(&inner, vec![reused.clone()]);

        // First request fetches and stashes; the second is served from memory.
        assert_eq!(provider.binary_artifact_for(&reused)?.bytes(), &[0]);
        assert_eq!(provider.binary_artifact_for(&reused)?.bytes(), &[0]);
        // The stash is consumed: a third request fetches afresh.
        assert_eq!(provider.binary_artifact_for(&reused)?.bytes(), &[1]);
        // Unlisted targets always go to the inner provider.
        assert_eq!(provider.binary_artifact_for(&other)?.bytes(), &[2]);
        assert_eq!(provider.binary_for(&other)?, vec![3]);
        Ok(())
    }

    fn target() -> Result<NodeTarget, PkgError> {
        let defaults = TargetDefaults::host("node18");
        parse_targets("linux-x64", &defaults)
            .map_err(|error| PkgError::Fetch(error.to_string()))
            .map(|mut parsed| parsed.targets.remove(0))
    }

    fn temp_root(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!("pkg-rust-fetch-{label}-{}", std::process::id()))
    }
}
