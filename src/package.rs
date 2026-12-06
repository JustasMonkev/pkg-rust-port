use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::cli::PackagePlan;
use crate::error::PkgError;
use crate::fsx::plus_x;
use crate::macho::{patch_macho_executable_file, sign_macho_executable};
use crate::pack::pack;
use crate::produce::{
    NativeAddonOptions, ProducedExecutable, ProducerBuildOptions,
    write_executable_image_with_fabricator_diagnostics,
};
use crate::refine::refine_walked_with_snapshot_base;
use crate::target::{Arch, NodeTarget, Platform};
use crate::walk::{PackageWarning, WalkerParams, walk};

/// Target binary data plus optional cache path metadata.
///
/// Providers that read binaries from disk should preserve the path so later
/// stages can use the same executable for target-specific bytecode generation.
/// In-memory test providers can return bytes without a path.
///
/// # Example
///
/// ```
/// let artifact = pkg_rust::TargetBinary::from_bytes(vec![1, 2, 3]);
/// assert_eq!(artifact.bytes(), &[1, 2, 3]);
/// assert!(artifact.path().is_none());
/// ```
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetBinary {
    bytes: Vec<u8>,
    path: Option<PathBuf>,
}

impl TargetBinary {
    /// Build an in-memory target binary artifact.
    #[must_use]
    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        Self { bytes, path: None }
    }

    /// Attach a filesystem path to this target binary artifact.
    #[must_use]
    pub fn with_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.path = Some(path.into());
        self
    }

    /// Return the executable bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Return the cache path when the provider read this binary from disk.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn into_parts(self) -> (Vec<u8>, Option<PathBuf>) {
        (self.bytes, self.path)
    }
}

/// Supplies target binary bytes for packaging.
///
/// Real CLI orchestration will use a cache/fetch-backed implementation. Tests
/// can provide deterministic in-memory binaries with producer placeholders.
pub trait TargetBinaryProvider {
    /// Return target binary bytes for the requested target.
    fn binary_for(&self, target: &NodeTarget) -> Result<Vec<u8>, PkgError>;

    /// Return target binary bytes with optional filesystem path metadata.
    ///
    /// Implementers that only have bytes can rely on this default method.
    fn binary_artifact_for(&self, target: &NodeTarget) -> Result<TargetBinary, PkgError> {
        self.binary_for(target).map(TargetBinary::from_bytes)
    }
}

/// One executable artifact produced from a package plan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProducedOutput {
    /// Target that was produced.
    pub target: NodeTarget,
    /// Output path written on disk.
    pub output: PathBuf,
    /// Produced image and layout metadata.
    pub image: ProducedExecutable,
}

/// Result of building all outputs in a package plan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PackageBuild {
    /// Outputs in plan order.
    pub outputs: Vec<ProducedOutput>,
    /// Non-fatal warnings encountered while producing outputs.
    pub warnings: Vec<PackageWarning>,
}

