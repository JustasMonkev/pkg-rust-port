use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use crate::config::PackageJson;
use crate::error::PkgError;

/// Add executable bits for owner, group, and others.
///
/// This mirrors the JavaScript `plusx` helper, which ORs `0o111` into the
/// existing mode instead of replacing other permission bits.
///
/// # Example
///
/// ```
/// let path = std::env::temp_dir().join(format!("pkg-rust-plus-x-{}", std::process::id()));
/// std::fs::write(&path, b"demo").map_err(|source| pkg_rust::PkgError::Io {
///     path: path.display().to_string(),
///     source,
/// })?;
/// pkg_rust::plus_x(&path)?;
/// let _ = std::fs::remove_file(path);
/// # Ok::<(), pkg_rust::PkgError>(())
/// ```
#[cfg(unix)]
pub fn plus_x(path: impl AsRef<Path>) -> Result<(), PkgError> {
    use std::os::unix::fs::PermissionsExt;

    let path = path.as_ref();
    let metadata = fs::metadata(path).map_err(|source| PkgError::Io {
        path: path.display().to_string(),
        source,
    })?;
    let mode = metadata.permissions().mode();
    let new_mode = mode | 0o111;
    if mode == new_mode {
        return Ok(());
    }

    let mut permissions = metadata.permissions();
    permissions.set_mode(new_mode);
    fs::set_permissions(path, permissions).map_err(|source| PkgError::Io {
        path: path.display().to_string(),
        source,
    })
}

/// Add executable bits for owner, group, and others.
///
/// Non-Unix platforms do not expose POSIX executable bits through `std::fs`, so
/// this is a no-op. The JS CLI only calls `plusx` for non-Windows targets.
///
/// # Example
///
/// ```
/// let path = std::env::temp_dir().join(format!("pkg-rust-plus-x-{}", std::process::id()));
/// std::fs::write(&path, b"demo").map_err(|source| pkg_rust::PkgError::Io {
///     path: path.display().to_string(),
///     source,
/// })?;
/// pkg_rust::plus_x(&path)?;
/// let _ = std::fs::remove_file(path);
/// # Ok::<(), pkg_rust::PkgError>(())
/// ```
#[cfg(not(unix))]
pub fn plus_x(path: impl AsRef<Path>) -> Result<(), PkgError> {
    let path = path.as_ref();
    fs::metadata(path).map_err(|source| PkgError::Io {
        path: path.display().to_string(),
        source,
    })?;
    Ok(())
}

/// Per-walk memo of filesystem probes.
///
/// The dependency walker and resolver probe the same paths over and over
/// (`canonicalize`, `is_file`, `is_dir`, nearest `package.json` reads). The
/// tree does not change during one walk, so every probe result is memoized
/// here. Keys are the raw path bytes rather than `PathBuf`, because `PathBuf`
/// equality ignores trailing separators and interior `.` components, which do
/// change what the OS reports (`file.js/` is `ENOTDIR`).
#[derive(Debug, Default)]
pub(crate) struct FsCache {
    canonical: HashMap<OsString, Option<PathBuf>>,
    lstat: HashMap<OsString, Option<fs::Metadata>>,
    stat: HashMap<OsString, Option<fs::Metadata>>,
    package_json: HashMap<OsString, Result<Arc<PackageJson>, String>>,
    json_value: HashMap<OsString, Option<Rc<serde_json::Value>>>,
    esm_dir: HashMap<OsString, bool>,
    nearest_package_json: HashMap<OsString, Option<PathBuf>>,
}

impl FsCache {
    /// Memoized [`Path::canonicalize`].
    ///
    /// Plain absolute paths (no `.`/`..`/empty components, no trailing
    /// separator) resolve parent-first: `canonical(parent)/name` is the answer
    /// unless that entry is missing (error) or a symlink (resolved by the OS).
    /// Everything else defers to the OS once and is memoized.
    pub(crate) fn canonicalize(&mut self, path: &Path) -> Option<PathBuf> {
        if let Some(hit) = self.canonical.get(path.as_os_str()) {
            return hit.clone();
        }
        let resolved = self.compute_canonical(path);
        self.canonical
            .insert(path.as_os_str().to_owned(), resolved.clone());
        resolved
    }

