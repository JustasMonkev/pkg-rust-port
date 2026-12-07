use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::common::{PathStyle, retrieve_denominator, substitute_denominator};
use crate::walk::{FileRecord, FileStat, WalkOutput};

/// Symbolic link map keyed by link path and valued by real path.
pub type SymlinkMap = BTreeMap<PathBuf, PathBuf>;

/// Records after host path prefixes have been replaced with snapshot-relative paths.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RefinedOutput {
    /// Refined file records keyed by snapshot-relative path text.
    pub records: BTreeMap<String, FileRecord>,
    /// Refined entrypoint path.
    pub entrypoint: String,
    /// Refined symlink map.
    pub symlinks: BTreeMap<String, String>,
}

/// Refine walker records into the path shape consumed by packing.
///
/// # Example
///
/// ```
/// let package = pkg_rust::PackageJson::parse("{}")
///     .map_err(|error| pkg_rust::PkgError::Resolve(error.to_string()))?;
/// let marker = pkg_rust::Marker::new(package);
/// let entrypoint = "test/test-50-require-resolve/test-z-require-code-1.js";
/// let output = pkg_rust::walk(marker, entrypoint, None, pkg_rust::WalkerParams::new())?;
/// let refined = pkg_rust::refine(output, entrypoint, pkg_rust::SymlinkMap::new(), pkg_rust::PathStyle::Posix);
/// assert_eq!(refined.entrypoint, "/test-z-require-code-1.js");
/// # Ok::<(), pkg_rust::PkgError>(())
/// ```
#[must_use]
pub fn refine(
    output: WalkOutput,
    entrypoint: impl AsRef<Path>,
    symlinks: SymlinkMap,
    style: PathStyle,
) -> RefinedOutput {
    let WalkOutput { mut records, .. } = output;
    purge_top_directories(&mut records);
    let entrypoint = canonicalize_or_self(entrypoint.as_ref());

    let files: Vec<String> = records.keys().map(|path| path_to_string(path)).collect();
    let file_refs: Vec<&str> = files.iter().map(String::as_str).collect();
    let denominator = retrieve_denominator(&file_refs, style);

    let mut records = records
        .into_iter()
        .map(|(file, record)| {
            (
                make_snap(&path_to_string(&file), denominator, style),
                record,
            )
        })
        .collect();
    ensure_parent_directory_records(&mut records, style);
    sort_directory_children_like_pkg(&mut records);
    let symlinks = symlinks
        .into_iter()
        .map(|(link, real)| {
            let link = canonicalize_link_path(&link);
            let real = canonicalize_or_self(&real);
            (
                make_snap(&path_to_string(&link), denominator, style),
                make_snap(&path_to_string(&real), denominator, style),
            )
        })
        .collect();

    RefinedOutput {
        records,
        entrypoint: make_snap(&path_to_string(&entrypoint), denominator, style),
        symlinks,
    }
}

fn ensure_snapshot_base_records(
    records: &mut BTreeMap<String, FileRecord>,
    entrypoint: &Path,
    snapshot_base: &Path,
    style: PathStyle,
) {
    let root = match style {
        PathStyle::Posix => "/",
        PathStyle::Windows => {
            // The current package-directory runtime parity smoke is POSIX-only.
            // Windows keeps the natural refined records until that fixture is
            // ported with platform-specific expectations.
            return;
        }
    };

    let Ok(relative) = entrypoint.strip_prefix(snapshot_base) else {
        return;
    };
    let components: Vec<String> = relative
        .components()
        .filter_map(|component| component.as_os_str().to_str().map(ToOwned::to_owned))
        .collect();

    if components.len() < 2 {
        return;
    }

    let mut host_dir = snapshot_base.to_path_buf();
    let mut snapshot_dir = root.to_owned();
    for child in components.iter().take(components.len() - 1) {
        ensure_directory_record(records, &snapshot_dir, host_dir.clone(), child.clone());
        host_dir.push(child);
        if snapshot_dir == root {
            snapshot_dir.push_str(child);
        } else {
            snapshot_dir.push('/');
            snapshot_dir.push_str(child);
        }
    }
}

fn ensure_directory_record(
    records: &mut BTreeMap<String, FileRecord>,
    key: &str,
    file: PathBuf,
    child: String,
) {
    if let Some(record) = records.get_mut(key) {
        if !record.children.iter().any(|existing| existing == &child) {
            record.children.push(child);
        }
        record.links = true;
        record.stat = true;
        return;
    }

    records.insert(key.to_owned(), synthetic_directory_record(file, child));
}