/// Build package outputs using an explicit target binary provider.
///
/// # Example
///
/// ```
/// struct StubBinary;
///
/// impl pkg_rust::TargetBinaryProvider for StubBinary {
///     fn binary_for(&self, _target: &pkg_rust::NodeTarget) -> Result<Vec<u8>, pkg_rust::PkgError> {
///         let mut binary = Vec::from([b'\0']);
///         for _index in 0..20 {
///             binary.extend_from_slice(b"// BAKERY ");
///         }
///         binary.extend_from_slice(
///             b"// PAYLOAD_POSITION //// PAYLOAD_SIZE //// PRELUDE_POSITION //// PRELUDE_SIZE //",
///         );
///         Ok(binary)
///     }
/// }
///
/// let output = std::env::temp_dir().join(format!("pkg-rust-build-{}", std::process::id()));
/// let output_text = output
///     .to_str()
///     .ok_or_else(|| pkg_rust::PkgError::Cli("non-utf8 temp path".to_owned()))?;
/// let plan = pkg_rust::plan_package([
///     "--target",
///     "linux",
///     "--output",
///     output_text,
///     "test/test-50-require-resolve/test-x-index.js",
/// ])?;
/// let build = pkg_rust::build_package_with_provider(
///     &plan,
///     &StubBinary,
///     &pkg_rust::prelude_template(false),
/// )?;
/// assert_eq!(build.outputs.len(), 1);
/// let _ = std::fs::remove_file(output);
/// # Ok::<(), pkg_rust::PkgError>(())
/// ```
pub fn build_package_with_provider(
    plan: &PackagePlan,
    provider: &impl TargetBinaryProvider,
    prelude_template: &str,
) -> Result<PackageBuild, PkgError> {
    let mut outputs = Vec::new();
    let mut warnings = Vec::new();

    for planned in &plan.outputs {
        let binary = provider.binary_artifact_for(&planned.target)?;
        let (binary_bytes, binary_path) = binary.into_parts();
        let fabricator = resolve_fabricator_binary(
            plan,
            &planned.target,
            provider,
            &binary_bytes,
            binary_path.as_deref(),
        )?;
        let native_addons =
            native_addon_options(plan.native_build, &planned.target, binary_path.as_deref());
        let walked = walk(
            plan.marker.clone(),
            &plan.entrypoint,
            plan.addition.clone(),
            WalkerParams::new()
                .with_root(&plan.root)
                .with_public_toplevel(plan.public_toplevel)
                .with_public_packages(plan.public_packages.clone())
                .with_public_source_only(plan.public_source_only)
                .with_no_dictionary(plan.no_dictionary.clone())
                .with_ignore(plan.ignore.clone())
                .with_exclude_dev_files(plan.exclude_dev_files),
        )?;
        let output_warnings = walked.warnings.clone();
        warnings.extend(output_warnings.clone());
        let refined = refine_walked_with_snapshot_base(
            walked,
            &plan.entrypoint,
            &plan.snapshot_base,
            planned.path_style,
        );
        let packed = pack(refined, plan.bytecode)?;
        prepare_output_path(&planned.output)?;
        let produced = write_executable_image_with_fabricator_diagnostics(
            &planned.output,
            binary_bytes,
            packed,
            prelude_template,
            ProducerBuildOptions {
                compression: crate::compress::PayloadCodec::new(
                    plan.compression,
                    plan.compression_level,
                )
                .map_err(|error| PkgError::Cli(error.to_string()))?,
                style: planned.path_style,
                bakery: bakery_from_bakes(&plan.bakes),
                bakes: &plan.bakes,
                fabricator_path: fabricator.as_ref().map(FabricatorBinary::as_path),
                fallback_to_source: plan.fallback_to_source,
                native_addons,
            },
        )?;
        let image = produced.executable;
        warnings.extend(produced.warnings);
        if planned.target.platform != Platform::Win {
            if plan.signature && planned.target.platform == Platform::Macos {
                patch_macho_executable_file(&planned.output)?;
                if let Err(error) = sign_macho_executable(&planned.output)
                    && planned.target.arch == Arch::Arm64
                {
                    warnings.push(PackageWarning::MacosSignature {
                        output: planned.output.clone(),
                        message: error.to_string(),
                    });
                }
            }
            plus_x(&planned.output)?;
        }
        copy_deploy_files(&output_warnings, &planned.output)?;
        outputs.push(ProducedOutput {
            target: planned.target.clone(),
            output: planned.output.clone(),
            image,
        });
    }

    Ok(PackageBuild { outputs, warnings })
}

fn copy_deploy_files(warnings: &[PackageWarning], output: &Path) -> Result<(), PkgError> {
    let output_dir = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let output_dir = fs::canonicalize(output_dir).map_err(|source| PkgError::Io {
        path: output_dir.display().to_string(),
        source,
    })?;
    for warning in warnings {
        let PackageWarning::DeployFile { source, target, .. } = warning else {
            continue;
        };
        // Deploy-file targets come from package metadata, which may be
        // attacker-controlled (for example a dependency's `pkg.deployFiles`).
        // Contain the target inside the output directory so an absolute path or
        // `..` traversal cannot write or overwrite files elsewhere.
        let Some(target) = contained_deploy_target(&output_dir, target) else {
            continue;
        };
        let source_root = if source.is_dir() {
            source.as_path()
        } else {
            source.parent().unwrap_or_else(|| Path::new("."))
        };
        let source_root = match fs::canonicalize(source_root) {
            Ok(path) => path,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(PkgError::Io {
                    path: source_root.display().to_string(),
                    source: error,
                });
            }
        };
        copy_deploy_path(
            source,
            &target,
            &source_root,
            &output_dir,
            &mut BTreeSet::new(),
        )?;
    }
    Ok(())
}

