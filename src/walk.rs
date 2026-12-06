use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::OsString;
use std::fs;
use std::ops::Bound;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::common::{AliasKind, StoreKind};
use crate::config::{PackageJson, PackageJsonError};
use crate::detect::{DetectedUse, DetectionKind, detect};
use crate::dictionary::{
    DictionaryEntry, DictionaryLog, active_dependencies, apply_dictionary_entry, lookup_dictionary,
};
use crate::error::PkgError;
use crate::fsx::FsCache;
use crate::resolve::{ResolveOptions, ResolvedModule, resolve_module_cached};

/// Package metadata carried while the dependency walker expands files.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Marker {
    /// Shared so the many per-task marker clones stay cheap.
    package: Arc<PackageJson>,
    package_path: Option<PathBuf>,
    activated: bool,
    has_dictionary: bool,
    public: bool,
    top_level: bool,
}

impl Marker {
    /// Create a marker from already parsed package metadata.
    ///
    /// # Example
    ///
    /// ```
    /// let package = pkg_rust::PackageJson::parse(r#"{"name":"demo"}"#)?;
    /// let marker = pkg_rust::Marker::new(package);
    /// assert_eq!(marker.package().name.as_deref(), Some("demo"));
    /// # Ok::<(), pkg_rust::PackageJsonError>(())
    /// ```
    #[must_use]
    pub fn new(package: PackageJson) -> Self {
        Self::from_shared(Arc::new(package))
    }

    fn from_shared(package: Arc<PackageJson>) -> Self {
        Self {
            package,
            package_path: None,
            activated: false,
            has_dictionary: false,
            public: false,
            top_level: true,
        }
    }

    /// Create a marker from metadata and its source `package.json` path.
    ///
    /// # Example
    ///
    /// ```
    /// # use std::path::PathBuf;
    /// let package = pkg_rust::PackageJson::parse(r#"{"name":"demo"}"#)?;
    /// let marker = pkg_rust::Marker::with_package_path(package, "package.json");
    /// assert_eq!(marker.package_path(), Some(PathBuf::from("package.json").as_path()));
    /// # Ok::<(), pkg_rust::PackageJsonError>(())
    /// ```
    #[must_use]
    pub fn with_package_path(package: PackageJson, package_path: impl Into<PathBuf>) -> Self {
        Self {
            package_path: Some(package_path.into()),
            ..Self::new(package)
        }
    }

    fn dependency(package: Arc<PackageJson>, package_path: impl Into<PathBuf>) -> Self {
        Self {
            package_path: Some(package_path.into()),
            top_level: false,
            ..Self::from_shared(package)
        }
    }

    /// Read and parse a package file into a marker.
    ///
    /// # Example
    ///
    /// ```
    /// let marker = pkg_rust::Marker::from_package_path("test/test-46-input-package-json/package.json")?;
    /// assert!(marker.package().name.is_some());
    /// # Ok::<(), pkg_rust::PkgError>(())
    /// ```
    pub fn from_package_path(path: impl AsRef<Path>) -> Result<Self, PkgError> {
        let path = path.as_ref();
        let body = read_to_string(path)?;
        let package = PackageJson::parse(&body).map_err(package_error)?;
        Ok(Self::with_package_path(package, path.to_path_buf()))
    }

    /// Package metadata after dictionary activation.
    #[must_use]
    pub fn package(&self) -> &PackageJson {
        &self.package
    }

    /// Source `package.json` path when known.
    #[must_use]
    pub fn package_path(&self) -> Option<&Path> {
        self.package_path.as_deref()
    }

    /// Whether this marker represents the package being explicitly packaged.
    ///
    /// # Example
    ///
    /// ```
    /// let package = pkg_rust::PackageJson::parse(r#"{"name":"demo"}"#)?;
    /// let marker = pkg_rust::Marker::new(package);
    /// assert!(marker.is_top_level());
    /// # Ok::<(), pkg_rust::PackageJsonError>(())
    /// ```
    #[must_use]
    pub fn is_top_level(&self) -> bool {
        self.top_level
    }

    /// Whether this package is public and should disclose JavaScript source.
    ///
    /// # Example
    ///
    /// ```
    /// let package = pkg_rust::PackageJson::parse(r#"{"name":"demo"}"#)?;
    /// let marker = pkg_rust::Marker::new(package);
    /// assert!(!marker.is_public());
    /// # Ok::<(), pkg_rust::PackageJsonError>(())
    /// ```
    #[must_use]
    pub fn is_public(&self) -> bool {
        self.public
    }
}

/// Options controlling dependency walking.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WalkerParams {
    /// Optional root that bounds directory-link expansion.
    pub root: Option<PathBuf>,
    /// Whether to disclose JavaScript source for the top-level package.
    pub public_toplevel: bool,
    /// Dependency package names whose JavaScript source should be disclosed.
    pub public_packages: Vec<String>,
    /// Dictionary module filenames disabled for this walk.
    pub no_dictionary: Vec<String>,
    /// Top-level config `ignore` glob patterns; matching files are skipped.
    pub ignore: Vec<String>,
    /// Drop non-runtime files (TypeScript sources and declarations, source
    /// maps, Markdown, changelogs, test/example/docs directories, editor and
    /// CI dotfiles) that dependency packages pull in only through their
    /// `package.json` `files` list (`--exclude-dev-files`).
    pub exclude_dev_files: bool,
    /// Ship JavaScript whose source is disclosed anyway (public and
    /// dictionary packages, dependency `files` entries) as source only,
    /// without a duplicate bytecode blob.
    pub public_source_only: bool,
}

impl WalkerParams {
    /// Create default walker parameters.
    ///
    /// # Example
    ///
    /// ```
    /// let params = pkg_rust::WalkerParams::new();
    /// assert!(params.root.is_none());
    /// ```
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Bound directory-link expansion to a root path.
    ///
    /// # Example
    ///
    /// ```
    /// let params = pkg_rust::WalkerParams::new().with_root("/project");
    /// assert!(params.root.is_some());
    /// ```
    #[must_use]
    pub fn with_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.root = Some(root.into());
        self
    }

    /// Disclose JavaScript source for the top-level package.
    ///
    /// # Example
    ///
    /// ```
    /// let params = pkg_rust::WalkerParams::new().with_public_toplevel(true);
    /// assert!(params.public_toplevel);
    /// ```
    #[must_use]
    pub fn with_public_toplevel(mut self, public: bool) -> Self {
        self.public_toplevel = public;
        self
    }

    /// Disclose JavaScript source for named dependency packages.
    ///
    /// The wildcard package name `*` matches every dependency package.
    ///
    /// # Example
    ///
    /// ```
    /// let params = pkg_rust::WalkerParams::new().with_public_packages(["left-pad"]);
    /// assert_eq!(params.public_packages, vec!["left-pad"]);
    /// ```
    #[must_use]
    pub fn with_public_packages<I, S>(mut self, packages: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.public_packages = packages.into_iter().map(Into::into).collect();
        self
    }

    /// Disable built-in dictionary modules for this walk.
    ///
    /// The wildcard name `*` disables all dictionary entries, matching the JS
    /// `--no-dict '*'` behavior.
    ///
    /// # Example
    ///
    /// ```
    /// let params = pkg_rust::WalkerParams::new().with_no_dictionary(["busboy.js"]);
    /// assert_eq!(params.no_dictionary, vec!["busboy.js"]);
    /// ```
    #[must_use]
    pub fn with_no_dictionary<I, S>(mut self, modules: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.no_dictionary = modules.into_iter().map(Into::into).collect();
        self
    }

    /// Set top-level config `ignore` glob patterns.
    ///
    /// # Example
    ///
    /// ```
    /// let params = pkg_rust::WalkerParams::new().with_ignore(["**/*.md"]);
    /// assert_eq!(params.ignore, ["**/*.md"]);
    /// ```
    #[must_use]
    pub fn with_ignore<I, S>(mut self, patterns: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.ignore = patterns.into_iter().map(Into::into).collect();
        self
    }

    /// Drop non-runtime files that dependencies list in `package.json`
    /// `files` (`--exclude-dev-files`).
    ///
    /// Files reached through `require`/`import` detection, `package.json`
    /// files, `.node` addons, `LICENSE`-style notices, pkg `assets`/`scripts`,
    /// and the top-level project's own files are never dropped.
    ///
    /// # Example
    ///
    /// ```
    /// let params = pkg_rust::WalkerParams::new().with_exclude_dev_files(true);
    /// assert!(params.exclude_dev_files);
    /// ```
    #[must_use]
    pub fn with_exclude_dev_files(mut self, exclude: bool) -> Self {
        self.exclude_dev_files = exclude;
        self
    }

    /// Ship files that would get both source and bytecode as source only.
    ///
    /// Public packages, packages with a dictionary entry and JavaScript
    /// listed in a dependency's `files` disclose their source next to the V8
    /// bytecode by default. With this option such files keep only the source
    /// (`STORE_CONTENT`), exactly as `--no-bytecode` would ship them; files
    /// shipped as bytecode only (private code) keep their bytecode.
    ///
    /// # Example
    ///
    /// ```
    /// let params = pkg_rust::WalkerParams::new().with_public_source_only(true);
    /// assert!(params.public_source_only);
    /// ```
    #[must_use]
    pub fn with_public_source_only(mut self, source_only: bool) -> Self {
        self.public_source_only = source_only;
        self
    }
}