fn ensure_parent_directory_records(records: &mut BTreeMap<String, FileRecord>, style: PathStyle) {
    let PathStyle::Posix = style else {
        // The current runtime fixtures that require synthetic parent chains are
        // POSIX-only. Keep Windows unchanged until platform-specific parity
        // expectations are ported.
        return;
    };

    let keys = records.keys().cloned().collect::<Vec<_>>();
    // Directories already linked into their parent. Once a directory is in
    // this set, every ancestor above it is linked too, so each key's chain is
    // walked bottom-up only until it reaches a linked directory. Re-running `ensure_directory_record` for a linked pair
    // is a no-op, and children are sorted afterwards, so call order is moot.
    let mut linked: HashSet<String> = HashSet::new();
    for key in keys {
        if key == "/" {
            continue;
        }
        let parts = key
            .trim_start_matches('/')
            .split('/')
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>();
        if parts.len() < 2 {
            continue;
        }

        for depth in (1..parts.len()).rev() {
            let directory = format!("/{}", parts[..depth].join("/"));
            if !linked.insert(directory) {
                break;
            }
            let parent = format!("/{}", parts[..depth - 1].join("/"));
            ensure_directory_record(
                records,
                &parent,
                PathBuf::from(&parent),
                parts[depth - 1].to_owned(),
            );
        }
    }
}

fn synthetic_directory_record(file: PathBuf, child: String) -> FileRecord {
    FileRecord {
        file: file.clone(),
        blob: false,
        content: false,
        links: true,
        stat: true,
        body: None,
        was_transformed: false,
        children: vec![child],
        metadata: Some(directory_stat(&file)),
    }
}

fn directory_stat(file: &Path) -> FileStat {
    match fs::metadata(file) {
        Ok(metadata) => FileStat {
            is_file: false,
            is_directory: true,
            is_socket: false,
            is_symbolic_link: false,
            size: metadata.len(),
            mode: file_mode(&metadata),
        },
        Err(_error) => FileStat {
            is_file: false,
            is_directory: true,
            is_socket: false,
            is_symbolic_link: false,
            size: 0,
            mode: default_directory_mode(),
        },
    }
}

/// Refine walker records using the symlink map collected by the walker.
///
/// # Example
///
/// ```
/// let package = pkg_rust::PackageJson::parse("{}")
///     .map_err(|error| pkg_rust::PkgError::Resolve(error.to_string()))?;
/// let marker = pkg_rust::Marker::new(package);
/// let entrypoint = "test/test-50-require-resolve/test-z-require-code-1.js";
/// let output = pkg_rust::walk(marker, entrypoint, None, pkg_rust::WalkerParams::new())?;
/// let refined = pkg_rust::refine_walked(output, entrypoint, pkg_rust::PathStyle::Posix);
/// assert_eq!(refined.entrypoint, "/test-z-require-code-1.js");
/// # Ok::<(), pkg_rust::PkgError>(())
/// ```
#[must_use]
pub fn refine_walked(
    output: WalkOutput,
    entrypoint: impl AsRef<Path>,
    style: PathStyle,
) -> RefinedOutput {
    let symlinks = output.symlinks.clone();
    refine(output, entrypoint, symlinks, style)
}

pub(crate) fn refine_walked_with_snapshot_base(
    output: WalkOutput,
    entrypoint: impl AsRef<Path>,
    snapshot_base: impl AsRef<Path>,
    style: PathStyle,
) -> RefinedOutput {
    let symlinks = output.symlinks.clone();
    refine_with_snapshot_base(output, entrypoint, symlinks, snapshot_base, style)
}