/// Resolve a deploy-file target strictly inside `output_dir`.
///
/// Returns `None` (skipping the deploy file) when the target is absolute, has a
/// drive/UNC prefix, or contains a `..` component, so package metadata can never
/// escape the output directory.
fn contained_deploy_target(output_dir: &Path, target: &Path) -> Option<PathBuf> {
    let mut relative = PathBuf::new();
    for component in target.components() {
        match component {
            Component::Normal(part) => relative.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }

    if relative.as_os_str().is_empty() {
        return None;
    }

    Some(output_dir.join(relative))
}

fn resolve_safe_deploy_target(
    output_dir: &Path,
    target: &Path,
) -> Result<Option<PathBuf>, PkgError> {
    // Check the leaf and nearest existing ancestor before creating anything.
    // symlink_metadata also detects dangling links, which must not be followed.
    for ancestor in target.ancestors() {
        match fs::symlink_metadata(ancestor) {
            Ok(_) => {
                return Ok(fs::canonicalize(ancestor)
                    .ok()
                    .filter(|path| path.starts_with(output_dir))
                    .map(|_| target.to_path_buf()));
            }
            Err(source) if source.kind() == std::io::ErrorKind::NotFound => continue,
            Err(source) => {
                return Err(PkgError::Io {
                    path: ancestor.display().to_string(),
                    source,
                });
            }
        }
    }
    Ok(None)
}

fn copy_deploy_path(
    source: &Path,
    target: &Path,
    source_root: &Path,
    output_dir: &Path,
    ancestors: &mut BTreeSet<PathBuf>,
) -> Result<(), PkgError> {
    let metadata = match fs::metadata(source) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(PkgError::Io {
                path: source.display().to_string(),
                source: error,
            });
        }
    };
    let real_source = fs::canonicalize(source).map_err(|error| PkgError::Io {
        path: source.display().to_string(),
        source: error,
    })?;
    if !real_source.starts_with(source_root) || ancestors.contains(&real_source) {
        return Ok(());
    }
    let Some(target) = resolve_safe_deploy_target(output_dir, target)? else {
        return Ok(());
    };

    if metadata.is_file() {
        copy_deploy_file(source, &target, &metadata)?;
    } else if metadata.is_dir() {
        ancestors.insert(real_source.clone());
        let result = copy_deploy_directory(source, &target, source_root, output_dir, ancestors);
        ancestors.remove(&real_source);
        result?;
    }
    Ok(())
}

fn copy_deploy_directory(
    source: &Path,
    target: &Path,
    source_root: &Path,
    output_dir: &Path,
    ancestors: &mut BTreeSet<PathBuf>,
) -> Result<(), PkgError> {
    fs::create_dir_all(target).map_err(|source| PkgError::Io {
        path: target.display().to_string(),
        source,
    })?;
    let mut entries = fs::read_dir(source)
        .map_err(|source_error| PkgError::Io {
            path: source.display().to_string(),
            source: source_error,
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source_error| PkgError::Io {
            path: source.display().to_string(),
            source: source_error,
        })?;
    entries.sort_by_key(std::fs::DirEntry::path);

    for entry in entries {
        let source_path = entry.path();
        let target_path = target.join(entry.file_name());
        copy_deploy_path(
            &source_path,
            &target_path,
            source_root,
            output_dir,
            ancestors,
        )?;
    }
    Ok(())
}

fn copy_deploy_file(source: &Path, target: &Path, metadata: &fs::Metadata) -> Result<(), PkgError> {
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|source_error| PkgError::Io {
            path: parent.display().to_string(),
            source: source_error,
        })?;
    }
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let temp = tempfile::NamedTempFile::new_in(parent).map_err(|source| PkgError::Io {
        path: parent.display().to_string(),
        source,
    })?;
    fs::copy(source, temp.path()).map_err(|source_error| PkgError::Io {
        path: temp.path().display().to_string(),
        source: source_error,
    })?;
    fs::set_permissions(temp.path(), metadata.permissions()).map_err(|source_error| {
        PkgError::Io {
            path: temp.path().display().to_string(),
            source: source_error,
        }
    })?;
    temp.persist(target).map_err(|error| PkgError::Io {
        path: target.display().to_string(),
        source: error.error,
    })?;
    Ok(())
}