    fn compute_canonical(&mut self, path: &Path) -> Option<PathBuf> {
        if is_plain_absolute(path) {
            let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
                return path.canonicalize().ok();
            };
            let parent = self.canonicalize(parent)?;
            return self.canonical_child(&parent, name);
        }
        let Some(segments) = absolute_segments(path) else {
            return path.canonicalize().ok();
        };
        // Resolve component by component like `realpath(3)`: `.`, `..`, and
        // empty segments (including a trailing separator) require the
        // already-resolved prefix to be a directory, and `..` steps to the
        // parent of the *resolved* prefix, so symlinks are honored.
        let mut current = PathBuf::from("/");
        for segment in segments {
            match segment {
                Segment::Name(name) => current = self.canonical_child(&current, name)?,
                Segment::Current => {
                    if !self.is_canonical_dir(&current) {
                        return None;
                    }
                }
                Segment::Parent => {
                    if !self.is_canonical_dir(&current) {
                        return None;
                    }
                    if let Some(parent) = current.parent() {
                        current = parent.to_path_buf();
                    }
                }
            }
        }
        Some(current)
    }

    /// Canonical path of `name` inside the canonical directory `parent`.
    fn canonical_child(&mut self, parent: &Path, name: &OsStr) -> Option<PathBuf> {
        let joined = parent.join(name);
        if let Some(hit) = self.canonical.get(joined.as_os_str()) {
            return hit.clone();
        }
        let resolved = match self.symlink_metadata(&joined) {
            None => None,
            Some(metadata) if metadata.file_type().is_symlink() => joined.canonicalize().ok(),
            Some(_) => Some(joined.clone()),
        };
        self.canonical
            .insert(joined.into_os_string(), resolved.clone());
        resolved
    }

    fn is_canonical_dir(&mut self, canonical: &Path) -> bool {
        self.symlink_metadata(canonical)
            .is_some_and(|metadata| metadata.is_dir())
    }

    /// Memoized [`fs::symlink_metadata`].
    pub(crate) fn symlink_metadata(&mut self, path: &Path) -> Option<fs::Metadata> {
        if let Some(hit) = self.lstat.get(path.as_os_str()) {
            return hit.clone();
        }
        let metadata = fs::symlink_metadata(path).ok();
        self.lstat
            .insert(path.as_os_str().to_owned(), metadata.clone());
        metadata
    }

    /// Memoized [`fs::metadata`] (follows symlinks).
    pub(crate) fn metadata(&mut self, path: &Path) -> Option<fs::Metadata> {
        if is_unix_absolute(path) {
            // stat(path) == lstat(realpath(path)); sharing the lstat memo
            // also short-circuits probes under missing directories.
            let real = self.canonicalize(path)?;
            return self.symlink_metadata(&real);
        }
        if let Some(hit) = self.stat.get(path.as_os_str()) {
            return hit.clone();
        }
        let metadata = fs::metadata(path).ok();
        self.stat
            .insert(path.as_os_str().to_owned(), metadata.clone());
        metadata
    }

    /// Memoized [`Path::is_file`].
    pub(crate) fn is_file(&mut self, path: &Path) -> bool {
        self.metadata(path)
            .is_some_and(|metadata| metadata.is_file())
    }

    /// Memoized [`Path::is_dir`].
    pub(crate) fn is_dir(&mut self, path: &Path) -> bool {
        self.metadata(path)
            .is_some_and(|metadata| metadata.is_dir())
    }

    /// Whether the path is a symbolic link (memoized `lstat`).
    pub(crate) fn is_symlink(&mut self, path: &Path) -> bool {
        self.symlink_metadata(path)
            .is_some_and(|metadata| metadata.file_type().is_symlink())
    }

    /// Read and parse a `package.json` as [`PackageJson`], memoized.
    ///
    /// I/O errors are returned uncached (callers either abort or ignore
    /// them); parse errors are cached as their rendered message.
    pub(crate) fn package_json(
        &mut self,
        path: &Path,
    ) -> Result<Result<Arc<PackageJson>, String>, std::io::Error> {
        if let Some(hit) = self.package_json.get(path.as_os_str()) {
            return Ok(hit.clone());
        }
        let body = fs::read_to_string(path)?;
        let parsed = PackageJson::parse(&body)
            .map(Arc::new)
            .map_err(|error| error.to_string());
        self.package_json
            .insert(path.as_os_str().to_owned(), parsed.clone());
        Ok(parsed)
    }

    /// Read and parse a JSON file as a generic value, memoized. `None` when
    /// the file cannot be read or is not valid JSON.
    pub(crate) fn json_value(&mut self, path: &Path) -> Option<Rc<serde_json::Value>> {
        if let Some(hit) = self.json_value.get(path.as_os_str()) {
            return hit.clone();
        }
        let value = fs::read_to_string(path)
            .ok()
            .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
            .map(Rc::new);
        self.json_value
            .insert(path.as_os_str().to_owned(), value.clone());
        value
    }

    /// `<dir>/package.json` for the first of `directory` and its ancestors
    /// where that is a file, memoized per directory.
    pub(crate) fn nearest_package_json(&mut self, directory: &Path) -> Option<PathBuf> {
        if let Some(hit) = self.nearest_package_json.get(directory.as_os_str()) {
            return hit.clone();
        }
        let package_json = directory.join("package.json");
        let nearest = if self.is_file(&package_json) {
            Some(package_json)
        } else {
            directory
                .parent()
                .and_then(|parent| self.nearest_package_json(parent))
        };
        self.nearest_package_json
            .insert(directory.as_os_str().to_owned(), nearest.clone());
        nearest
    }

    /// Memoized equivalent of `esm::is_esm_file`: `.mjs` is ESM, `.cjs` is
    /// not, and `.js` follows the nearest `package.json` `"type"`.
    pub(crate) fn is_esm_file(&mut self, path: &Path) -> bool {
        match path.extension().and_then(|extension| extension.to_str()) {
            Some("mjs") => true,
            Some("js") => path
                .parent()
                .is_some_and(|directory| self.directory_is_esm(directory)),
            _ => false,
        }
    }

    fn directory_is_esm(&mut self, directory: &Path) -> bool {
        if let Some(hit) = self.esm_dir.get(directory.as_os_str()) {
            return *hit;
        }
        let package_json = directory.join("package.json");
        let is_esm = if self.is_file(&package_json) {
            self.json_value(&package_json)
                .and_then(|json| {
                    json.get("type")
                        .and_then(|value| value.as_str())
                        .map(|value| value == "module")
                })
                .unwrap_or(false)
        } else {
            directory
                .parent()
                .is_some_and(|parent| self.directory_is_esm(parent))
        };
        self.esm_dir
            .insert(directory.as_os_str().to_owned(), is_esm);
        is_esm
    }
}