/// Filesystem metadata captured for a record.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct FileStat {
    /// Whether the path is a regular file.
    #[serde(rename = "isFileValue")]
    pub is_file: bool,
    /// Whether the path is a directory.
    #[serde(rename = "isDirectoryValue")]
    pub is_directory: bool,
    /// Whether the path is a socket.
    #[serde(rename = "isSocketValue")]
    pub is_socket: bool,
    /// Whether the path is a symbolic link.
    #[serde(rename = "isSymbolicLinkValue")]
    pub is_symbolic_link: bool,
    /// File size in bytes.
    pub size: u64,
    /// Unix mode when available; zero on platforms without Unix metadata.
    pub mode: u32,
}

/// One file record collected by the walker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileRecord {
    /// Host path for this record.
    pub file: PathBuf,
    /// Whether the blob store has processed this file.
    pub blob: bool,
    /// Whether the content store has processed this file.
    pub content: bool,
    /// Whether directory links have been read.
    pub links: bool,
    /// Whether file metadata has been read.
    pub stat: bool,
    /// Raw content bytes when the content store read the file.
    pub body: Option<Vec<u8>>,
    /// Whether an `.mjs` body was transformed to CommonJS (packer renames the
    /// snapshot to `.js`).
    pub was_transformed: bool,
    /// Sorted directory child names when the links store read a directory.
    pub children: Vec<String>,
    /// Filesystem metadata when available.
    pub metadata: Option<FileStat>,
}

impl FileRecord {
    fn new(file: PathBuf) -> Self {
        Self {
            file,
            blob: false,
            content: false,
            links: false,
            stat: false,
            body: None,
            was_transformed: false,
            children: Vec::new(),
            metadata: None,
        }
    }

    /// Return whether the record has processed a specific store.
    ///
    /// # Example
    ///
    /// ```
    /// let package = pkg_rust::PackageJson::parse("{}")
    ///     .map_err(|error| pkg_rust::PkgError::Resolve(error.to_string()))?;
    /// let marker = pkg_rust::Marker::new(package);
    /// let output = pkg_rust::walk(marker, "test/test-50-require-resolve/test-z-require-code-1.js", None, pkg_rust::WalkerParams::new())?;
    /// let record = output.record("test/test-50-require-resolve/test-z-require-code-1.js");
    /// assert!(record.is_some_and(|record| record.has_store(pkg_rust::StoreKind::Blob)));
    /// # Ok::<(), pkg_rust::PkgError>(())
    /// ```
    #[must_use]
    pub fn has_store(&self, store: StoreKind) -> bool {
        match store {
            StoreKind::Blob => self.blob,
            StoreKind::Content => self.content,
            StoreKind::Links => self.links,
            StoreKind::Stat => self.stat,
        }
    }

    fn set_store(&mut self, store: StoreKind) {
        match store {
            StoreKind::Blob => self.blob = true,
            StoreKind::Content => self.content = true,
            StoreKind::Links => self.links = true,
            StoreKind::Stat => self.stat = true,
        }
    }
}

/// One processed FIFO task, useful for parity tests that assert deterministic order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WalkTaskRecord {
    /// File processed by the task.
    pub file: PathBuf,
    /// Store processed by the task.
    pub store: StoreKind,
}

/// Records returned after walking an entrypoint.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WalkOutput {
    /// Records keyed by path.
    pub records: BTreeMap<PathBuf, FileRecord>,
    /// Symbolic links discovered while resolving blob/content tasks.
    pub symlinks: BTreeMap<PathBuf, PathBuf>,
    /// FIFO task processing log.
    pub task_log: Vec<WalkTaskRecord>,
    /// Non-fatal warnings discovered while walking dependency metadata.
    pub warnings: Vec<PackageWarning>,
}

/// Non-fatal package warning discovered during dependency walking.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PackageWarning {
    /// A dependency package exists but does not provide a resolvable `main`
    /// entrypoint.
    MissingMainEntry {
        /// Dependency alias from the package metadata.
        alias: String,
        /// Package metadata file that supplied the incomplete dependency.
        package_json: PathBuf,
    },
    /// A dictionary entry emitted a package-specific warning.
    StylusResolveImports {
        /// Package metadata file that activated the dictionary entry.
        package_json: PathBuf,
    },
    /// A package requested an external deploy file.
    DeployFile {
        /// Deploy file kind, for example `file` or `directory`.
        file_type: String,
        /// Source path that must be distributed separately.
        source: PathBuf,
        /// Target path relative to the executable directory.
        target: PathBuf,
    },
    /// A macOS arm64 output could not be ad-hoc signed.
    MacosSignature {
        /// Output executable path.
        output: PathBuf,
        /// Signing failure details.
        message: String,
    },
    /// A blob stripe could not be compiled to bytecode and was skipped.
    BytecodeFabricationFailed {
        /// Snapshot path for the blob stripe.
        snap: String,
        /// Fabricator failure details.
        message: String,
    },
    /// An ESM module could not be transformed to CommonJS.
    EsmTransform {
        /// Pre-rendered warning message from the transformer.
        message: String,
    },
    /// A blob stripe could not be compiled to bytecode and was shipped as
    /// plain source because `--fallback-to-source` was set.
    BytecodeFallbackToSource {
        /// Snapshot path for the blob stripe.
        snap: String,
        /// Fabricator failure details.
        message: String,
    },
    /// A dynamic `require` or `require.resolve` could not be resolved at
    /// compile time.
    CannotResolve {
        /// Reconstructed dynamic argument.
        alias: String,
        /// Whether the message should be hidden unless CLI debug mode is on.
        debug: bool,
    },
    /// A malformed `require` or `require.resolve` call was detected.
    MalformedRequirement {
        /// Reconstructed argument.
        alias: String,
        /// Whether the message should be hidden unless CLI debug mode is on.
        debug: bool,
    },
    /// A literal dependency could not be resolved, but the JavaScript walker
    /// treats this path as debug-only.
    CannotFindModule {
        /// Requested module/path alias.
        alias: String,
    },
    /// `--exclude-dev-files` skipped non-runtime files from dependency
    /// `files` lists (debug-only summary).
    ExcludedDevFiles {
        /// Number of files skipped.
        count: usize,
        /// Total size of the skipped files in bytes.
        bytes: u64,
    },
}

impl PackageWarning {
    /// Render the warning with the original CLI wording.
    ///
    /// # Example
    ///
    /// ```
    /// let warning = pkg_rust::PackageWarning::MissingMainEntry {
    ///     alias: "crusader".to_owned(),
    ///     package_json: "node_modules/crusader/package.json".into(),
    /// };
    /// assert!(warning.to_cli_message().contains("Entry 'main' not found"));
    /// ```
    #[must_use]
    pub fn to_cli_message(&self) -> String {
        match self {
            Self::MissingMainEntry {
                alias,
                package_json,
            } => format!(
                "Entry 'main' not found in '{}' while resolving '{}'",
                package_json.display(),
                alias
            ),
            Self::StylusResolveImports { package_json } => format!(
                "Add {{ paths: [ __dirname ] }} to stylus options to resolve imports in '{}'",
                package_json.display()
            ),
            Self::DeployFile {
                file_type,
                source,
                target,
            } => format!(
                "Cannot include {file_type} {} into executable. The {file_type} must be distributed with executable as path-to-executable/{}",
                source.display(),
                target.display()
            ),
            Self::MacosSignature { output, message } => format!(
                "Unable to sign the macOS executable '{}'. Due to the mandatory code signing requirement, before the executable is distributed to end users, it must be signed. Otherwise, it will be immediately killed by kernel on launch. An ad-hoc signature is sufficient. Signing failure: {message}",
                output.display()
            ),
            Self::BytecodeFabricationFailed { snap, message } => format!(
                "Failed to generate V8 bytecode for {snap}. Cause: {message}. Use --fallback-to-source to include the file as plain source instead."
            ),
            Self::EsmTransform { message } => message.clone(),
            Self::BytecodeFallbackToSource { snap, message } => format!(
                "Failed to generate V8 bytecode for {snap}. Shipping source instead. Cause: {message}"
            ),
            Self::CannotResolve { alias, .. } => format!("Cannot resolve '{alias}'"),
            Self::MalformedRequirement { alias, .. } => {
                format!("Malformed requirement for '{alias}'")
            }
            Self::CannotFindModule { alias } => format!("Cannot find module '{alias}'"),
            Self::ExcludedDevFiles { count, bytes } => format!(
                "--exclude-dev-files skipped {count} non-runtime dependency files ({bytes} bytes)"
            ),
        }
    }

    /// Return whether this diagnostic should be rendered only in CLI debug
    /// mode.
    ///
    /// # Example
    ///
    /// ```
    /// let warning = pkg_rust::PackageWarning::CannotFindModule {
    ///     alias: "optional".to_owned(),
    /// };
    /// assert!(warning.is_debug());
    /// ```
    #[must_use]
    pub fn is_debug(&self) -> bool {
        match self {
            Self::MissingMainEntry { .. }
            | Self::StylusResolveImports { .. }
            | Self::DeployFile { .. }
            | Self::MacosSignature { .. }
            | Self::BytecodeFabricationFailed { .. }
            | Self::EsmTransform { .. }
            | Self::BytecodeFallbackToSource { .. } => false,
            Self::CannotResolve { debug, .. } | Self::MalformedRequirement { debug, .. } => *debug,
            Self::CannotFindModule { .. } | Self::ExcludedDevFiles { .. } => true,
        }
    }
}