fn bakery_from_bakes(bakes: &[String]) -> Vec<u8> {
    let mut bakery = Vec::new();
    if bakes.is_empty() {
        return bakery;
    }

    for bake in bakes {
        bakery.extend_from_slice(bake.as_bytes());
        bakery.push(0);
    }
    bakery.push(0);
    bakery
}

/// Compute the fabricator target for an output target.
///
/// This mirrors pkg's `fabricatorForTarget`: V8 cached data is platform
/// independent, so bytecode is produced by running a Node binary built for the
/// build host's platform while keeping the output target's node range and
/// architecture. The target's own platform binary (for example a Windows `.exe`)
/// may not run on the build host, so it is never used as the fabricator.
#[must_use]
pub fn fabricator_for_target(target: &NodeTarget) -> NodeTarget {
    let host_platform = Platform::host();
    let host_arch = Arch::host();
    let platform = if host_arch != target.arch
        && matches!(host_platform, Platform::Linux | Platform::Alpine)
    {
        // linuxstatic can generate bytecode for a different arch with a simple
        // QEMU configuration instead of an entire sysroot.
        Platform::LinuxStatic
    } else {
        host_platform
    };
    NodeTarget {
        node_range: target.node_range.clone(),
        platform,
        arch: target.arch,
        // The fabricator binary is always fetched, never force-built: pkg's
        // `fabricatorForTarget` returns no `forceBuild`, and its cache lookup
        // for the fabricator does not carry it. Only the output base binary
        // honors `--build`.
        force_build: false,
    }
}

/// Resolve the Node binary used to fabricate bytecode for an output target.
///
/// When bytecode is disabled there is no fabricator. Otherwise the fabricator
/// binary is fetched through the provider for the host-platform fabricator
/// target and prepared (signed on macOS, made executable elsewhere) exactly
/// like the JS CLI does before producing bytecode. Providers that expose only
/// in-memory bytes without a runnable absolute path yield no fabricator, so
/// blob stripes fail closed and are reported as warnings rather than resolving
/// a `node` shim through `PATH`.
fn resolve_fabricator_binary(
    plan: &PackagePlan,
    target: &NodeTarget,
    provider: &impl TargetBinaryProvider,
    output_binary: &[u8],
    output_binary_path: Option<&Path>,
) -> Result<Option<FabricatorBinary>, PkgError> {
    if !plan.bytecode {
        return Ok(None);
    }

    let fabricator_target = fabricator_for_target(target);
    let fabricator = provider.binary_artifact_for(&fabricator_target)?;
    let (fabricator_bytes, fabricator_path) = fabricator.into_parts();

    // Only spawn the fetched binary when it is a real executable on disk.
    // In-memory providers expose placeholder bytes and metadata-only paths, so
    // they yield no fabricator and the blob stripe fails closed downstream.
    match fabricator_path {
        Some(path) if looks_like_executable(&fabricator_bytes) => {
            prepare_fabricator_binary(&path, fabricator_target.platform).map(Some)
        }
        _ => Ok(
            runnable_fabricator_path(output_binary, output_binary_path).map(|path| {
                FabricatorBinary {
                    path,
                    temporary: false,
                }
            }),
        ),
    }
}

/// A host-runnable fabricator binary. Temporary copies (the per-build ad-hoc
/// signed macOS copy) are deleted on drop so they never accumulate in the
/// shared cache directory; non-temporary paths point at cache or output
/// artifacts that must outlive the build.
struct FabricatorBinary {
    path: PathBuf,
    temporary: bool,
}

impl FabricatorBinary {
    fn as_path(&self) -> &Path {
        &self.path
    }
}

impl Drop for FabricatorBinary {
    fn drop(&mut self) {
        if self.temporary {
            let _ignored = fs::remove_file(&self.path);
        }
    }
}