/// Absolute path made only of `/`-separated normal components: no `.`,
/// `..`, empty segments, or trailing separator. For these, the textual parent
/// is also the path-resolution parent.
#[cfg(unix)]
fn is_plain_absolute(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;

    let bytes = path.as_os_str().as_bytes();
    let Some(rest) = bytes.strip_prefix(b"/") else {
        return false;
    };
    !rest.is_empty()
        && rest
            .split(|byte| *byte == b'/')
            .all(|segment| !segment.is_empty() && segment != b"." && segment != b"..")
}

#[cfg(not(unix))]
fn is_plain_absolute(_path: &Path) -> bool {
    false
}

/// Whether the path starts at the filesystem root (`/`).
#[cfg(unix)]
fn is_unix_absolute(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;

    path.as_os_str().as_bytes().first() == Some(&b'/')
}

#[cfg(not(unix))]
fn is_unix_absolute(_path: &Path) -> bool {
    false
}

/// One `/`-separated segment of an absolute path, as `realpath(3)` sees it.
enum Segment<'a> {
    Name(&'a OsStr),
    /// `.` or an empty segment (repeated or trailing separator).
    Current,
    Parent,
}

/// Split an absolute path into raw segments; `None` for relative paths.
#[cfg(unix)]
fn absolute_segments(path: &Path) -> Option<Vec<Segment<'_>>> {
    use std::os::unix::ffi::OsStrExt;

    let rest = path.as_os_str().as_bytes().strip_prefix(b"/")?;
    Some(
        rest.split(|byte| *byte == b'/')
            .map(|segment| match segment {
                b"" | b"." => Segment::Current,
                b".." => Segment::Parent,
                name => Segment::Name(OsStr::from_bytes(name)),
            })
            .collect(),
    )
}