fn refine_with_snapshot_base(
    output: WalkOutput,
    entrypoint: impl AsRef<Path>,
    symlinks: SymlinkMap,
    snapshot_base: impl AsRef<Path>,
    style: PathStyle,
) -> RefinedOutput {
    let WalkOutput {
        mut records,
        warnings,
        ..
    } = output;
    purge_top_directories(&mut records);
    let entrypoint = canonicalize_or_self(entrypoint.as_ref());
    let snapshot_base = canonicalize_or_self(snapshot_base.as_ref());
    let mut canonical = CanonicalCache::default();
    if records
        .keys()
        .any(|file| !inside_root(&snapshot_base, file, &mut canonical))
    {
        // DECISION: A forced snapshot base is only valid while every walked
        // record stays under it. Some file-entry fixtures resolve dependencies
        // through sibling node_modules directories, so fall back to the JS-style
        // common denominator instead of slicing those paths into invalid keys.
        return refine(
            WalkOutput {
                records,
                symlinks: BTreeMap::new(),
                task_log: Vec::new(),
                warnings,
            },
            entrypoint,
            symlinks,
            style,
        );
    }
    let denominator = path_to_string(&snapshot_base).len();

    let mut records: BTreeMap<String, FileRecord> = records
        .into_iter()
        .map(|(file, record)| {
            (
                make_snap(&path_to_string(&file), denominator, style),
                record,
            )
        })
        .collect();
    ensure_parent_directory_records(&mut records, style);
    ensure_snapshot_base_records(&mut records, &entrypoint, &snapshot_base, style);
    sort_directory_children_like_pkg(&mut records);
    let symlinks = symlinks
        .into_iter()
        .map(|(link, real)| {
            let link = canonicalize_link_path(&link);
            let real = canonicalize_or_self(&real);
            (
                make_snap(&path_to_string(&link), denominator, style),
                make_snap(&path_to_string(&real), denominator, style),
            )
        })
        .collect();

    RefinedOutput {
        records,
        entrypoint: make_snap(&path_to_string(&entrypoint), denominator, style),
        symlinks,
    }
}

fn sort_directory_children_like_pkg(records: &mut BTreeMap<String, FileRecord>) {
    // Directory-ness only depends on `metadata`/`links`, which this pass never
    // changes, so collect it once instead of cloning every record (file bodies
    // included) just to look children up while sorting.
    let directories: HashSet<String> = records
        .iter()
        .filter(|(_path, record)| is_directory_record(record))
        .map(|(path, _record)| path.clone())
        .collect();
    let mut child_path = String::new();
    for (directory, record) in records {
        if !record.links {
            continue;
        }
        // Decorate each child once instead of re-deriving its key on every
        // comparison. `(is_dir, name)` orders exactly like the pkg comparator:
        // files before directories, then by name.
        let mut keyed: Vec<(bool, String)> = std::mem::take(&mut record.children)
            .into_iter()
            .map(|child| {
                child_path.clear();
                child_path.push_str(directory);
                if directory != "/" {
                    child_path.push('/');
                }
                child_path.push_str(&child);
                let is_dir = directories.contains(child_path.as_str()) || !child.contains('.');
                (is_dir, child)
            })
            .collect();
        keyed.sort();
        record.children = keyed.into_iter().map(|(_is_dir, child)| child).collect();
        record.children.dedup();
    }
}

fn is_directory_record(record: &FileRecord) -> bool {
    record
        .metadata
        .as_ref()
        .is_some_and(|stat| stat.is_directory)
        || record.links
}

fn purge_top_directories(records: &mut BTreeMap<PathBuf, FileRecord>) {
    while let Some(file) = records
        .iter()
        .find_map(|(file, record)| should_purge(file, record, records).then(|| file.clone()))
    {
        records.remove(&file);
    }
}

fn should_purge(file: &Path, record: &FileRecord, records: &BTreeMap<PathBuf, FileRecord>) -> bool {
    if !record.links || record.children.len() != 1 || has_parent(file, records) {
        return false;
    }

    let file2 = file.join(&record.children[0]);
    let Some(record2) = records.get(&file2) else {
        return false;
    };
    if !record2.links || record2.children.len() != 1 {
        return false;
    }

    let file3 = file2.join(&record2.children[0]);
    records.get(&file3).is_some_and(|record3| record3.links)
}

fn has_parent(file: &Path, records: &BTreeMap<PathBuf, FileRecord>) -> bool {
    let Some(parent) = file.parent() else {
        return false;
    };
    parent != file && records.contains_key(parent)
}