/// Prepare a fetched fabricator binary so the host can run it for bytecode.
fn prepare_fabricator_binary(
    path: &Path,
    platform: Platform,
) -> Result<FabricatorBinary, PkgError> {
    let path = fs::canonicalize(path).map_err(|source| PkgError::Io {
        path: path.display().to_string(),
        source,
    })?;
    if platform == Platform::Macos {
        // macOS mandates signed executables, so ad-hoc sign a copy of the base
        // binary and fabricate bytecode with the signed copy.
        let signed = signed_fabricator_path(&path);
        let _ignored = fs::remove_file(&signed);
        let fabricator = FabricatorBinary {
            path: signed,
            temporary: true,
        };
        fs::copy(path, fabricator.as_path()).map_err(|source| PkgError::Io {
            path: fabricator.path.display().to_string(),
            source,
        })?;
        sign_macho_executable(fabricator.as_path())?;
        plus_x(fabricator.as_path())?;
        return Ok(fabricator);
    }

    if platform != Platform::Win {
        plus_x(&path)?;
    }
    Ok(FabricatorBinary {
        path,
        temporary: false,
    })
}

fn signed_fabricator_path(path: &Path) -> PathBuf {
    // Use a per-process, per-call suffix so concurrent builds sharing a cache do
    // not sign or remove the same `-signed` file out from under each other.
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nonce = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut signed = path.as_os_str().to_os_string();
    signed.push(format!("-signed-{}-{nonce}", std::process::id()));
    PathBuf::from(signed)
}

fn runnable_fabricator_path(binary: &[u8], path: Option<&Path>) -> Option<PathBuf> {
    if !looks_like_executable(binary) {
        return None;
    }

    let path = path?;
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        // Resolve to an absolute path so fabrication never depends on the
        // ambient PATH; drop the candidate if it cannot be canonicalized.
        path.canonicalize().ok()
    }
}

fn native_addon_options(
    native_build: bool,
    target: &NodeTarget,
    binary_path: Option<&Path>,
) -> NativeAddonOptions {
    if !native_build {
        return NativeAddonOptions::default();
    }

    NativeAddonOptions {
        platform: Some(target.platform.to_string()),
        install_platform: Some(prebuild_platform(target.platform).to_owned()),
        arch: Some(target.arch.to_string()),
        node_version: binary_path.and_then(node_version_from_binary_path),
        prebuild_install: prebuild_install_path(),
    }
}

fn prebuild_platform(platform: Platform) -> &'static str {
    match platform {
        Platform::Macos => "darwin",
        Platform::Win => "win32",
        Platform::Alpine | Platform::Linux | Platform::LinuxStatic => "linux",
        Platform::Freebsd => "freebsd",
    }
}

fn prebuild_install_path() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("PKG_PREBUILD_INSTALL").filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(path));
    }

    source_tree_prebuild_install()
        .or_else(|| local_prebuild_install().filter(|path| path.is_file()))
        .or_else(|| find_on_path("prebuild-install"))
}

fn source_tree_prebuild_install() -> Option<PathBuf> {
    let candidate = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("node_modules")
        .join(".bin")
        .join(executable_name("prebuild-install"));
    candidate.is_file().then_some(candidate)
}

fn local_prebuild_install() -> Option<PathBuf> {
    Some(
        PathBuf::from("node_modules")
            .join(".bin")
            .join(executable_name("prebuild-install")),
    )
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|path| path.join(executable_name(name)))
        .find(|candidate| candidate.is_file())
}

#[cfg(windows)]
fn executable_name(name: &str) -> String {
    format!("{name}.cmd")
}

#[cfg(not(windows))]
fn executable_name(name: &str) -> String {
    name.to_owned()
}

fn node_version_from_binary_path(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    name.split('-')
        .find(|part| node_version_token(part))
        .map(ToOwned::to_owned)
}