impl WalkOutput {
    /// Return the record for a path, accepting canonical or relative input.
    ///
    /// # Example
    ///
    /// ```
    /// let package = pkg_rust::PackageJson::parse("{}")
    ///     .map_err(|error| pkg_rust::PkgError::Resolve(error.to_string()))?;
    /// let marker = pkg_rust::Marker::new(package);
    /// let output = pkg_rust::walk(marker, "test/test-50-require-resolve/test-z-require-code-1.js", None, pkg_rust::WalkerParams::new())?;
    /// assert!(output.record("test/test-50-require-resolve/test-z-require-code-1.js").is_some());
    /// # Ok::<(), pkg_rust::PkgError>(())
    /// ```
    #[must_use]
    pub fn record(&self, path: impl AsRef<Path>) -> Option<&FileRecord> {
        let path = path.as_ref();
        self.records
            .get(path)
            .or_else(|| canonicalize(path).and_then(|path| self.records.get(&path)))
    }

    /// Return whether a path has processed a store.
    ///
    /// # Example
    ///
    /// ```
    /// let package = pkg_rust::PackageJson::parse("{}")
    ///     .map_err(|error| pkg_rust::PkgError::Resolve(error.to_string()))?;
    /// let marker = pkg_rust::Marker::new(package);
    /// let output = pkg_rust::walk(marker, "test/test-50-require-resolve/test-z-require-code-1.js", None, pkg_rust::WalkerParams::new())?;
    /// assert!(output.contains_store("test/test-50-require-resolve/test-z-require-code-1.js", pkg_rust::StoreKind::Blob));
    /// # Ok::<(), pkg_rust::PkgError>(())
    /// ```
    #[must_use]
    pub fn contains_store(&self, path: impl AsRef<Path>, store: StoreKind) -> bool {
        self.record(path)
            .is_some_and(|record| record.has_store(store))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct Task {
    file: PathBuf,
    store: StoreKind,
    marker: Marker,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PatchOp {
    Replace { from: String, to: String },
    Erase(String),
    Prepend(String),
    Append(String),
}

struct DeployFile {
    source: String,
    target: String,
    file_type: String,
}

struct WalkerState {
    output: WalkOutput,
    tasks: VecDeque<Task>,
    root: PathBuf,
    public_toplevel: bool,
    public_packages: Vec<String>,
    no_dictionary: Vec<String>,
    ignore: Vec<String>,
    exclude_dev_files: bool,
    excluded_dev_files: (usize, u64),
    custom_dictionaries: BTreeMap<String, DictionaryEntry>,
    activated_packages: BTreeSet<PathBuf>,
    patches: BTreeMap<PathBuf, Vec<PatchOp>>,
    /// Filesystem probe memo; the tree is assumed static for one walk.
    fs: FsCache,
    /// Memoized `(basedir, alias)` resolutions (errors as their message).
    resolutions: HashMap<(OsString, String), Result<ResolvedModule, String>>,
    /// Blob bodies analyzed ahead of their FIFO turn.
    blob_prefetch: HashMap<PathBuf, PreparedBlob>,
    /// Content bytes read ahead of their FIFO turn (unpatched).
    content_prefetch: HashMap<PathBuf, std::io::Result<Vec<u8>>>,
    /// Worker pool for prefetching, created on first use.
    pool: Option<rayon::ThreadPool>,
    /// Whether to prefetch at all (disabled only by parity tests).
    prefetch: bool,
    /// `--public-source-only`: drop bytecode from files that ship source.
    public_source_only: bool,
}

/// Stack size for prefetch workers, matching a typical main-thread stack so
/// recursive parsing behaves like the sequential walk.
const PREFETCH_STACK_SIZE: usize = 8 * 1024 * 1024;

/// File-content-only work for one blob or content task.
enum PrefetchJob {
    Blob {
        file: PathBuf,
        patch: Option<Vec<PatchOp>>,
    },
    Content(PathBuf),
}

enum Prefetched {
    Blob {
        file: PathBuf,
        prepared: PreparedBlob,
    },
    Content {
        file: PathBuf,
        body: std::io::Result<Vec<u8>>,
    },
}

impl PrefetchJob {
    fn run(self) -> Prefetched {
        match self {
            Self::Blob { file, patch } => {
                let body = prepare_blob(&file, patch.as_deref());
                Prefetched::Blob {
                    file,
                    prepared: PreparedBlob { patch, body },
                }
            }
            Self::Content(file) => {
                let body = fs::read(&file);
                Prefetched::Content { file, body }
            }
        }
    }
}

/// A blob body prepared with a specific patch set.
struct PreparedBlob {
    /// Patch ops applied while preparing; must match at consumption time.
    patch: Option<Vec<PatchOp>>,
    body: Result<BlobBody, PkgError>,
}

/// Blob source after patching, BOM/shebang stripping, and ESM transform,
/// plus its detection results.
struct BlobBody {
    body: String,
    esm_warning: Option<String>,
    was_transformed: bool,
    detections: Result<Vec<DetectedUse>, PkgError>,
}

/// Read and analyze one blob. Pure in the file contents, so it may run on
/// any thread ahead of the blob's FIFO turn.
fn prepare_blob(file: &Path, patch: Option<&[PatchOp]>) -> Result<BlobBody, PkgError> {
    let mut body = read_to_string(file)?;
    if let Some(patch) = patch {
        apply_patch_ops(&mut body, patch);
    }
    let mut body = strip_bom_and_shebang(&body);
    let mut esm_warning = None;
    let mut was_transformed = false;
    // yao-pkg walker: ESM blobs are transformed to CommonJS before
    // detection and bytecode compilation; transformed `.mjs` records are
    // marked so the packer renames their snapshots to `.js`.
    if crate::esm::is_esm_file(file) {
        let transform = crate::esm::transform_esm_to_cjs(&body, file);
        esm_warning = transform.warning;
        if transform.is_transformed {
            body = transform.code;
            // BEHAVIOR FIX over yao-pkg: mark every transformed module,
            // not only `.mjs` files. The flag gates the relative `.mjs`
            // require-path rewrite in `step_blob`; a transformed
            // `type: module` `.js` file importing `./dep.mjs` must also be
            // rewritten to `./dep.js` because the packer renames the
            // dependency's snapshot. The packer rename itself stays gated on
            // the `.mjs` snapshot extension, so `.js` snapshots keep their
            // names.
            was_transformed = true;
        }
    }
    let detections = detect(&body);
    Ok(BlobBody {
        body,
        esm_warning,
        was_transformed,
        detections,
    })
}

impl WalkerState {
    fn new(
        root: PathBuf,
        public_toplevel: bool,
        public_packages: Vec<String>,
        no_dictionary: Vec<String>,
        ignore: Vec<String>,
        custom_dictionaries: BTreeMap<String, DictionaryEntry>,
    ) -> Self {
        Self {
            output: WalkOutput::default(),
            tasks: VecDeque::new(),
            root,
            public_toplevel,
            public_packages,
            no_dictionary,
            ignore,
            exclude_dev_files: false,
            excluded_dev_files: (0, 0),
            custom_dictionaries,
            activated_packages: BTreeSet::new(),
            patches: BTreeMap::new(),
            fs: FsCache::default(),
            resolutions: HashMap::new(),
            blob_prefetch: HashMap::new(),
            content_prefetch: HashMap::new(),
            pool: None,
            prefetch: true,
            public_source_only: false,
        }
    }

    fn walk(mut self) -> Result<WalkOutput, PkgError> {
        while let Some(task) = self.tasks.pop_front() {
            if self
                .output
                .records
                .get(&task.file)
                .is_some_and(|record| record.has_store(task.store))
            {
                continue;
            }

            self.output.task_log.push(WalkTaskRecord {
                file: task.file.clone(),
                store: task.store,
            });
            self.prefetch_for(&task);
            self.step(task)?;
        }
        let (count, bytes) = self.excluded_dev_files;
        if count > 0 {
            self.output
                .warnings
                .push(PackageWarning::ExcludedDevFiles { count, bytes });
        }
        if self.public_source_only {
            self.drop_duplicate_bytecode();
        }
        Ok(self.output)
    }

    /// `--public-source-only`: files that ship both their source and their
    /// bytecode keep only the source. The blob step still ran for them
    /// (patches, BOM/shebang stripping, ESM transform and dependency
    /// detection happen there, and its body is the one the content store
    /// ships), so only the bytecode store is dropped, as `--no-bytecode`
    /// does in the packer. Bytecode-only files are untouched.
    fn drop_duplicate_bytecode(&mut self) {
        for record in self.output.records.values_mut() {
            if record.blob && record.content {
                record.blob = false;
            }
        }
    }

    /// Whether a blob task for `file` would read and analyze its body.
    fn wants_blob_prefetch(&self, file: &Path) -> bool {
        is_javascript_file(file)
            && !self.blob_prefetch.contains_key(file)
            && !self
                .output
                .records
                .get(file)
                .is_some_and(|record| record.blob)
            && !self.is_ignored(file)
    }

    /// Whether a content task for `file` would read its bytes.
    fn wants_content_prefetch(&self, file: &Path) -> bool {
        !(is_dot_node(file) && !self.patches.contains_key(file))
            && !self.content_prefetch.contains_key(file)
            && !self.blob_prefetch.contains_key(file)
            && !self
                .output
                .records
                .get(file)
                .is_some_and(|record| record.content || (record.blob && record.body.is_some()))
            && !self.is_ignored(file)
    }

    /// When `task` needs file bytes that were not prefetched yet, prefetch
    /// them together with every other queued blob/content task's bytes.
    ///
    /// Prefetching only covers work that depends on nothing but the file
    /// contents (read, patch, BOM/shebang strip, ESM transform, detection);
    /// results are consumed in FIFO order by `step_blob`/`step_content`, so
    /// records, warnings, and errors come out exactly as in a sequential walk.
    /// A speculative result that ends up unused is simply dropped.
    fn prefetch_for(&mut self, task: &Task) {
        if !self.prefetch {
            return;
        }
        let needed = match task.store {
            StoreKind::Blob => self.wants_blob_prefetch(&task.file),
            StoreKind::Content => self.wants_content_prefetch(&task.file),
            StoreKind::Links | StoreKind::Stat => false,
        };
        if !needed {
            return;
        }

        let mut blob_files = BTreeSet::new();
        let mut content_files = BTreeSet::new();
        for queued in std::iter::once(task).chain(self.tasks.iter()) {
            if queued.store == StoreKind::Blob && self.wants_blob_prefetch(&queued.file) {
                blob_files.insert(queued.file.clone());
            }
        }
        for queued in std::iter::once(task).chain(self.tasks.iter()) {
            if queued.store == StoreKind::Content
                && !blob_files.contains(&queued.file)
                && self.wants_content_prefetch(&queued.file)
            {
                content_files.insert(queued.file.clone());
            }
        }

        let mut jobs = Vec::with_capacity(blob_files.len() + content_files.len());
        for file in blob_files {
            let patch = self.patches.get(&file).cloned();
            jobs.push(PrefetchJob::Blob { file, patch });
        }
        jobs.extend(content_files.into_iter().map(PrefetchJob::Content));

        let results = self.run_prefetch(jobs);
        for result in results {
            match result {
                Prefetched::Blob { file, prepared } => {
                    self.blob_prefetch.insert(file, prepared);
                }
                Prefetched::Content { file, body } => {
                    self.content_prefetch.insert(file, body);
                }
            }
        }
    }

    fn run_prefetch(&mut self, jobs: Vec<PrefetchJob>) -> Vec<Prefetched> {
        use rayon::prelude::*;

        if jobs.len() > 1 && self.pool.is_none() {
            // Workers get a main-thread-sized stack: the parsers recurse on
            // deeply nested sources. Without a pool, run sequentially.
            self.pool = rayon::ThreadPoolBuilder::new()
                .stack_size(PREFETCH_STACK_SIZE)
                .thread_name(|index| format!("pkg-walk-{index}"))
                .build()
                .ok();
        }
        match self.pool.as_ref() {
            Some(pool) if jobs.len() > 1 => {
                pool.install(|| jobs.into_par_iter().map(PrefetchJob::run).collect())
            }
            _ => jobs.into_iter().map(PrefetchJob::run).collect(),
        }
    }

    fn step(&mut self, mut task: Task) -> Result<(), PkgError> {
        self.ensure_record(&task.file);
        self.append(task.file.clone(), StoreKind::Stat, task.marker.clone());

        if self.should_activate_marker(&mut task.marker) {
            self.activate_marker(&mut task.marker)?;
        }

        // yao-pkg walker: top-level config `ignore` patterns skip blob and
        // content stores for matching files before any payload is recorded.
        if matches!(task.store, StoreKind::Blob | StoreKind::Content) && self.is_ignored(&task.file)
        {
            return Ok(());
        }

        let completed_store = match task.store {
            StoreKind::Blob => self.step_blob(&task.file, &task.marker)?,
            StoreKind::Content => {
                self.step_content(&task.file)?;
                true
            }
            StoreKind::Links => {
                self.step_links(&task.file);
                true
            }
            StoreKind::Stat => {
                self.step_stat(&task.file, &task.marker);
                true
            }
        };

        if completed_store {
            self.record_mut(&task.file).set_store(task.store);
        }
        Ok(())
    }

    fn should_activate_marker(&mut self, marker: &mut Marker) -> bool {
        if marker.activated {
            return false;
        }

        let Some(package_path) = marker.package_path.as_deref() else {
            return true;
        };
        let package_path = canonicalize_or_self(&mut self.fs, package_path);
        if !self.activated_packages.insert(package_path) {
            marker.activated = true;
            return false;
        }

        true
    }

    fn activate_marker(&mut self, marker: &mut Marker) -> Result<(), PkgError> {
        if let Some(name) = marker.package.name.as_deref()
            && let Some(entry) = self.lookup_dictionary(name)
        {
            self.append_dictionary_logs(marker.package_path.as_deref(), &entry.logs);
            apply_dictionary_entry(Arc::make_mut(&mut marker.package), &entry);
            marker.has_dictionary = true;
        }

        let dependencies = active_dependencies(&marker.package);
        marker.activated = true;
        marker.public = self.is_public_marker(marker);

        let Some(base_dir) = marker.package_path.as_deref().and_then(Path::parent) else {
            return Ok(());
        };

        self.register_patches(marker, base_dir);
        self.append_deploy_file_warnings(marker, base_dir);

        for dependency in dependencies {
            // DECISION: JS treats dependency-derived aliases as warnings, not
            // hard failures. Metadata-only packages such as `@types/*` may have
            // no runtime entrypoint but still need their package.json traversed.
            self.append_resolvable(base_dir, &dependency, marker.clone(), true)?;
            let package_json = format!("{dependency}/package.json");
            self.append_resolvable(base_dir, &package_json, marker.clone(), true)?;
        }

        self.append_files_from_config(marker, base_dir)?;
        Ok(())
    }

    fn append_dictionary_logs(&mut self, package_path: Option<&Path>, logs: &[DictionaryLog]) {
        let Some(package_json) = package_path else {
            return;
        };
        for log in logs {
            match log {
                DictionaryLog::StylusResolveImports => {
                    self.output
                        .warnings
                        .push(PackageWarning::StylusResolveImports {
                            package_json: package_json.to_path_buf(),
                        });
                }
            }
        }
    }

    fn register_patches(&mut self, marker: &Marker, base_dir: &Path) {
        let Some(pkg_config) = marker.package.pkg.as_ref() else {
            return;
        };

        for (relative_path, patch_value) in &pkg_config.patches {
            let Some(ops) = parse_patch_ops(patch_value) else {
                continue;
            };
            let path = canonicalize_or_self(&mut self.fs, &base_dir.join(relative_path));
            self.patches.insert(path, ops);
        }
    }

    fn append_deploy_file_warnings(&mut self, marker: &Marker, base_dir: &Path) {
        let Some(pkg_config) = marker.package.pkg.as_ref() else {
            return;
        };

        for deploy_file in deploy_files(&pkg_config.deploy_files) {
            let Some(source) =
                contained_deploy_source(&mut self.fs, base_dir, Path::new(&deploy_file.source))
            else {
                continue;
            };
            self.output.warnings.push(PackageWarning::DeployFile {
                file_type: deploy_file.file_type,
                source,
                target: PathBuf::from(deploy_file.target),
            });
        }
    }

    fn append_files_from_config(
        &mut self,
        marker: &Marker,
        base_dir: &Path,
    ) -> Result<(), PkgError> {
        if let Some(pkg_config) = marker.package.pkg.as_ref() {
            for script in expand_config_value(&mut self.fs, &pkg_config.scripts, base_dir)? {
                if self.fs.is_file(&script) {
                    self.append(script, StoreKind::Blob, marker.clone());
                }
            }

            for asset in expand_config_value(&mut self.fs, &pkg_config.assets, base_dir)? {
                if self.fs.is_file(&asset) {
                    self.append(asset, StoreKind::Content, marker.clone());
                }
            }

            return Ok(());
        }

        // `--exclude-dev-files` only filters dependency `files` entries: the
        // top-level project's own files and explicit pkg config stay intact.
        let dev_filter_base = (self.exclude_dev_files && !marker.top_level)
            .then(|| canonicalize_or_self(&mut self.fs, base_dir));
        for file in expand_config_strings(&mut self.fs, &marker.package.files, base_dir)? {
            if self.fs.is_file(&file) {
                if let Some(package_dir) = dev_filter_base.as_deref()
                    && file
                        .strip_prefix(package_dir)
                        .is_ok_and(|relative| is_dev_file(&path_to_slash_string(relative)))
                {
                    let size = fs::metadata(&file).map_or(0, |metadata| metadata.len());
                    self.excluded_dev_files.0 += 1;
                    self.excluded_dev_files.1 += size;
                    continue;
                }
                let store = if marker.top_level && is_javascript_file(&file) {
                    StoreKind::Blob
                } else {
                    StoreKind::Content
                };
                self.append(file, store, marker.clone());
            }
        }
        Ok(())
    }

    fn step_blob(&mut self, file: &Path, marker: &Marker) -> Result<bool, PkgError> {
        if should_retag_blob_as_content(file) {
            self.append(file.to_path_buf(), StoreKind::Content, marker.clone());
            return Ok(false);
        }

        if marker.public || marker.has_dictionary {
            self.append(file.to_path_buf(), StoreKind::Content, marker.clone());
        }

        let current_patch = self.patches.get(file).map(Vec::as_slice);
        let prepared = match self.blob_prefetch.remove(file) {
            // A patch registered after prefetching invalidates the result.
            Some(prepared) if prepared.patch.as_deref() == current_patch => prepared.body,
            _ => prepare_blob(file, current_patch),
        };
        let BlobBody {
            body,
            esm_warning,
            was_transformed,
            detections,
        } = prepared?;
        if let Some(message) = esm_warning {
            self.output
                .warnings
                .push(PackageWarning::EsmTransform { message });
        }
        if was_transformed {
            self.record_mut(file).was_transformed = true;
        }
        self.record_mut(file).body = Some(body.into_bytes());
        let mut successful = Vec::new();
        for detected in detections? {
            match detected.kind {
                DetectionKind::Successful(derivative) => {
                    successful.push((derivative, detected.trying));
                }
                DetectionKind::NonLiteral {
                    alias,
                    must_exclude,
                    may_exclude,
                } => {
                    if !must_exclude {
                        self.output.warnings.push(PackageWarning::CannotResolve {
                            alias,
                            debug: !marker.is_top_level() || may_exclude || detected.trying,
                        });
                    }
                }
                DetectionKind::Malformed { alias } => {
                    self.output
                        .warnings
                        .push(PackageWarning::MalformedRequirement {
                            alias,
                            debug: !marker.is_top_level() || detected.trying,
                        });
                }
                DetectionKind::AmbiguousCwd { .. } => {}
            }
        }

        for (derivative, trying) in successful {
            if derivative.must_exclude {
                continue;
            }

            match derivative.alias_kind {
                AliasKind::Relative => {
                    let Some(parent) = file.parent() else {
                        continue;
                    };
                    let target = canonicalize_or_join(&mut self.fs, parent, &derivative.alias);
                    if self.fs.is_file(&target) {
                        self.append(target, StoreKind::Content, marker.clone());
                    }
                }
                AliasKind::Resolvable => {
                    if is_node_builtin(&derivative.alias) {
                        continue;
                    }
                    let Some(parent) = file.parent() else {
                        continue;
                    };
                    self.append_resolvable(
                        parent,
                        &derivative.alias,
                        marker.clone(),
                        derivative.may_exclude || trying,
                    )?;
                }
            }
        }

        // After dependencies are resolved, rewrite relative `.mjs` require
        // paths to `.js` in transformed bodies, matching the packer's
        // snapshot renames.
        if self
            .output
            .records
            .get(file)
            .is_some_and(|record| record.was_transformed)
        {
            let record = self.record_mut(file);
            if let Some(body) = record.body.take() {
                let rewritten =
                    crate::esm::rewrite_mjs_require_paths(&String::from_utf8_lossy(&body));
                record.body = Some(rewritten.into_bytes());
            }
        }

        Ok(true)
    }

    fn step_content(&mut self, file: &Path) -> Result<(), PkgError> {
        if is_dot_node(file) && !self.patches.contains_key(file) {
            return Ok(());
        }
        if self
            .output
            .records
            .get(file)
            .is_some_and(|record| record.blob && record.body.is_some())
        {
            return Ok(());
        }

        let body = match self.content_prefetch.remove(file) {
            Some(body) => body,
            None => fs::read(file),
        };
        let mut body = body.map_err(|source| io_error(file, source))?;
        if let Some(patch) = self.patches.get(file) {
            let mut text = String::from_utf8_lossy(&body).into_owned();
            apply_patch_ops(&mut text, patch);
            body = text.into_bytes();
        }
        self.record_mut(file).body = Some(body);
        Ok(())
    }

    fn step_links(&mut self, directory: &Path) {
        if !self.fs.is_dir(directory) {
            return;
        }

        // Records are ordered component-wise, so every descendant of
        // `directory` sits in one contiguous run right after it.
        let mut children = self
            .output
            .records
            .range::<Path, _>((Bound::Excluded(directory), Bound::Unbounded))
            .map(|(path, _)| path)
            .take_while(|path| path.starts_with(directory))
            .filter_map(|path| {
                (path.parent() == Some(directory))
                    .then(|| path.file_name().and_then(|name| name.to_str()))
                    .flatten()
                    .map(ToOwned::to_owned)
            })
            .collect::<Vec<_>>();
        children.sort();
        children.dedup();
        self.record_mut(directory).children = children;
    }

    fn step_stat(&mut self, file: &Path, marker: &Marker) {
        if let Some(metadata) = self.fs.symlink_metadata(file) {
            self.record_mut(file).metadata = Some(FileStat {
                is_file: metadata.is_file(),
                is_directory: metadata.is_dir(),
                is_socket: is_socket(&metadata),
                is_symbolic_link: metadata.file_type().is_symlink(),
                size: metadata.len(),
                mode: file_mode(&metadata),
            });

            if metadata.is_dir() {
                self.append(file.to_path_buf(), StoreKind::Links, marker.clone());
            } else if let Some(parent) = file.parent()
                && inside_root(&mut self.fs, &self.root, parent)
            {
                // DECISION: JS walks parent directory links all the way to the host root.
                // The Rust port bounds this to the package root for deterministic,
                // machine-independent records while preserving in-project directory links.
                self.append(parent.to_path_buf(), StoreKind::Links, marker.clone());
            }
        }
    }

    fn append_resolvable(
        &mut self,
        basedir: &Path,
        alias: &str,
        marker: Marker,
        optional: bool,
    ) -> Result<(), PkgError> {
        let key = (basedir.as_os_str().to_owned(), alias.to_owned());
        let resolved = match self.resolutions.get(&key) {
            Some(resolved) => resolved.clone(),
            None => {
                let options = ResolveOptions::new(basedir);
                let resolved = resolve_module_cached(alias, &options, &mut self.fs);
                self.resolutions.insert(key, resolved.clone());
                resolved
            }
        };
        match resolved {
            Ok(ResolvedModule {
                path: file,
                package_json,
            }) => {
                if let Some(package_json) = package_json.as_deref()
                    && let Some(package_marker) =
                        package_marker_for_file(&mut self.fs, package_json, &marker, &self.root)?
                {
                    let mut package_marker = package_marker;
                    package_marker.has_dictionary = self.has_dictionary_entry(&package_marker);
                    package_marker.public = self.is_public_marker(&package_marker);
                    self.append(
                        package_json.to_path_buf(),
                        StoreKind::Content,
                        package_marker,
                    );
                }
                if let Some(package_marker) =
                    package_marker_for_file(&mut self.fs, &file, &marker, &self.root)?
                {
                    let mut package_marker = package_marker;
                    package_marker.has_dictionary = self.has_dictionary_entry(&package_marker);
                    package_marker.public = self.is_public_marker(&package_marker);
                    if let Some(package_path) = package_marker.package_path.as_deref() {
                        self.append(
                            package_path.to_path_buf(),
                            StoreKind::Content,
                            package_marker.clone(),
                        );
                    }
                    self.append(file, StoreKind::Blob, package_marker);
                } else {
                    self.append(file, StoreKind::Blob, marker);
                }
                Ok(())
            }
            Err(message) => {
                let error = PkgError::Resolve(message);
                if let Some(warning) = missing_dependency_main_warning(&mut self.fs, basedir, alias)
                {
                    if let PackageWarning::MissingMainEntry { package_json, .. } = &warning {
                        self.append_missing_main_package_json(package_json, marker)?;
                    }
                    self.output.warnings.push(warning);
                    return Ok(());
                }
                if optional || !marker.top_level {
                    let _ = error;
                    self.output.warnings.push(PackageWarning::CannotFindModule {
                        alias: alias.to_owned(),
                    });
                    return Ok(());
                }
                Err(error)
            }
        }
    }

    fn append_missing_main_package_json(
        &mut self,
        package_json: &Path,
        marker: Marker,
    ) -> Result<(), PkgError> {
        if let Some(package_marker) =
            package_marker_for_file(&mut self.fs, package_json, &marker, &self.root)?
        {
            let mut package_marker = package_marker;
            package_marker.has_dictionary = self.has_dictionary_entry(&package_marker);
            self.append(
                package_json.to_path_buf(),
                StoreKind::Content,
                package_marker,
            );
        } else {
            self.append(package_json.to_path_buf(), StoreKind::Content, marker);
        }
        Ok(())
    }

    fn is_ignored(&self, file: &Path) -> bool {
        if self.ignore.is_empty() {
            return false;
        }
        // Config `ignore` globs are usually written relative to the package
        // (e.g. `dist/**`), while walker files are absolute. Match both the
        // absolute path (yao-pkg picomatch behavior) and the walk-root
        // relative path so package-relative patterns work without a leading
        // `**/`.
        let absolute = path_to_slash_string(file);
        let relative = file.strip_prefix(&self.root).ok().map(path_to_slash_string);
        self.ignore.iter().any(|pattern| {
            path_pattern_matches(pattern, &absolute)
                || relative
                    .as_deref()
                    .is_some_and(|candidate| path_pattern_matches(pattern, candidate))
        })
    }

    fn append(&mut self, file: PathBuf, store: StoreKind, marker: Marker) {
        let target = if matches!(
            store,
            StoreKind::Blob | StoreKind::Content | StoreKind::Links
        ) && self.fs.is_symlink(&file)
            && let Some(real_file) = self.fs.canonicalize(&file)
        {
            let link_file = normalize_symlink_path(&mut self.fs, &file);
            self.output
                .symlinks
                .entry(link_file)
                .or_insert(real_file.clone());
            real_file
        } else {
            self.fs.canonicalize(&file).unwrap_or(file)
        };

        // Stores are never un-set, so a task for an already completed
        // `(file, store)` would be popped and skipped without any effect.
        if self
            .output
            .records
            .get(&target)
            .is_some_and(|record| record.has_store(store))
        {
            return;
        }
        self.ensure_record(&target);
        self.tasks.push_back(Task {
            file: target,
            store,
            marker,
        });
    }

    fn ensure_record(&mut self, file: &Path) {
        if !self.output.records.contains_key(file) {
            self.output
                .records
                .insert(file.to_path_buf(), FileRecord::new(file.to_path_buf()));
        }
    }

    fn record_mut(&mut self, file: &Path) -> &mut FileRecord {
        self.output
            .records
            .entry(file.to_path_buf())
            .or_insert_with(|| FileRecord::new(file.to_path_buf()))
    }

    fn is_public_marker(&self, marker: &Marker) -> bool {
        if is_public_package(&marker.package) {
            return true;
        }
        if marker.top_level {
            return self.public_toplevel;
        }
        if self.public_packages.first().is_some_and(|name| name == "*") {
            return true;
        }
        marker
            .package
            .name
            .as_ref()
            .is_some_and(|name| self.public_packages.iter().any(|public| public == name))
    }

    fn has_dictionary_entry(&self, marker: &Marker) -> bool {
        marker
            .package
            .name
            .as_deref()
            .is_some_and(|name| self.lookup_dictionary(name).is_some())
    }

    fn lookup_dictionary(&self, package_name: &str) -> Option<DictionaryEntry> {
        if self.no_dictionary.first().is_some_and(|name| name == "*") {
            return None;
        }
        self.custom_dictionaries
            .get(package_name)
            .cloned()
            .or_else(|| self.lookup_builtin_dictionary(package_name))
    }

    fn lookup_builtin_dictionary(&self, package_name: &str) -> Option<DictionaryEntry> {
        let module_name = format!("{package_name}.js");
        if self
            .no_dictionary
            .iter()
            .any(|disabled| disabled == &module_name)
        {
            return None;
        }
        lookup_dictionary(package_name)
    }
}

fn missing_dependency_main_warning(
    fs: &mut FsCache,
    basedir: &Path,
    alias: &str,
) -> Option<PackageWarning> {
    if alias.ends_with("/package.json") || alias.starts_with('.') || Path::new(alias).is_absolute()
    {
        return None;
    }

    let package_json = basedir
        .join("node_modules")
        .join(alias)
        .join("package.json");
    let package = fs.package_json(&package_json).ok()?.ok()?;
    if package.main.is_some() {
        return None;
    }

    Some(PackageWarning::MissingMainEntry {
        alias: alias.to_owned(),
        package_json,
    })
}

/// Walk an entrypoint and collect virtual filesystem records.
///
/// The queue is FIFO to match the JavaScript walker's deterministic output
/// ordering.
///
/// # Example
///
/// ```
/// let package = pkg_rust::PackageJson::parse("{}")
///     .map_err(|error| pkg_rust::PkgError::Resolve(error.to_string()))?;
/// let marker = pkg_rust::Marker::new(package);
/// let output = pkg_rust::walk(marker, "test/test-50-require-resolve/test-x-index.js", None, pkg_rust::WalkerParams::new())?;
/// assert!(output.contains_store("test/test-50-require-resolve/test-x-index.js", pkg_rust::StoreKind::Blob));
/// # Ok::<(), pkg_rust::PkgError>(())
/// ```
pub fn walk(
    marker: Marker,
    entrypoint: impl AsRef<Path>,
    addition: Option<PathBuf>,
    params: WalkerParams,
) -> Result<WalkOutput, PkgError> {
    walk_with_prefetch(marker, entrypoint.as_ref(), addition, params, true)
}

fn walk_with_prefetch(
    marker: Marker,
    entrypoint: &Path,
    addition: Option<PathBuf>,
    params: WalkerParams,
    prefetch: bool,
) -> Result<WalkOutput, PkgError> {
    let entrypoint = entrypoint.to_path_buf();
    let root = params
        .root
        .as_deref()
        .or_else(|| entrypoint.parent())
        .map(|root| canonicalize(root).unwrap_or_else(|| root.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."));

    let custom_dictionaries = if params.no_dictionary.first().is_some_and(|name| name == "*") {
        BTreeMap::new()
    } else {
        custom_dictionaries_from_marker(&marker)
    };
    let exclude_dev_files = params.exclude_dev_files;
    let mut state = WalkerState::new(
        root,
        params.public_toplevel,
        params.public_packages,
        params.no_dictionary,
        params.ignore,
        custom_dictionaries,
    );
    state.prefetch = prefetch;
    state.exclude_dev_files = exclude_dev_files;
    state.public_source_only = params.public_source_only;
    state.append(entrypoint, StoreKind::Blob, marker.clone());
    if let Some(addition) = addition {
        let addition = canonicalize_or_self(&mut state.fs, &addition);
        state.append(addition, StoreKind::Content, marker);
    }
    state.walk()
}

fn custom_dictionaries_from_marker(marker: &Marker) -> BTreeMap<String, DictionaryEntry> {
    let mut dictionaries = BTreeMap::new();
    let Some(pkg_config) = marker.package.pkg.as_ref() else {
        return dictionaries;
    };

    for (name, value) in &pkg_config.dictionary {
        let Ok(pkg) = serde_json::from_value::<crate::config::PkgConfig>(value.clone()) else {
            continue;
        };
        dictionaries.insert(name.clone(), DictionaryEntry::with_pkg(pkg));
    }

    dictionaries
}

fn should_retag_blob_as_content(path: &Path) -> bool {
    !is_javascript_file(path)
}

fn is_dot_node(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "node")
}

fn deploy_files(value: &Value) -> Vec<DeployFile> {
    let Value::Array(items) = value else {
        return Vec::new();
    };

    items.iter().filter_map(deploy_file).collect()
}

fn deploy_file(value: &Value) -> Option<DeployFile> {
    match value {
        Value::String(path) => Some(DeployFile {
            source: path.clone(),
            target: path.clone(),
            file_type: "file".to_owned(),
        }),
        Value::Array(items) => {
            let source = items.first().and_then(Value::as_str)?.to_owned();
            let target = items
                .get(1)
                .and_then(Value::as_str)
                .unwrap_or(&source)
                .to_owned();
            let file_type = items
                .get(2)
                .and_then(Value::as_str)
                .unwrap_or("file")
                .to_owned();
            Some(DeployFile {
                source,
                target,
                file_type,
            })
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => None,
    }
}

fn is_public_package(package: &PackageJson) -> bool {
    if package.private {
        return false;
    }

    license_text(package).as_deref().is_some_and(|license| {
        license_fragments(license)
            .iter()
            .any(|fragment| is_public_license(fragment))
    })
}

fn license_text(package: &PackageJson) -> Option<String> {
    package
        .licenses
        .as_ref()
        .or(package.license.as_ref())
        .and_then(license_value_text)
}

fn license_value_text(value: &Value) -> Option<String> {
    match value {
        Value::String(license) => Some(license.clone()),
        Value::Object(object) => object
            .get("type")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        Value::Array(items) => {
            let licenses = items
                .iter()
                .filter_map(license_value_text)
                .collect::<Vec<_>>();
            if licenses.is_empty() {
                None
            } else {
                Some(licenses.join(","))
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => None,
    }
}

fn license_fragments(license: &str) -> Vec<String> {
    let normalized = license
        .trim()
        .trim_start_matches('(')
        .trim_end_matches(')')
        .to_ascii_lowercase()
        .replace(" or ", ",")
        .replace(" and ", ",")
        .replace('/', ",");
    normalized
        .split(',')
        .map(str::trim)
        .filter(|fragment| !fragment.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn is_public_license(license: &str) -> bool {
    matches!(
        license,
        "isc"
            | "mit"
            | "apache-2.0"
            | "apache 2.0"
            | "public domain"
            | "bsd"
            | "bsd-2-clause"
            | "bsd-3-clause"
            | "wtfpl"
            | "cc-by-3.0"
            | "x11"
            | "artistic-2.0"
            | "gplv3"
            | "mpl"
            | "mplv2.0"
            | "unlicense"
            | "apache license 2.0"
            | "zlib"
            | "mpl-2.0"
            | "nasa-1.3"
            | "apache license, version 2.0"
            | "lgpl-2.1+"
            | "cc0-1.0"
    )
}

fn contained_deploy_source(fs: &mut FsCache, base_dir: &Path, source: &Path) -> Option<PathBuf> {
    let mut relative = PathBuf::new();
    for component in source.components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }

    if relative.as_os_str().is_empty() {
        return None;
    }

    let source = base_dir.join(relative);
    inside_root(fs, base_dir, &source).then_some(source)
}

fn expand_config_value(
    fs: &mut FsCache,
    value: &Value,
    base_dir: &Path,
) -> Result<Vec<PathBuf>, PkgError> {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => Ok(Vec::new()),
        Value::String(pattern) => {
            expand_config_strings(fs, std::slice::from_ref(pattern), base_dir)
        }
        Value::Array(patterns) => {
            let mut strings = Vec::new();
            for pattern in patterns {
                if let Some(pattern) = pattern.as_str() {
                    strings.push(pattern.to_owned());
                }
            }
            expand_config_strings(fs, &strings, base_dir)
        }
    }
}

fn expand_config_strings(
    fs: &mut FsCache,
    patterns: &[String],
    base_dir: &Path,
) -> Result<Vec<PathBuf>, PkgError> {
    let mut files = Vec::new();
    for pattern in patterns {
        files.extend(expand_pattern(fs, pattern, base_dir)?);
    }
    files.sort();
    files.dedup();
    Ok(files)
}

fn expand_pattern(
    fs: &mut FsCache,
    pattern: &str,
    base_dir: &Path,
) -> Result<Vec<PathBuf>, PkgError> {
    let Some(pattern) = normalized_config_pattern(pattern) else {
        // DECISION: current Rust parity fixtures only use positive package config
        // globs. Negated globby patterns need an ordered include/exclude matcher,
        // which belongs with the broader config-glob parity slice.
        return Ok(Vec::new());
    };

    if !pattern.contains('*') {
        let pattern_path = base_dir.join(pattern);
        let base_dir = canonicalize_or_self(fs, base_dir);
        return if fs.is_file(&pattern_path) {
            let file = canonicalize_or_self(fs, &pattern_path);
            if file.starts_with(&base_dir) {
                Ok(vec![file])
            } else {
                Ok(Vec::new())
            }
        } else if fs.is_dir(&pattern_path) {
            Ok(collect_files_recursive(fs, &pattern_path)?
                .into_iter()
                .filter(|file| file.starts_with(&base_dir))
                .collect())
        } else {
            Ok(Vec::new())
        };
    }

    let base_dir = canonicalize_or_self(fs, base_dir);
    let search_root = base_dir.join(static_pattern_prefix(pattern));
    let mut files = Vec::new();
    for file in collect_files_recursive(fs, &search_root)? {
        let Ok(relative) = file.strip_prefix(&base_dir) else {
            continue;
        };
        if path_pattern_matches(pattern, &path_to_slash_string(relative)) {
            files.push(file);
        }
    }
    Ok(files)
}

fn static_pattern_prefix(pattern: &str) -> PathBuf {
    let mut prefix = PathBuf::new();
    for component in pattern_components(pattern) {
        if component.contains('*') {
            break;
        }
        prefix.push(component);
    }
    prefix
}

fn path_pattern_matches(pattern: &str, candidate: &str) -> bool {
    let pattern = pattern_components(pattern);
    let candidate = pattern_components(candidate);
    path_components_match(&pattern, &candidate)
}

fn path_components_match(pattern: &[String], candidate: &[String]) -> bool {
    let Some((head, tail)) = pattern.split_first() else {
        return candidate.is_empty();
    };

    if head == "**" {
        return path_components_match(tail, candidate)
            || candidate
                .split_first()
                .is_some_and(|(_, rest)| path_components_match(pattern, rest));
    }

    candidate
        .split_first()
        .is_some_and(|(candidate_head, rest)| {
            star_pattern_matches(head, candidate_head) && path_components_match(tail, rest)
        })
}

fn pattern_components(pattern: &str) -> Vec<String> {
    pattern
        .split(['/', '\\'])
        .filter(|component| !component.is_empty() && *component != ".")
        .map(ToOwned::to_owned)
        .collect()
}

fn path_to_slash_string(path: &Path) -> String {
    let mut text = String::new();
    for component in path.components() {
        if !text.is_empty() {
            text.push('/');
        }
        text.push_str(&component.as_os_str().to_string_lossy());
    }
    text
}

fn normalized_config_pattern(pattern: &str) -> Option<&str> {
    if pattern.starts_with('!') {
        return None;
    }

    let normalized = pattern.trim_start_matches(['/', '\\']);
    Some(normalized)
}

/// Package-relative directory names (case-insensitive) whose contents
/// `--exclude-dev-files` drops from dependency `files` lists.
const DEV_DIRECTORIES: &[&str] = &[
    "test",
    "tests",
    "__tests__",
    "__mocks__",
    "example",
    "examples",
    "docs",
    ".github",
    ".circleci",
    ".vscode",
    ".idea",
];

/// Editor, lint, and CI dotfiles (case-insensitive basename prefixes).
const DEV_DOTFILE_PREFIXES: &[&str] = &[
    ".editorconfig",
    ".eslintrc",
    ".eslintignore",
    ".prettierrc",
    ".prettierignore",
    ".jshintrc",
    ".jscsrc",
    ".gitattributes",
    ".gitignore",
    ".gitmodules",
    ".npmignore",
    ".travis.yml",
    ".nycrc",
    ".mocharc",
    ".c8rc",
    ".taprc",
    ".airtap.yml",
    ".zuul.yml",
    ".coveralls.yml",
    ".codecov.yml",
];

/// Whether a package-relative path (slash-separated) is a non-runtime file
/// for `--exclude-dev-files`.
///
/// The list is deliberately conservative: TypeScript sources and declarations
/// (Node refuses to run `.ts` under `node_modules`), source maps, build info,
/// Markdown, changelogs, test/example/docs directories, and editor/CI
/// dotfiles. `package.json`, `.node` addons, and license/notice files
/// (`LICENSE`, `COPYING`, `NOTICE`, ...) are always kept.
fn is_dev_file(relative: &str) -> bool {
    let components = pattern_components(relative);
    let Some((name, directories)) = components.split_last() else {
        return false;
    };
    let name = name.to_ascii_lowercase();
    if name == "package.json" || name.ends_with(".node") {
        return false;
    }
    if directories
        .iter()
        .any(|directory| DEV_DIRECTORIES.contains(&directory.to_ascii_lowercase().as_str()))
    {
        return true;
    }
    if DEV_DOTFILE_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
    {
        return true;
    }
    let (stem, extension) = match name.split_once('.') {
        Some((stem, _)) => (stem, name.rsplit_once('.').map_or("", |(_, ext)| ext)),
        None => (name.as_str(), ""),
    };
    if matches!(
        extension,
        "ts" | "cts" | "mts" | "tsx" | "map" | "tsbuildinfo" | "md" | "markdown"
    ) {
        return true;
    }
    matches!(stem, "changelog" | "changes" | "history") && matches!(extension, "" | "txt" | "rst")
}

fn collect_files_recursive(fs: &mut FsCache, directory: &Path) -> Result<Vec<PathBuf>, PkgError> {
    let mut files = Vec::new();
    collect_files_recursive_into(fs, directory, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_files_recursive_into(
    fs: &mut FsCache,
    directory: &Path,
    files: &mut Vec<PathBuf>,
) -> Result<(), PkgError> {
    match std::fs::read_dir(directory) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|source| io_error(directory, source))?;
                let path = entry.path();
                if fs.is_file(&path) {
                    files.push(canonicalize_or_self(fs, &path));
                } else if fs.is_dir(&path) {
                    collect_files_recursive_into(fs, &path, files)?;
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(directory, error)),
    }

    Ok(())
}

fn star_pattern_matches(pattern: &str, candidate: &str) -> bool {
    if !pattern.contains('*') {
        return pattern == candidate;
    }

    let mut remainder = candidate;
    let mut parts = pattern.split('*').peekable();
    let mut first = true;

    while let Some(part) = parts.next() {
        if part.is_empty() {
            first = false;
            continue;
        }

        if first {
            let Some(next) = remainder.strip_prefix(part) else {
                return false;
            };
            remainder = next;
        } else if parts.peek().is_none() {
            return remainder.ends_with(part);
        } else {
            let Some(index) = remainder.find(part) else {
                return false;
            };
            let Some(next) = remainder.get(index + part.len()..) else {
                return false;
            };
            remainder = next;
        }

        first = false;
    }

    pattern.ends_with('*') || remainder.is_empty()
}

fn is_javascript_file(path: &Path) -> bool {
    matches!(
        path.extension().and_then(|extension| extension.to_str()),
        Some("js" | "mjs" | "cjs")
    )
}

fn strip_bom_and_shebang(source: &str) -> String {
    let without_bom = source.strip_prefix('\u{feff}').unwrap_or(source);
    if !without_bom.starts_with("#!") {
        return without_bom.to_owned();
    }

    match without_bom.find('\n') {
        Some(index) => without_bom
            .get(index + 1..)
            .map(ToOwned::to_owned)
            .unwrap_or_default(),
        None => String::new(),
    }
}

fn parse_patch_ops(value: &Value) -> Option<Vec<PatchOp>> {
    let Value::Array(items) = value else {
        return None;
    };

    let mut ops = Vec::new();
    for pair in items.chunks(2) {
        let [kind, payload] = pair else {
            continue;
        };
        let Some(payload) = payload.as_str() else {
            continue;
        };

        if let Some(from) = kind.as_str() {
            ops.push(PatchOp::Replace {
                from: from.to_owned(),
                to: payload.to_owned(),
            });
            continue;
        }

        if let Some(action) = kind
            .as_object()
            .and_then(|object| object.get("do"))
            .and_then(Value::as_str)
        {
            match action {
                "erase" => ops.push(PatchOp::Erase(payload.to_owned())),
                "prepend" => ops.push(PatchOp::Prepend(payload.to_owned())),
                "append" => ops.push(PatchOp::Append(payload.to_owned())),
                _ => {}
            }
        }
    }

    Some(ops)
}

fn apply_patch_ops(body: &mut String, patch: &[PatchOp]) {
    for op in patch {
        match op {
            PatchOp::Replace { from, to } => {
                *body = body.replace(from, to);
            }
            PatchOp::Erase(replacement) => {
                *body = replacement.clone();
            }
            PatchOp::Prepend(prefix) => {
                body.insert_str(0, prefix);
            }
            PatchOp::Append(suffix) => {
                body.push_str(suffix);
            }
        }
    }
}

fn canonicalize(path: &Path) -> Option<PathBuf> {
    path.canonicalize().ok()
}

fn canonicalize_or_self(fs: &mut FsCache, path: &Path) -> PathBuf {
    fs.canonicalize(path).unwrap_or_else(|| path.to_path_buf())
}

fn normalize_symlink_path(fs: &mut FsCache, path: &Path) -> PathBuf {
    let Some(parent) = path.parent() else {
        return path.to_path_buf();
    };
    let Some(name) = path.file_name() else {
        return path.to_path_buf();
    };
    fs.canonicalize(parent)
        .map(|parent| parent.join(name))
        .unwrap_or_else(|| path.to_path_buf())
}

fn canonicalize_or_join(fs: &mut FsCache, parent: &Path, alias: &str) -> PathBuf {
    let joined = parent.join(alias);
    fs.canonicalize(&joined).unwrap_or(joined)
}

fn read_to_string(path: &Path) -> Result<String, PkgError> {
    fs::read_to_string(path).map_err(|source| io_error(path, source))
}

fn package_marker_for_file(
    fs: &mut FsCache,
    file: &Path,
    current_marker: &Marker,
    root: &Path,
) -> Result<Option<Marker>, PkgError> {
    let current_package_path = current_marker
        .package_path
        .as_deref()
        .map(|path| canonicalize_or_self(fs, path));
    let Some(package_path) = file
        .parent()
        .and_then(|directory| fs.nearest_package_json(directory))
    else {
        return Ok(None);
    };
    let package_path = canonicalize_or_self(fs, &package_path);
    // DECISION: Local packages need their package.json for runtime main
    // resolution, but marker discovery stays bounded to the active walk
    // root so host ancestor packages do not leak into the bundle.
    if !inside_root(fs, root, &package_path) {
        return Ok(None);
    }
    if current_package_path.as_ref() == Some(&package_path) {
        return Ok(None);
    }
    let package = fs
        .package_json(&package_path)
        .map_err(|source| io_error(&package_path, source))?
        .map_err(package_error_message)?;
    Ok(Some(Marker::dependency(package, package_path)))
}

fn io_error(path: &Path, source: std::io::Error) -> PkgError {
    PkgError::Io {
        path: path.display().to_string(),
        source,
    }
}

fn package_error(error: PackageJsonError) -> PkgError {
    package_error_message(error.to_string())
}

fn package_error_message(message: String) -> PkgError {
    PkgError::Resolve(format!("package marker parse failed: {message}"))
}

fn inside_root(fs: &mut FsCache, root: &Path, path: &Path) -> bool {
    let path = canonicalize_or_self(fs, path);
    path == root || path.starts_with(root)
}

fn is_node_builtin(alias: &str) -> bool {
    let alias = alias.strip_prefix("node:").unwrap_or(alias);
    if matches!(
        alias,
        "assert/strict"
            | "dns/promises"
            | "fs/promises"
            | "readline/promises"
            | "stream/consumers"
            | "stream/promises"
            | "stream/web"
            | "timers/promises"
    ) {
        return true;
    }
    if alias.contains('/') {
        return false;
    }

    matches!(
        alias,
        "assert"
            | "async_hooks"
            | "buffer"
            | "child_process"
            | "cluster"
            | "console"
            | "constants"
            | "crypto"
            | "dgram"
            | "dns"
            | "domain"
            | "events"
            | "fs"
            | "http"
            | "http2"
            | "https"
            | "module"
            | "net"
            | "os"
            | "path"
            | "perf_hooks"
            | "process"
            | "punycode"
            | "querystring"
            | "readline"
            | "repl"
            | "stream"
            | "string_decoder"
            | "timers"
            | "tls"
            | "tty"
            | "url"
            | "util"
            | "v8"
            | "vm"
            | "worker_threads"
            | "zlib"
    )
}

#[cfg(unix)]
fn file_mode(metadata: &fs::Metadata) -> u32 {
    use std::os::unix::fs::MetadataExt;

    metadata.mode()
}

#[cfg(not(unix))]
fn file_mode(_metadata: &fs::Metadata) -> u32 {
    0
}

#[cfg(unix)]
fn is_socket(metadata: &fs::Metadata) -> bool {
    use std::os::unix::fs::FileTypeExt;

    metadata.file_type().is_socket()
}

#[cfg(not(unix))]
fn is_socket(_metadata: &fs::Metadata) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::{Marker, WalkOutput, WalkerParams, is_dev_file, walk_with_prefetch};
    use crate::config::PackageJson;
    use std::path::{Path, PathBuf};

    type TestResult = Result<(), Box<dyn std::error::Error>>;
    type WalkResult = Result<WalkOutput, String>;

    fn walk_both(
        marker: &Marker,
        entrypoint: &Path,
        params: &WalkerParams,
    ) -> (WalkResult, WalkResult) {
        let run = |prefetch| {
            walk_with_prefetch(marker.clone(), entrypoint, None, params.clone(), prefetch)
                .map_err(|error| error.to_string())
        };
        (run(false), run(true))
    }

    /// Parallel prefetching must not change records, symlinks, task order,
    /// warnings, or errors on any repository fixture.
    #[test]
    fn prefetch_matches_sequential_walk_on_fixtures() -> TestResult {
        // The sequential walk parses on the calling thread; unoptimized swc
        // needs more than the default 2 MiB test-thread stack.
        std::thread::Builder::new()
            .stack_size(64 * 1024 * 1024)
            .spawn(|| compare_fixture_walks().map_err(|error| error.to_string()))?
            .join()
            .map_err(|_| "fixture walk thread panicked")??;
        Ok(())
    }

    fn compare_fixture_walks() -> TestResult {
        let mut entrypoints: Vec<PathBuf> = Vec::new();
        for fixture in std::fs::read_dir("test")? {
            let fixture = fixture?.path();
            if !fixture.is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(&fixture)? {
                let path = entry?.path();
                if path.extension().is_some_and(|extension| extension == "js") {
                    entrypoints.push(path);
                }
            }
        }
        entrypoints.sort();
        assert!(entrypoints.len() > 20, "expected repository fixtures");

        for entrypoint in &entrypoints {
            let package_json = entrypoint.with_file_name("package.json");
            let marker = match std::fs::read_to_string(&package_json)
                .ok()
                .and_then(|body| PackageJson::parse(&body).ok())
            {
                Some(package) => Marker::with_package_path(package, package_json),
                None => Marker::new(PackageJson::parse("{}")?),
            };
            for params in [
                WalkerParams::new(),
                WalkerParams::new()
                    .with_public_toplevel(true)
                    .with_public_packages(["*"]),
            ] {
                let (sequential, prefetched) = walk_both(&marker, entrypoint, &params);
                assert_eq!(sequential, prefetched, "{}", entrypoint.display());
            }
        }
        Ok(())
    }

    /// A dependency's `pkg.patches` is registered when its package marker
    /// activates, which can happen after the patched file was prefetched; the
    /// stale prefetch must be discarded so the patch still applies.
    #[test]
    fn prefetched_blob_honors_patches_registered_later() -> TestResult {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let dep = root.join("node_modules/dep");
        std::fs::create_dir_all(&dep)?;
        std::fs::write(root.join("index.js"), "require('dep');\n")?;
        std::fs::write(
            dep.join("package.json"),
            r#"{"name":"dep","main":"index.js","pkg":{"patches":{"index.js":["ORIGINAL","PATCHED"]}}}"#,
        )?;
        std::fs::write(dep.join("index.js"), "module.exports = 'ORIGINAL';\n")?;

        let marker = Marker::new(PackageJson::parse("{}")?);
        let params = WalkerParams::new().with_root(&root);
        let (sequential, prefetched) = walk_both(&marker, &root.join("index.js"), &params);
        assert_eq!(sequential, prefetched);
        let output = prefetched?;
        let body = output
            .record(dep.join("index.js"))
            .and_then(|record| record.body.clone())
            .ok_or("dependency body missing")?;
        assert!(String::from_utf8(body)?.contains("PATCHED"));
        Ok(())
    }

    #[test]
    fn dev_file_matcher_drops_non_runtime_files() {
        for path in [
            "index.d.ts",
            "types/index.d.cts",
            "types/index.d.mts",
            "types/index.d.ts.map",
            "dist/axios.min.js.map",
            "src/index.ts",
            "src/util.mts",
            "src/view.tsx",
            "tsconfig.tsbuildinfo",
            "README.md",
            "docs/guide.markdown",
            "CHANGELOG",
            "History.txt",
            "CHANGES.rst",
            "test/index.js",
            "lib/tests/fixture.json",
            "__tests__/a.js",
            "__mocks__/fs.js",
            "Examples/demo.js",
            "docs/api.html",
            ".github/workflows/ci.yml",
            ".eslintrc.json",
            ".npmignore",
            ".travis.yml",
            ".editorconfig",
        ] {
            assert!(is_dev_file(path), "{path} should be a dev file");
        }
    }

    #[test]
    fn dev_file_matcher_keeps_runtime_files() {
        for path in [
            "index.js",
            "lib/history.js",
            "lib/changes.js",
            "dist/cjs/index.cjs",
            "esm/index.mjs",
            "schemas/plugin.json",
            "locale/de.js",
            "testing/index.js",
            "lib/testUtils.js",
            "LICENSE",
            "LICENSE.txt",
            "NOTICE.txt",
            "COPYING",
            "package.json",
            "test/package.json",
            "build/Release/addon.node",
            "test/addon.node",
            "data/words.txt",
            "templates/page.html",
            ".babelrc",
            "",
        ] {
            assert!(!is_dev_file(path), "{path} should be kept");
        }
    }
}