#[cfg(not(unix))]
fn absolute_segments(_path: &Path) -> Option<Vec<Segment<'_>>> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::FsCache;
    use std::path::{Path, PathBuf};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn plain_absolute_detection() {
        assert!(super::is_plain_absolute(Path::new("/a/b")));
        assert!(!super::is_plain_absolute(Path::new("/")));
        assert!(!super::is_plain_absolute(Path::new("/a/b/")));
        assert!(!super::is_plain_absolute(Path::new("/a/./b")));
        assert!(!super::is_plain_absolute(Path::new("/a/../b")));
        assert!(!super::is_plain_absolute(Path::new("/a//b")));
        assert!(!super::is_plain_absolute(Path::new("a/b")));
    }

    #[test]
    fn cached_probes_match_std() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        std::fs::create_dir_all(root.join("real/sub"))?;
        std::fs::write(root.join("real/sub/file.js"), b"x")?;
        std::fs::write(
            root.join("real/package.json"),
            br#"{"name":"demo","type":"module"}"#,
        )?;
        std::os::unix::fs::symlink(root.join("real"), root.join("link"))?;
        std::os::unix::fs::symlink(root.join("real/sub/file.js"), root.join("filelink.js"))?;
        std::os::unix::fs::symlink(root.join("missing"), root.join("dangling"))?;
        std::os::unix::fs::symlink("real/sub", root.join("rel"))?;

        let probes: Vec<PathBuf> = [
            "real",
            "real/sub/file.js",
            "real/sub/file.js/",
            "real/sub/file.js/x",
            "real/./sub",
            "real/sub/../sub/file.js",
            "link",
            "link/sub/file.js",
            "link/sub/../package.json",
            "filelink.js",
            "dangling",
            "dangling/x",
            "rel/file.js",
            "missing",
            "missing/node_modules/x",
            "real/sub/",
            "real/sub/.",
            "real//sub/file.js",
            "real/sub/../../real/package.json",
            "link/..",
            "link/../real/sub",
            "link/sub/./file.js",
            "filelink.js/..",
            "real/sub/file.js/.",
            "dangling/..",
            "rel/../package.json",
            "",
            "..",
            "../../../../../../../../..",
        ]
        .iter()
        .map(|relative| PathBuf::from(format!("{}/{relative}", root.display())))
        .collect();

        let mut cache = FsCache::default();
        // Two passes: the second is served from the memo.
        for _ in 0..2 {
            for probe in &probes {
                assert_eq!(
                    cache.canonicalize(probe),
                    probe.canonicalize().ok(),
                    "{probe:?}"
                );
                assert_eq!(cache.is_file(probe), probe.is_file(), "{probe:?}");
                assert_eq!(cache.is_dir(probe), probe.is_dir(), "{probe:?}");
                assert_eq!(cache.is_symlink(probe), probe.is_symlink(), "{probe:?}");
            }
        }
        assert!(cache.is_esm_file(&root.join("link/sub/file.js")));
        assert!(!cache.is_esm_file(&root.join("other.js")));
        assert!(cache.is_esm_file(&root.join("x.mjs")));
        assert!(!cache.is_esm_file(&root.join("real/sub/file.cjs")));
        assert_eq!(
            cache.nearest_package_json(&root.join("link/sub")),
            Some(root.join("link/package.json"))
        );
        let package = cache
            .package_json(&root.join("real/package.json"))?
            .map_err(std::io::Error::other)?;
        assert_eq!(package.name.as_deref(), Some("demo"));
        Ok(())
    }
}