fn node_version_token(value: &str) -> bool {
    let Some(version) = value.strip_prefix('v') else {
        return false;
    };
    let mut parts = version.split('.');
    let Some(major) = parts.next() else {
        return false;
    };
    let Some(minor) = parts.next() else {
        return false;
    };
    let Some(patch) = parts.next() else {
        return false;
    };
    parts.next().is_none()
        && !major.is_empty()
        && !minor.is_empty()
        && !patch.is_empty()
        && major.chars().all(|character| character.is_ascii_digit())
        && minor.chars().all(|character| character.is_ascii_digit())
        && patch.chars().all(|character| character.is_ascii_digit())
}

fn looks_like_executable(binary: &[u8]) -> bool {
    binary.starts_with(b"#!")
        || binary.starts_with(b"\x7fELF")
        || binary.starts_with(b"MZ")
        || binary.starts_with(&[0xcf, 0xfa, 0xed, 0xfe])
        || binary.starts_with(&[0xfe, 0xed, 0xfa, 0xcf])
        || binary.starts_with(&[0xca, 0xfe, 0xba, 0xbe])
        || binary.starts_with(&[0xca, 0xfe, 0xba, 0xbf])
}

fn prepare_output_path(output: &Path) -> Result<(), PkgError> {
    match fs::metadata(output) {
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(PkgError::Cli(
            "Refusing to overwrite non-file output".to_owned(),
        )),
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {
            if let Some(parent) = output.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent).map_err(|source| PkgError::Io {
                    path: parent.display().to_string(),
                    source,
                })?;
            }
            Ok(())
        }
        Err(source) => Err(PkgError::Io {
            path: output.display().to_string(),
            source,
        }),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn deploy_copy_checks_leaf_and_recursive_targets_before_creating_directories()
    -> Result<(), Box<dyn std::error::Error>> {
        let root =
            std::env::temp_dir().join(format!("pkg-rust-deploy-links-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dist = root.join("dist");
        let outside = root.join("outside");
        fs::create_dir_all(&dist)?;
        fs::create_dir_all(&outside)?;
        fs::create_dir_all(root.join("source/nested"))?;
        fs::create_dir_all(root.join("source/empty"))?;
        fs::write(root.join("source/nested/data"), b"payload")?;
        fs::write(outside.join("victim"), b"keep")?;
        symlink(&outside, root.join("source/escape"))?;
        symlink(root.join("source"), root.join("source/cycle"))?;
        symlink(root.join("source/nested"), root.join("source/alias"))?;
        symlink(outside.join("victim"), dist.join("leaf"))?;
        fs::hard_link(outside.join("victim"), dist.join("hardlink"))?;
        symlink(outside.join("missing"), dist.join("dangling"))?;
        symlink(&outside, dist.join("parent"))?;
        fs::create_dir_all(dist.join("tree"))?;
        symlink(&outside, dist.join("tree/nested"))?;
        let warnings = [
            ("source/nested/data", "leaf"),
            ("source/nested/data", "hardlink"),
            ("source/nested/data", "dangling"),
            ("source/nested/data", "parent/new/data"),
            ("source", "tree"),
            ("source", "safe"),
        ]
        .map(|(source, target)| PackageWarning::DeployFile {
            file_type: "file".to_owned(),
            source: root.join(source),
            target: target.into(),
        });

        copy_deploy_files(&warnings, &dist.join("app"))?;

        assert_eq!(fs::read(outside.join("victim"))?, b"keep");
        assert_eq!(fs::read(dist.join("hardlink"))?, b"payload");
        assert!(!outside.join("missing").exists());
        assert!(!outside.join("new").exists());
        assert!(!outside.join("data").exists());
        assert_eq!(fs::read(dist.join("safe/nested/data"))?, b"payload");
        assert_eq!(fs::read(dist.join("safe/alias/data"))?, b"payload");
        assert!(dist.join("safe/empty").is_dir());
        assert!(!dist.join("safe/cycle").exists());
        assert!(!dist.join("safe/escape").exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn relative_fabricator_cache_path_becomes_absolute() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::NamedTempFile::new_in(".")?;
        let relative = Path::new(temp.path().file_name().ok_or("missing filename")?);
        let fabricator = prepare_fabricator_binary(relative, Platform::Linux)?;
        assert!(fabricator.as_path().is_absolute());
        assert_eq!(fabricator.as_path(), temp.path().canonicalize()?);
        Ok(())
    }
}