fn make_snap(file: &str, denominator: usize, style: PathStyle) -> String {
    let mut snap = substitute_denominator(file, denominator, style);
    match style {
        PathStyle::Posix => {
            if snap.is_empty() {
                snap = "/".to_owned();
            }
        }
        PathStyle::Windows => {
            if snap.get(1..) == Some(":") {
                snap.push('\\');
            }
        }
    }
    snap
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn canonicalize_or_self(path: &Path) -> PathBuf {
    path.canonicalize()
        .unwrap_or_else(|_error| path.to_path_buf())
}

fn inside_root(root: &Path, path: &Path, canonical: &mut CanonicalCache) -> bool {
    let path = canonical.canonicalize_or_self(path);
    path == root || path.starts_with(root)
}

/// Memoized `canonicalize` for the per-record snapshot-base check.
///
/// Walker records share long directory prefixes, and `fs::canonicalize`
/// re-resolves every component of every path (one `readlink` per component).
/// Parent directories are resolved once and cached. When a path's final
/// component is not a symlink, `realpath(parent/name)` is exactly
/// `realpath(parent)/name`, so each record costs a single `lstat`.
#[derive(Default)]
struct CanonicalCache {
    directories: HashMap<PathBuf, Option<PathBuf>>,
}

impl CanonicalCache {
    fn canonicalize_or_self(&mut self, path: &Path) -> PathBuf {
        self.canonicalize(path)
            .unwrap_or_else(|| path.to_path_buf())
    }

    fn canonicalize(&mut self, path: &Path) -> Option<PathBuf> {
        let (Some(parent), Some(Component::Normal(name))) =
            (path.parent(), path.components().next_back())
        else {
            return path.canonicalize().ok();
        };
        // Only take the fast path when `path` is literally `parent/name`
        // (no trailing `/.`, trailing separator or doubled separators that
        // `components()` would silently normalize away).
        if parent.as_os_str().is_empty() || parent.join(name).as_os_str() != path.as_os_str() {
            return path.canonicalize().ok();
        }
        let metadata = fs::symlink_metadata(path).ok()?;
        if metadata.file_type().is_symlink() {
            return path.canonicalize().ok();
        }
        self.canonical_directory(parent)
            .map(|parent| parent.join(name))
    }

    fn canonical_directory(&mut self, directory: &Path) -> Option<PathBuf> {
        if let Some(cached) = self.directories.get(directory) {
            return cached.clone();
        }
        let resolved = directory.canonicalize().ok();
        self.directories
            .insert(directory.to_path_buf(), resolved.clone());
        resolved
    }
}

fn canonicalize_link_path(path: &Path) -> PathBuf {
    let Some(parent) = path.parent() else {
        return path.to_path_buf();
    };
    let Some(name) = path.file_name() else {
        return path.to_path_buf();
    };

    parent
        .canonicalize()
        .map(|parent| parent.join(name))
        .unwrap_or_else(|_error| path.to_path_buf())
}

#[cfg(unix)]
fn file_mode(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt;

    metadata.mode()
}

#[cfg(not(unix))]
fn file_mode(_metadata: &fs::Metadata) -> u32 {
    default_directory_mode()
}

#[cfg(unix)]
fn default_directory_mode() -> u32 {
    0o40755
}

#[cfg(not(unix))]
fn default_directory_mode() -> u32 {
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purge_top_directories_keeps_top_directory_with_multiple_children() {
        let mut records = BTreeMap::new();
        records.insert(
            PathBuf::from("/project"),
            directory_record("/project", ["app", "docs"]),
        );
        records.insert(
            PathBuf::from("/project/app"),
            directory_record("/project/app", ["src"]),
        );
        records.insert(
            PathBuf::from("/project/app/src"),
            directory_record("/project/app/src", ["index.js"]),
        );
        records.insert(
            PathBuf::from("/project/app/src/index.js"),
            file_record("/project/app/src/index.js"),
        );
        records.insert(PathBuf::from("/project/docs"), file_record("/project/docs"));

        purge_top_directories(&mut records);

        assert!(records.contains_key(Path::new("/project")));
    }

    #[test]
    fn purge_top_directories_keeps_matching_chain_when_it_has_a_parent() {
        let mut records = BTreeMap::new();
        records.insert(
            PathBuf::from("/project"),
            directory_record("/project", ["app", "docs"]),
        );
        records.insert(
            PathBuf::from("/project/app"),
            directory_record("/project/app", ["src"]),
        );
        records.insert(
            PathBuf::from("/project/app/src"),
            directory_record("/project/app/src", ["lib"]),
        );
        records.insert(
            PathBuf::from("/project/app/src/lib"),
            directory_record("/project/app/src/lib", ["index.js"]),
        );
        records.insert(PathBuf::from("/project/docs"), file_record("/project/docs"));

        purge_top_directories(&mut records);

        assert!(records.contains_key(Path::new("/project/app")));
    }

    #[test]
    fn purge_top_directories_keeps_chain_with_non_linked_grandchild() {
        let mut records = BTreeMap::new();
        records.insert(
            PathBuf::from("/project"),
            directory_record("/project", ["app"]),
        );
        records.insert(
            PathBuf::from("/project/app"),
            directory_record("/project/app", ["index.js"]),
        );
        records.insert(
            PathBuf::from("/project/app/index.js"),
            file_record("/project/app/index.js"),
        );

        purge_top_directories(&mut records);

        assert!(records.contains_key(Path::new("/project")));
    }

    fn directory_record<const N: usize>(file: &str, children: [&str; N]) -> FileRecord {
        FileRecord {
            file: PathBuf::from(file),
            blob: false,
            content: false,
            links: true,
            stat: true,
            body: None,
            was_transformed: false,
            children: children.into_iter().map(ToOwned::to_owned).collect(),
            metadata: None,
        }
    }

    fn file_record(file: &str) -> FileRecord {
        FileRecord {
            file: PathBuf::from(file),
            blob: true,
            content: false,
            links: false,
            stat: true,
            body: None,
            was_transformed: false,
            children: Vec::new(),
            metadata: None,
        }
    }

    #[test]
    fn canonical_cache_matches_fs_canonicalize() -> std::io::Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path();
        fs::create_dir_all(root.join("real/nested"))?;
        fs::write(root.join("real/nested/file.js"), "")?;
        fs::write(root.join("real/top.js"), "")?;

        let mut candidates = vec![
            root.join("real/nested/file.js"),
            root.join("real/top.js"),
            root.join("real/nested"),
            root.join("real/nested/missing.js"),
            root.join("missing/file.js"),
            root.join("real/nested/../top.js"),
            root.join("real/./nested/file.js"),
            PathBuf::from(format!("{}/real/nested/.", root.display())),
            PathBuf::from(format!("{}/real//top.js", root.display())),
            PathBuf::from("/"),
        ];
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root.join("real"), root.join("linked-dir"))?;
            std::os::unix::fs::symlink(
                root.join("real/top.js"),
                root.join("real/nested/linked-file.js"),
            )?;
            std::os::unix::fs::symlink(root.join("nowhere"), root.join("real/dangling.js"))?;
            candidates.extend([
                root.join("linked-dir/nested/file.js"),
                root.join("linked-dir/top.js"),
                root.join("real/nested/linked-file.js"),
                root.join("linked-dir/nested/linked-file.js"),
                root.join("real/dangling.js"),
            ]);
        }

        let mut cache = CanonicalCache::default();
        // Twice, so the second pass is served from the directory cache.
        for _pass in 0..2 {
            for candidate in &candidates {
                assert_eq!(
                    cache.canonicalize_or_self(candidate),
                    canonicalize_or_self(candidate),
                    "{}",
                    candidate.display()
                );
            }
        }
        Ok(())
    }

    #[test]
    fn ensure_parent_directory_records_links_every_ancestor_once() {
        let mut records = BTreeMap::new();
        records.insert("/a/b/c.js".to_owned(), file_record("/host/a/b/c.js"));
        records.insert("/a/b/d.js".to_owned(), file_record("/host/a/b/d.js"));
        records.insert("/a/e/f/g.js".to_owned(), file_record("/host/a/e/f/g.js"));
        records.insert("/a".to_owned(), directory_record("/host/a", ["b"]));
        records.insert("/top.js".to_owned(), file_record("/host/top.js"));

        ensure_parent_directory_records(&mut records, PathStyle::Posix);

        let children = |key: &str| records.get(key).map(|record| record.children.clone());
        assert_eq!(children("/"), Some(vec!["a".to_owned()]));
        assert_eq!(children("/a"), Some(vec!["b".to_owned(), "e".to_owned()]));
        // Leaf files are not linked into their parent by this pass.
        assert_eq!(children("/a/b"), None);
        assert_eq!(children("/a/e"), Some(vec!["f".to_owned()]));
        assert_eq!(children("/a/e/f"), None);
    }

    #[test]
    fn sort_directory_children_orders_files_before_directories() {
        let mut records = BTreeMap::new();
        records.insert(
            "/".to_owned(),
            directory_record(
                "/host",
                ["z.js", "lib", "a.js", "dotted.dir", "a.js", "README"],
            ),
        );
        records.insert("/dotted.dir".to_owned(), directory_record("/host/d", []));
        records.insert("/z.js".to_owned(), file_record("/host/z.js"));
        records.insert("/a.js".to_owned(), file_record("/host/a.js"));
        let mut unlinked = file_record("/host/plain");
        unlinked.children = vec!["b".to_owned(), "a".to_owned()];
        records.insert("/plain".to_owned(), unlinked);

        sort_directory_children_like_pkg(&mut records);

        let children = |key: &str| records.get(key).map(|record| record.children.clone());
        assert_eq!(
            children("/"),
            Some(
                ["a.js", "z.js", "README", "dotted.dir", "lib"]
                    .map(ToOwned::to_owned)
                    .to_vec()
            )
        );
        // Records without a links store keep their original order.
        assert_eq!(
            children("/plain"),
            Some(vec!["b".to_owned(), "a".to_owned()])
        );
    }
}
