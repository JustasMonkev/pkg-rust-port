use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::common::{PathStyle, StoreKind, snapshotify};
use crate::compress::Compression as PayloadCompression;
use crate::error::PkgError;
use crate::fabricate::{FabricateRequest, FabricatorPool};
use crate::pack::{PackedOutput, Stripe};
use crate::walk::PackageWarning;

const PAYLOAD_POSITION_PLACEHOLDER: &str = "// PAYLOAD_POSITION //";
const PAYLOAD_SIZE_PLACEHOLDER: &str = "// PAYLOAD_SIZE //";
const PRELUDE_POSITION_PLACEHOLDER: &str = "// PRELUDE_POSITION //";
const PRELUDE_SIZE_PLACEHOLDER: &str = "// PRELUDE_SIZE //";
/// Byte range for one store inside the payload.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PayloadPointer {
    /// Offset from the start of the payload.
    pub offset: u64,
    /// Number of bytes stored for this entry.
    pub size: u64,
}

/// Producer-stage manifest before executable placeholder injection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProducerManifest {
    /// Snapshotified entrypoint path.
    pub entrypoint: String,
    /// Snapshotified symlink map.
    pub symlinks: BTreeMap<String, String>,
    /// Virtual filesystem dictionary: snapshot path -> store index -> payload pointer.
    pub vfs: BTreeMap<String, BTreeMap<u8, PayloadPointer>>,
    /// Dictionary used to compress VFS path components.
    pub path_dictionary: BTreeMap<String, String>,
    /// Total payload size after per-stripe compression.
    pub payload_size: u64,
    /// Compression mode for payload entries.
    pub compression: PayloadCompression,
}

/// Produced executable image and layout metadata.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProducedExecutable {
    /// Final executable bytes.
    pub bytes: Vec<u8>,
    /// Producer manifest used to render the prelude.
    pub manifest: ProducerManifest,
    /// Byte offset where the payload starts.
    pub payload_position: u64,
    /// Byte offset where the prelude starts.
    pub prelude_position: u64,
    /// Rendered prelude byte size.
    pub prelude_size: u64,
}

/// One placeholder discovered in a target binary.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Placeholder {
    /// Byte position of the placeholder.
    pub position: usize,
    /// Placeholder byte length.
    pub size: usize,
    padder: u8,
}

/// Placeholder locations required for executable metadata injection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlaceholderSet {
    /// Bakery argument placeholder.
    pub bakery: Option<Placeholder>,
    /// Payload position placeholder.
    pub payload_position: Option<Placeholder>,
    /// Payload size placeholder.
    pub payload_size: Option<Placeholder>,
    /// Prelude position placeholder.
    pub prelude_position: Option<Placeholder>,
    /// Prelude size placeholder.
    pub prelude_size: Option<Placeholder>,
}

/// Values written into executable placeholders after payload/prelude layout.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PlaceholderValues {
    /// Encoded bakery arguments.
    pub bakery: Vec<u8>,
    /// Payload start offset in the executable.
    pub payload_position: u64,
    /// Payload byte length.
    pub payload_size: u64,
    /// Prelude start offset in the executable.
    pub prelude_position: u64,
    /// Prelude byte length.
    pub prelude_size: u64,
}

/// Build the producer manifest for uncompressed payload stripes.
///
/// # Example
///
/// ```
/// let package = pkg_rust::PackageJson::parse("{}")
///     .map_err(|error| pkg_rust::PkgError::Resolve(error.to_string()))?;
/// let marker = pkg_rust::Marker::new(package);
/// let entrypoint = "test/test-50-require-resolve/test-z-require-content.css";
/// let walked = pkg_rust::walk(marker, entrypoint, None, pkg_rust::WalkerParams::new())?;
/// let refined = pkg_rust::refine_walked(walked, entrypoint, pkg_rust::PathStyle::Posix);
/// let packed = pkg_rust::pack(refined, true)?;
/// let manifest = pkg_rust::produce_manifest(packed, pkg_rust::Compression::None, pkg_rust::PathStyle::Posix)?;
/// assert!(manifest.entrypoint.starts_with("/snapshot/"));
/// # Ok::<(), pkg_rust::PkgError>(())
/// ```
pub fn produce_manifest(
    packed: PackedOutput,
    compression: PayloadCompression,
    style: PathStyle,
) -> Result<ProducerManifest, PkgError> {
    let native_addons = NativeAddonOptions::default();
    let (manifest, _payload, warnings) =
        build_manifest_and_payload(packed, compression, style, None, &[], false, &native_addons)?;
    fail_on_hidden_bytecode_warnings(&warnings)?;
    Ok(manifest)
}

/// Produce an executable image by appending payload and rendered prelude bytes.
///
/// This mirrors the JavaScript producer's byte layout while staying in memory:
/// binary first, payload second, prelude last, then placeholder values patched
/// back into the binary segment. For little-endian ELF64 `ET_EXEC` base
/// binaries, whole pages of never-mapped zero padding between loadable
/// segments are removed first; the mapped process image stays identical.
///
/// # Example
///
/// ```
/// let mut binary = Vec::from([b'\0']);
/// for _index in 0..20 {
///     binary.extend_from_slice(b"// BAKERY ");
/// }
/// binary.extend_from_slice(b"// PAYLOAD_POSITION //// PAYLOAD_SIZE //// PRELUDE_POSITION //// PRELUDE_SIZE //");
/// let package = pkg_rust::PackageJson::parse("{}")
///     .map_err(|error| pkg_rust::PkgError::Resolve(error.to_string()))?;
/// let walked = pkg_rust::walk(
///     pkg_rust::Marker::new(package),
///     "test/test-50-require-resolve/test-z-require-content.css",
///     None,
///     pkg_rust::WalkerParams::new(),
/// )?;
/// let refined = pkg_rust::refine_walked(
///     walked,
///     "test/test-50-require-resolve/test-z-require-content.css",
///     pkg_rust::PathStyle::Posix,
/// );
/// let packed = pkg_rust::pack(refined, true)?;
/// let produced = pkg_rust::produce_executable_image(
///     binary,
///     packed,
///     "%VIRTUAL_FILESYSTEM% %DEFAULT_ENTRYPOINT% %SYMLINKS% %DICT% %DOCOMPRESS%",
///     pkg_rust::Compression::None,
///     pkg_rust::PathStyle::Posix,
///     Vec::new(),
/// )?;
/// assert!(produced.bytes.len() > produced.payload_position as usize);
/// # Ok::<(), pkg_rust::PkgError>(())
/// ```
pub fn produce_executable_image(
    binary: Vec<u8>,
    packed: PackedOutput,
    prelude_template: &str,
    compression: PayloadCompression,
    style: PathStyle,
    bakery: Vec<u8>,
) -> Result<ProducedExecutable, PkgError> {
    let produced = build_executable_image_with_fabricator(
        binary,
        packed,
        prelude_template,
        ProducerBuildOptions {
            compression,
            style,
            bakery,
            bakes: &[],
            fabricator_path: None,
            fallback_to_source: false,
            native_addons: NativeAddonOptions::default(),
        },
    )?;
    fail_on_hidden_bytecode_warnings(&produced.warnings)?;
    Ok(produced.executable)
}

/// Produce an executable image and write it to disk.
///
/// The returned value contains the same bytes written to `output`, which keeps
/// tests and later CLI orchestration able to inspect the computed layout.
///
/// # Example
///
/// ```
/// let mut binary = Vec::from([b'\0']);
/// for _index in 0..20 {
///     binary.extend_from_slice(b"// BAKERY ");
/// }
/// binary.extend_from_slice(b"// PAYLOAD_POSITION //// PAYLOAD_SIZE //// PRELUDE_POSITION //// PRELUDE_SIZE //");
/// let packed = pkg_rust::PackedOutput {
///     entrypoint: "/project/app.js".to_owned(),
///     symlinks: std::collections::BTreeMap::new(),
///     stripes: vec![pkg_rust::Stripe {
///         snap: "/project/app.js".to_owned(),
///         store: pkg_rust::StoreKind::Content,
///         file: None,
///         buffer: Some(b"console.log('hi');".to_vec()),
///     }],
/// };
/// let output = std::env::temp_dir().join(format!("pkg-rust-output-{}", std::process::id()));
/// let produced = pkg_rust::write_executable_image(
///     &output,
///     binary,
///     packed,
///     "%VIRTUAL_FILESYSTEM% %DEFAULT_ENTRYPOINT% %SYMLINKS% %DICT% %DOCOMPRESS%",
///     pkg_rust::Compression::None,
///     pkg_rust::PathStyle::Posix,
///     Vec::new(),
/// )?;
/// assert_eq!(std::fs::read(&output).map_err(|source| pkg_rust::PkgError::Io {
///     path: output.display().to_string(),
///     source,
/// })?, produced.bytes);
/// let _ = std::fs::remove_file(output);
/// # Ok::<(), pkg_rust::PkgError>(())
/// ```
pub fn write_executable_image(
    output: impl AsRef<Path>,
    binary: Vec<u8>,
    packed: PackedOutput,
    prelude_template: &str,
    compression: PayloadCompression,
    style: PathStyle,
    bakery: Vec<u8>,
) -> Result<ProducedExecutable, PkgError> {
    write_executable_image_with_fabricator(
        output,
        binary,
        packed,
        prelude_template,
        ProducerBuildOptions {
            compression,
            style,
            bakery,
            bakes: &[],
            fabricator_path: None,
            fallback_to_source: false,
            native_addons: NativeAddonOptions::default(),
        },
    )
}

pub(crate) struct ProducerBuildOptions<'a> {
    pub(crate) compression: PayloadCompression,
    pub(crate) style: PathStyle,
    pub(crate) bakery: Vec<u8>,
    pub(crate) bakes: &'a [String],
    pub(crate) fabricator_path: Option<&'a Path>,
    pub(crate) fallback_to_source: bool,
    pub(crate) native_addons: NativeAddonOptions,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct NativeAddonOptions {
    pub(crate) platform: Option<String>,
    pub(crate) install_platform: Option<String>,
    pub(crate) arch: Option<String>,
    pub(crate) node_version: Option<String>,
    pub(crate) prebuild_install: Option<PathBuf>,
}

pub(crate) struct ProducedExecutableWithWarnings {
    pub(crate) executable: ProducedExecutable,
    pub(crate) warnings: Vec<PackageWarning>,
}

pub(crate) fn write_executable_image_with_fabricator(
    output: impl AsRef<Path>,
    binary: Vec<u8>,
    packed: PackedOutput,
    prelude_template: &str,
    options: ProducerBuildOptions<'_>,
) -> Result<ProducedExecutable, PkgError> {
    let output = output.as_ref();
    let produced =
        build_executable_image_with_fabricator(binary, packed, prelude_template, options)?;
    fail_on_hidden_bytecode_warnings(&produced.warnings)?;
    write_produced_executable(output, &produced.executable)?;
    Ok(produced.executable)
}

pub(crate) fn write_executable_image_with_fabricator_diagnostics(
    output: impl AsRef<Path>,
    binary: Vec<u8>,
    packed: PackedOutput,
    prelude_template: &str,
    options: ProducerBuildOptions<'_>,
) -> Result<ProducedExecutableWithWarnings, PkgError> {
    let output = output.as_ref();
    let produced =
        build_executable_image_with_fabricator(binary, packed, prelude_template, options)?;
    write_produced_executable(output, &produced.executable)?;
    Ok(produced)
}

fn build_executable_image_with_fabricator(
    binary: Vec<u8>,
    packed: PackedOutput,
    prelude_template: &str,
    options: ProducerBuildOptions<'_>,
) -> Result<ProducedExecutableWithWarnings, PkgError> {
    // Preparing the base binary only needs the binary, so it runs on a helper
    // thread while the payload is built: first the never-mapped zero padding
    // between ELF load segments is dropped (about 1.4 MB in the node22
    // linux-x64 base; the mapped image is unchanged), then the compacted
    // binary is scanned for placeholders, whose results are settled against
    // the final image below.
    let mut binary = binary;
    let (built, binary_placeholders) = std::thread::scope(|scope| {
        let discovery = std::thread::Builder::new()
            .name("pkg-rust-placeholders".to_owned())
            .spawn_scoped(scope, || {
                compact_base_binary(&mut binary);
                discover_placeholder_array(&binary)
            })
            .ok();
        let built = build_manifest_and_payload(
            packed,
            options.compression,
            options.style,
            options.fabricator_path,
            options.bakes,
            options.fallback_to_source,
            &options.native_addons,
        );
        let binary_placeholders = discovery.map(std::thread::ScopedJoinHandle::join);
        (built, binary_placeholders)
    });
    let binary_placeholders = match binary_placeholders {
        Some(Ok(found)) => Some(found),
        // The helper may have stopped mid-way through rewriting the binary.
        Some(Err(_panic)) => {
            return Err(PkgError::Pack(
                "base binary preparation thread panicked".to_owned(),
            ));
        }
        // The helper never started: prepare the binary here instead.
        None => {
            compact_base_binary(&mut binary);
            None
        }
    };
    let (manifest, payload, warnings) = built?;
    let prelude = prelude_buffer_from_prelude(&render_prelude(prelude_template, &manifest)?);
    let payload_position = binary.len() as u64;
    let payload_size = payload.len() as u64;
    let prelude_position = payload_position + payload_size;
    let prelude_size = prelude.len() as u64;

    let mut bytes = binary;
    // One exact reservation: growing the base binary twice via doubling could
    // copy the ~74 MB image more than once and over-allocate.
    bytes.reserve_exact(payload.len() + prelude.len());
    bytes.extend_from_slice(&payload);
    bytes.extend_from_slice(&prelude);

    let placeholders = match binary_placeholders {
        Some(found) => settle_placeholders(found, &bytes),
        None => discover_placeholders(&bytes),
    };
    let values = PlaceholderValues {
        bakery: options.bakery,
        payload_position,
        payload_size,
        prelude_position,
        prelude_size,
    };
    inject_placeholders(
        &mut bytes,
        &placeholders,
        &values,
        &[
            PlaceholderKind::Bakery,
            PlaceholderKind::PayloadPosition,
            PlaceholderKind::PayloadSize,
            PlaceholderKind::PreludePosition,
            PlaceholderKind::PreludeSize,
        ],
    )?;

    let produced = ProducedExecutable {
        bytes,
        manifest,
        payload_position,
        prelude_position,
        prelude_size,
    };
    Ok(ProducedExecutableWithWarnings {
        executable: produced,
        warnings,
    })
}

/// Remove never-mapped zero padding between ELF load segments in place.
fn compact_base_binary(binary: &mut Vec<u8>) {
    let taken = std::mem::take(binary);
    *binary = crate::elf_compact::compact_load_padding(taken);
}

fn fail_on_hidden_bytecode_warnings(warnings: &[PackageWarning]) -> Result<(), PkgError> {
    let messages = warnings
        .iter()
        .filter_map(|warning| match warning {
            PackageWarning::BytecodeFabricationFailed { .. } => Some(warning.to_cli_message()),
            _ => None,
        })
        .collect::<Vec<_>>();
    if messages.is_empty() {
        Ok(())
    } else {
        Err(PkgError::Pack(messages.join("; ")))
    }
}

fn write_produced_executable(output: &Path, produced: &ProducedExecutable) -> Result<(), PkgError> {
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut builder = tempfile::Builder::new();
    builder.prefix(".pkg-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(fs::Permissions::from_mode(0o666));
    }
    let mut temp = builder.tempfile_in(parent).map_err(|source| PkgError::Io {
        path: parent.display().to_string(),
        source,
    })?;
    temp.write_all(&produced.bytes)
        .map_err(|source| PkgError::Io {
            path: temp.path().display().to_string(),
            source,
        })?;
    temp.persist(output).map_err(|error| PkgError::Io {
        path: output.display().to_string(),
        source: error.error,
    })?;
    Ok(())
}

fn build_manifest_and_payload(
    packed: PackedOutput,
    compression: PayloadCompression,
    style: PathStyle,
    fabricator_path: Option<&Path>,
    bakes: &[String],
    fallback_to_source: bool,
    native_addons: &NativeAddonOptions,
) -> Result<(ProducerManifest, Vec<u8>, Vec<PackageWarning>), PkgError> {
    // Phase 1 (sequential): snapshotify paths and read stripe bytes in stripe
    // order. Reading may run prebuild-install for native addons, so it keeps
    // the sequential side-effect order and stops at the first read error,
    // exactly as the one-pass loop did.
    let mut jobs = Vec::with_capacity(packed.stripes.len());
    let mut read_error = None;
    for mut stripe in packed.stripes {
        let snap = snapshotify(&stripe.snap, style);
        match take_stripe_bytes(&mut stripe, native_addons) {
            Ok(raw) => jobs.push(StripeJob {
                snap,
                store: stripe.store,
                raw,
            }),
            Err(error) => {
                read_error = Some(error);
                break;
            }
        }
    }

    // Phase 2 (parallel): fabricate bytecode and compress every stripe
    // independently. Each stripe is compressed on its own, so the bytes are
    // identical to sequential processing; only scheduling changes.
    let fabricator_pool = FabricatorPool::new();
    let context = StripeContext {
        compression,
        fabricator_path,
        bakes,
        fallback_to_source,
        fabricator_pool: &fabricator_pool,
    };
    let outcomes = process_stripes(&jobs, &context);
    // Dropping the pool shuts down every fabricator child.
    drop(fabricator_pool);

    // Phase 3 (sequential): assemble the payload, warnings and VFS in stripe
    // order so offsets, path dictionary ids and warning order match the
    // sequential producer. The first error in stripe order wins.
    let mut checked = Vec::with_capacity(outcomes.len());
    for outcome in outcomes {
        checked.push(outcome?);
    }
    if let Some(error) = read_error {
        return Err(error);
    }
    let payload_capacity = checked
        .iter()
        .zip(&jobs)
        .map(|(outcome, job)| outcome.stored_len(&job.raw))
        .sum();
    let mut payload = Vec::with_capacity(payload_capacity);
    let mut vfs: BTreeMap<String, BTreeMap<u8, PayloadPointer>> = BTreeMap::new();
    let mut path_dictionary = PathDictionary::default();
    let mut dedup = StripeDedup::default();
    let mut warnings = Vec::new();
    for (outcome, job) in checked.into_iter().zip(jobs) {
        let (store, bytes) = match outcome {
            StripeOutcome::Stored {
                store,
                bytes,
                warning,
            } => {
                warnings.extend(warning);
                (store, bytes)
            }
            StripeOutcome::Skipped { warning } => {
                warnings.push(warning);
                continue;
            }
        };
        let pointer = dedup.store(&mut payload, bytes.as_deref().unwrap_or(&job.raw));
        let vfs_key = path_dictionary.make_key(compression, &job.snap);
        vfs.entry(vfs_key)
            .or_default()
            .insert(store.as_index(), pointer);
    }
    let payload_size = payload.len() as u64;

    let symlinks = packed
        .symlinks
        .into_iter()
        .map(|(link, real)| {
            let link = snapshotify(&link, style);
            let real = snapshotify(&real, style);
            (
                path_dictionary.make_key(compression, &link),
                path_dictionary.make_key(compression, &real),
            )
        })
        .collect();

    Ok((
        ProducerManifest {
            entrypoint: snapshotify(&packed.entrypoint, style),
            symlinks,
            vfs,
            path_dictionary: path_dictionary.entries,
            payload_size,
            compression,
        },
        payload,
        warnings,
    ))
}

fn prelude_buffer_from_prelude(prelude: &str) -> Vec<u8> {
    format!(
        "(function(process, require, console, EXECPATH_FD, PAYLOAD_POSITION, PAYLOAD_SIZE) {{ {prelude}\n}})"
    )
    .into_bytes()
}

/// Render a prelude template by replacing the JavaScript producer placeholders.
///
/// # Example
///
/// ```
/// let manifest = pkg_rust::ProducerManifest {
///     entrypoint: "/snapshot/app.js".to_owned(),
///     symlinks: std::collections::BTreeMap::new(),
///     vfs: std::collections::BTreeMap::new(),
///     path_dictionary: std::collections::BTreeMap::new(),
///     payload_size: 0,
///     compression: pkg_rust::Compression::None,
/// };
/// let rendered = pkg_rust::render_prelude(
///     "%VIRTUAL_FILESYSTEM% %DEFAULT_ENTRYPOINT% %SYMLINKS% %DICT% %DOCOMPRESS%",
///     &manifest,
/// )?;
/// assert!(rendered.contains("\"/snapshot/app.js\""));
/// # Ok::<(), pkg_rust::PkgError>(())
/// ```
pub fn render_prelude(template: &str, manifest: &ProducerManifest) -> Result<String, PkgError> {
    let replacements = [
        ("%VIRTUAL_FILESYSTEM%", manifest_vfs_source(manifest)?),
        (
            "%DEFAULT_ENTRYPOINT%",
            serde_json::to_string(&manifest.entrypoint)
                .map_err(|error| PkgError::Pack(format!("entrypoint json failed: {error}")))?,
        ),
        (
            "%SYMLINKS%",
            serde_json::to_string(&manifest.symlinks)
                .map_err(|error| PkgError::Pack(format!("symlink json failed: {error}")))?,
        ),
        (
            "%DICT%",
            serde_json::to_string(&manifest.path_dictionary)
                .map_err(|error| PkgError::Pack(format!("dictionary json failed: {error}")))?,
        ),
        ("%DOCOMPRESS%", manifest.compression.as_index().to_string()),
    ];

    let mut rendered = template.to_owned();
    for (placeholder, value) in replacements {
        rendered = rendered.replace(placeholder, &value);
    }
    Ok(rendered)
}

/// Discover producer placeholders in a binary buffer.
///
/// # Example
///
/// ```
/// let mut binary = Vec::new();
/// binary.extend_from_slice(b"prefix");
/// binary.extend_from_slice(b"// PAYLOAD_SIZE //");
/// let placeholders = pkg_rust::discover_placeholders(&binary);
/// assert!(placeholders.payload_size.is_some());
/// ```
#[must_use]
pub fn discover_placeholders(binary: &[u8]) -> PlaceholderSet {
    placeholder_set(discover_placeholder_array(binary))
}

/// Needle and padding byte for each placeholder, in `PlaceholderSet` order.
fn placeholder_searches(bakery: &[u8]) -> [(&[u8], u8); 5] {
    [
        (bakery, b'\0'),
        (PAYLOAD_POSITION_PLACEHOLDER.as_bytes(), b' '),
        (PAYLOAD_SIZE_PLACEHOLDER.as_bytes(), b' '),
        (PRELUDE_POSITION_PLACEHOLDER.as_bytes(), b' '),
        (PRELUDE_SIZE_PLACEHOLDER.as_bytes(), b' '),
    ]
}

fn placeholder_set(found: [Option<Placeholder>; 5]) -> PlaceholderSet {
    let [
        bakery,
        payload_position,
        payload_size,
        prelude_position,
        prelude_size,
    ] = found;
    PlaceholderSet {
        bakery,
        payload_position,
        payload_size,
        prelude_position,
        prelude_size,
    }
}

fn discover_placeholder_array(binary: &[u8]) -> [Option<Placeholder>; 5] {
    let bakery = bakery_placeholder();
    let searches = placeholder_searches(&bakery);
    if binary.len() >= PARALLEL_DISCOVERY_MIN_LEN {
        discover_placeholders_parallel(binary, searches)
    } else {
        searches.map(|(needle, padder)| discover_placeholder(binary, needle, padder))
    }
}

/// Turn placeholders discovered in a prefix of `image` (the base binary) into
/// exactly what [`discover_placeholders`] would return for all of `image`.
///
/// A prefix hit is the leftmost occurrence in the whole image too: any match
/// starting earlier would lie in the prefix or straddle its end, after the
/// hit. It is final unless it is apostrophe-preceded, the yao-pkg/pkg#86 case
/// where the search keeps looking for a later occurrence that could sit past
/// the prefix. Those placeholders, and ones the prefix lacks, are searched
/// again over the whole image.
fn settle_placeholders(prefix_found: [Option<Placeholder>; 5], image: &[u8]) -> PlaceholderSet {
    let bakery = bakery_placeholder();
    let searches = placeholder_searches(&bakery);
    let mut settled = prefix_found;
    for (found, (needle, padder)) in settled.iter_mut().zip(searches) {
        let is_final = found.as_ref().is_some_and(|placeholder| {
            placeholder.position == 0 || image.get(placeholder.position - 1) != Some(&b'\'')
        });
        if !is_final {
            *found = discover_placeholder(image, needle, padder);
        }
    }
    placeholder_set(settled)
}

/// Inputs at least this large search for each placeholder on its own thread.
/// Real base binaries are tens of megabytes with the placeholders deep inside,
/// so the five independent scans dominate; tiny test binaries stay serial.
const PARALLEL_DISCOVERY_MIN_LEN: usize = 4 * 1024 * 1024;

/// Run the independent placeholder searches concurrently. Each search is the
/// exact serial algorithm, so results are identical; a search whose thread
/// cannot be spawned (or panics) is simply redone on the calling thread.
fn discover_placeholders_parallel(
    binary: &[u8],
    searches: [(&[u8], u8); 5],
) -> [Option<Placeholder>; 5] {
    std::thread::scope(|scope| {
        let handles = searches.map(|(needle, padder)| {
            std::thread::Builder::new()
                .name("pkg-rust-placeholder".to_owned())
                .spawn_scoped(scope, move || discover_placeholder(binary, needle, padder))
                .ok()
        });
        let mut results = [None, None, None, None, None];
        for ((result, handle), (needle, padder)) in results.iter_mut().zip(handles).zip(searches) {
            *result = match handle.map(std::thread::ScopedJoinHandle::join) {
                Some(Ok(found)) => found,
                _ => discover_placeholder(binary, needle, padder),
            };
        }
        results
    })
}

fn bakery_placeholder() -> Vec<u8> {
    let mut value = vec![0_u8];
    for _index in 0..20 {
        value.extend_from_slice(b"// BAKERY ");
    }
    value
}

/// Inject producer placeholder values into a mutable binary buffer.
///
/// # Example
///
/// ```
/// let mut binary = b"// PAYLOAD_SIZE //".to_vec();
/// let placeholders = pkg_rust::discover_placeholders(&binary);
/// let values = pkg_rust::PlaceholderValues {
///     bakery: Vec::new(),
///     payload_position: 0,
///     payload_size: 42,
///     prelude_position: 0,
///     prelude_size: 0,
/// };
/// pkg_rust::inject_placeholders(&mut binary, &placeholders, &values, &[pkg_rust::PlaceholderKind::PayloadSize])?;
/// assert!(String::from_utf8_lossy(&binary).starts_with("42"));
/// # Ok::<(), pkg_rust::PkgError>(())
/// ```
pub fn inject_placeholders(
    binary: &mut [u8],
    placeholders: &PlaceholderSet,
    values: &PlaceholderValues,
    kinds: &[PlaceholderKind],
) -> Result<(), PkgError> {
    for kind in kinds {
        let (placeholder, value) = match kind {
            PlaceholderKind::Bakery => (&placeholders.bakery, values.bakery.clone()),
            PlaceholderKind::PayloadPosition => (
                &placeholders.payload_position,
                values.payload_position.to_string().into_bytes(),
            ),
            PlaceholderKind::PayloadSize => (
                &placeholders.payload_size,
                values.payload_size.to_string().into_bytes(),
            ),
            PlaceholderKind::PreludePosition => (
                &placeholders.prelude_position,
                values.prelude_position.to_string().into_bytes(),
            ),
            PlaceholderKind::PreludeSize => (
                &placeholders.prelude_size,
                values.prelude_size.to_string().into_bytes(),
            ),
        };
        inject_placeholder(binary, *kind, placeholder, &value)?;
    }
    Ok(())
}

/// Placeholder field to inject.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlaceholderKind {
    /// Bakery argument placeholder.
    Bakery,
    /// Payload position placeholder.
    PayloadPosition,
    /// Payload size placeholder.
    PayloadSize,
    /// Prelude position placeholder.
    PreludePosition,
    /// Prelude size placeholder.
    PreludeSize,
}

fn discover_placeholder(binary: &[u8], needle: &[u8], padder: u8) -> Option<Placeholder> {
    let finder = SubsliceFinder::new(needle);
    discover_placeholder_from(binary, &finder, padder, 0)
}

fn discover_placeholder_from(
    binary: &[u8],
    finder: &SubsliceFinder<'_>,
    padder: u8,
    search_offset: usize,
) -> Option<Placeholder> {
    let needle_len = finder.needle.len();
    let position = search_offset + finder.find(binary.get(search_offset..)?)?;
    // yao-pkg/pkg#86: an apostrophe before the match means this occurrence is
    // a quoted source-code literal inside the binary, not the real injection
    // site; prefer a later occurrence when one exists.
    if position > 0
        && binary.get(position - 1) == Some(&b'\'')
        && let Some(next) = discover_placeholder_from(binary, finder, padder, position + needle_len)
    {
        return Some(next);
    }
    Some(Placeholder {
        position,
        size: needle_len,
        padder,
    })
}

fn inject_placeholder(
    binary: &mut [u8],
    kind: PlaceholderKind,
    placeholder: &Option<Placeholder>,
    value: &[u8],
) -> Result<(), PkgError> {
    let Some(placeholder) = placeholder else {
        return Err(PkgError::Pack(format!(
            "placeholder {kind:?} was not found"
        )));
    };
    if value.len() > placeholder.size {
        return Err(PkgError::Pack(format!(
            "placeholder {kind:?} value is too large"
        )));
    }

    let Some(target) = placeholder
        .position
        .checked_add(placeholder.size)
        .and_then(|end| binary.get_mut(placeholder.position..end))
    else {
        return Err(PkgError::Pack(format!(
            "placeholder {kind:?} range is outside binary"
        )));
    };
    let (value_target, padding_target) = target.split_at_mut(value.len());
    value_target.copy_from_slice(value);
    padding_target.fill(placeholder.padder);
    Ok(())
}

/// Leftmost exact byte-string search.
///
/// Placeholders sit tens of megabytes into a base Node binary (and the search
/// covers the appended payload too), so a naive `windows().position()` scan
/// dominated image production. The regex crate (already a dependency) compiles
/// a pure literal pattern down to its SIMD `memmem` prefilter, which is over an
/// order of magnitude faster; the naive scan remains only as a fallback should
/// the pattern fail to compile.
pub(crate) struct SubsliceFinder<'a> {
    needle: &'a [u8],
    regex: Option<regex::bytes::Regex>,
}

impl<'a> SubsliceFinder<'a> {
    pub(crate) fn new(needle: &'a [u8]) -> Self {
        let regex = if needle.is_empty() {
            None
        } else {
            let pattern = needle
                .iter()
                .map(|byte| format!("\\x{byte:02x}"))
                .collect::<String>();
            regex::bytes::RegexBuilder::new(&pattern)
                .unicode(false)
                .build()
                .ok()
        };
        Self { needle, regex }
    }

    pub(crate) fn find(&self, haystack: &[u8]) -> Option<usize> {
        match &self.regex {
            Some(regex) => regex.find(haystack).map(|found| found.start()),
            None => find_subslice(haystack, self.needle),
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }

    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// JavaScript decoder for [`manifest_vfs_source`]. It rebuilds exactly the
/// object the upstream producer writes as a JSON literal:
/// `{ [vfsKey]: { [store]: [offset, size] } }`, with a fresh pointer array per
/// store, so the unmodified runtime prelude sees the same
/// `VIRTUAL_FILESYSTEM`.
///
/// - `k` alternates a prefix length (UTF-16 units shared with the previous
///   key) and the remaining key text (front coding).
/// - `t` holds, per key, a bit mask of its stores followed by one token per
///   store in ascending store order: a non-negative number is the size of a
///   stripe that starts at the running payload cursor, a negative number `-n`
///   repeats the `n`-th pointer written so far (deduplicated stripes), and an
///   `[offset, size]` array is an explicit pointer.
const VFS_DECODER: &str = "(function pkgVfs(k,t){var v={},p='',c=0,u=[],j=0,i,m,s,x,e,o;\
for(i=0;i<k.length;i+=2){p=p.slice(0,k[i])+k[i+1];o={};m=t[j++];\
for(s=0;m>>s;s+=1){if(m>>s&1){x=t[j++];\
if(typeof x==='number'&&x<0){e=u[-x-1];}else{e=typeof x==='number'?[c,x]:x;u.push(e);\
if(e[0]+e[1]>c)c=e[0]+e[1];}o[s]=[e[0],e[1]];}}v[p]=o;}return v;})";

/// Render the `VIRTUAL_FILESYSTEM` value as a compact JavaScript expression.
///
/// The JSON literal the upstream producer emits repeats every full path and
/// every `"store":[offset,size]` pair (about 120 bytes per entry). This
/// front-codes the keys and stores only stripe sizes while offsets are
/// sequential, which is several times smaller; [`VFS_DECODER`] expands it at
/// startup into an identical object.
fn manifest_vfs_source(manifest: &ProducerManifest) -> Result<String, PkgError> {
    let mut entries = manifest.vfs.iter().collect::<Vec<_>>();
    if manifest.compression != PayloadCompression::None {
        // Dictionary-coded keys sort differently from the payload; visiting
        // entries in decoded path order keeps offsets mostly sequential.
        let reverse = manifest
            .path_dictionary
            .iter()
            .map(|(part, code)| (code.as_str(), part.as_str()))
            .collect::<HashMap<_, _>>();
        let decode = |key: &str| {
            key.split('/')
                .map(|code| reverse.get(code).copied().unwrap_or(code))
                .collect::<Vec<_>>()
                .join("/")
        };
        entries.sort_by_cached_key(|(key, _stores)| decode(key));
    }

    let mut keys = String::from("[");
    let mut tokens = String::from("[");
    let mut previous = "";
    let mut cursor = 0_u64;
    let mut written = HashMap::new();
    let mut emitted = 0_usize;
    for (index, (key, stores)) in entries.into_iter().enumerate() {
        if index > 0 {
            keys.push(',');
            tokens.push(',');
        }
        let shared = shared_prefix_len(previous, key);
        let suffix = serde_json::to_string(&key[shared..])
            .map_err(|error| PkgError::Pack(format!("vfs json failed: {error}")))?;
        let shared_units = key[..shared].encode_utf16().count();
        keys.push_str(&format!("{shared_units},{suffix}"));
        previous = key;

        let mut mask = 0_u32;
        for store in stores.keys() {
            if *store >= 31 {
                return Err(PkgError::Pack(format!("unsupported store index {store}")));
            }
            mask |= 1 << store;
        }
        tokens.push_str(&mask.to_string());
        for pointer in stores.values() {
            let token = if pointer.offset == cursor {
                pointer.size.to_string()
            } else if let Some(position) = written.get(&(pointer.offset, pointer.size)) {
                format!("-{position}")
            } else {
                format!("[{},{}]", pointer.offset, pointer.size)
            };
            if !token.starts_with('-') {
                // Mirrors the decoder's `u.push`: `-n` names the n-th push.
                emitted += 1;
                written
                    .entry((pointer.offset, pointer.size))
                    .or_insert(emitted);
                cursor = cursor.max(pointer.offset + pointer.size);
            }
            tokens.push(',');
            tokens.push_str(&token);
        }
    }
    keys.push(']');
    tokens.push(']');
    Ok(format!("{VFS_DECODER}({keys},{tokens})"))
}

/// Length in bytes of the longest common prefix of `left` and `right`,
/// always on a `char` boundary.
fn shared_prefix_len(left: &str, right: &str) -> usize {
    left.char_indices()
        .zip(right.chars())
        .find(|((_index, left_char), right_char)| left_char != right_char)
        .map_or_else(
            || left.len().min(right.len()),
            |((index, _left_char), _right_char)| index,
        )
}

#[derive(Default)]
struct PathDictionary {
    entries: BTreeMap<String, String>,
}

impl PathDictionary {
    fn make_key(&mut self, compression: PayloadCompression, full_path: &str) -> String {
        if compression == PayloadCompression::None {
            return full_path.to_owned();
        }

        full_path
            .split('/')
            .map(|part| self.get_or_create_hash(part))
            .collect::<Vec<_>>()
            .join("/")
    }

    fn get_or_create_hash(&mut self, value: &str) -> String {
        if let Some(existing) = self.entries.get(value) {
            return existing.clone();
        }

        let next = base36(self.entries.len());
        self.entries.insert(value.to_owned(), next.clone());
        next
    }
}

fn base36(mut value: usize) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if value == 0 {
        return "0".to_owned();
    }

    let mut output = Vec::new();
    while value > 0 {
        let digit = value % 36;
        output.push(char::from(DIGITS[digit]));
        value /= 36;
    }
    output.iter().rev().collect()
}

fn take_stripe_bytes(
    stripe: &mut Stripe,
    native_addons: &NativeAddonOptions,
) -> Result<Vec<u8>, PkgError> {
    if let Some(buffer) = stripe.buffer.take() {
        return Ok(buffer);
    }

    let Some(file) = stripe.file.as_ref() else {
        return Err(PkgError::Pack(format!(
            "stripe '{}' has neither buffer nor file",
            stripe.snap
        )));
    };
    let selected_file =
        native_addon_file(file, native_addons).unwrap_or_else(|| PathBuf::from(file));
    fs::read(&selected_file).map_err(|source| PkgError::Io {
        path: selected_file.display().to_string(),
        source,
    })
}

/// Content-addressed writer for payload stripes.
///
/// Identical stored bytes (after fabrication and compression) are appended to
/// the payload once; later stripes with the same bytes get a pointer to the
/// first copy. The runtime prelude reads every pointer positionally
/// (`fs.read` at `PAYLOAD_POSITION + offset`, never assuming unique or
/// increasing offsets), so a shared range reads exactly like a unique one.
#[derive(Default)]
struct StripeDedup {
    /// `(length, fingerprint)` -> payload offsets of stripes stored under it.
    seen: HashMap<(usize, u64), Vec<usize>>,
}

impl StripeDedup {
    fn store(&mut self, payload: &mut Vec<u8>, bytes: &[u8]) -> PayloadPointer {
        let size = bytes.len() as u64;
        let candidates = self
            .seen
            .entry((bytes.len(), stripe_fingerprint(bytes)))
            .or_default();
        // A fingerprint match is only a hint: the bytes are always compared.
        for &offset in candidates.iter() {
            if payload.get(offset..offset + bytes.len()) == Some(bytes) {
                return PayloadPointer {
                    offset: offset as u64,
                    size,
                };
            }
        }
        let offset = payload.len();
        payload.extend_from_slice(bytes);
        candidates.push(offset);
        PayloadPointer {
            offset: offset as u64,
            size,
        }
    }
}

/// Cheap lookup key for [`StripeDedup`]: a multiplicative word hash over at
/// most the first and last 512 bytes, so large stripes cost little. It only
/// needs to spread keys; equality is always checked on the full bytes.
fn stripe_fingerprint(bytes: &[u8]) -> u64 {
    const EDGE: usize = 512;
    fn mix(mut hash: u64, part: &[u8]) -> u64 {
        let mut words = part.chunks_exact(8);
        for word in &mut words {
            let word = word.try_into().map_or(0, u64::from_le_bytes);
            hash = (hash.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        for &byte in words.remainder() {
            hash = (hash.rotate_left(5) ^ u64::from(byte)).wrapping_mul(0x517c_c1b7_2722_0a95);
        }
        hash
    }
    if bytes.len() <= 2 * EDGE {
        mix(0, bytes)
    } else {
        mix(mix(0, &bytes[..EDGE]), &bytes[bytes.len() - EDGE..])
    }
}

/// One stripe read into memory, ready to be fabricated and compressed.
struct StripeJob {
    snap: String,
    store: StoreKind,
    raw: Vec<u8>,
}

/// Settings shared by every stripe of one payload build.
struct StripeContext<'a> {
    compression: PayloadCompression,
    fabricator_path: Option<&'a Path>,
    bakes: &'a [String],
    fallback_to_source: bool,
    fabricator_pool: &'a FabricatorPool,
}

/// Result of fabricating and compressing one stripe.
#[derive(Debug)]
enum StripeOutcome {
    /// The stripe is stored. `bytes` is `None` when the payload bytes are the
    /// raw stripe bytes unchanged (no compression and no bytecode), which
    /// avoids copying them twice.
    Stored {
        store: StoreKind,
        bytes: Option<Vec<u8>>,
        warning: Option<PackageWarning>,
    },
    /// Bytecode fabrication failed without fallback; the stripe is omitted.
    Skipped { warning: PackageWarning },
}

impl StripeOutcome {
    fn stored_len(&self, raw: &[u8]) -> usize {
        match self {
            Self::Stored { bytes, .. } => bytes.as_ref().map_or(raw.len(), Vec::len),
            Self::Skipped { .. } => 0,
        }
    }
}

/// Fabricate and compress every job, returning outcomes in job order.
///
/// Work is spread across scoped worker threads that pull jobs largest-first
/// (so one huge stripe, such as a bundled compiler, starts early instead of
/// trailing the build). When there is nothing CPU-heavy to do, or only one
/// core is available, jobs run inline on the calling thread.
fn process_stripes(
    jobs: &[StripeJob],
    context: &StripeContext<'_>,
) -> Vec<Result<StripeOutcome, PkgError>> {
    let heavy = jobs
        .iter()
        .filter(|job| stripe_needs_work(job, context.compression))
        .count();
    let workers = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(heavy);
    if workers <= 1 {
        return jobs
            .iter()
            .map(|job| process_stripe(job, context))
            .collect();
    }

    let mut order = (0..jobs.len()).collect::<Vec<_>>();
    // Stable sort: equal-sized jobs keep stripe order.
    order.sort_by_key(|&index| std::cmp::Reverse(jobs[index].raw.len()));
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut outcomes = Vec::with_capacity(jobs.len());
    outcomes.resize_with(jobs.len(), || None);
    std::thread::scope(|scope| {
        let handles = (0..workers)
            .map(|_worker| {
                scope.spawn(|| {
                    let mut done = Vec::new();
                    loop {
                        let slot = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(&index) = order.get(slot) else {
                            break;
                        };
                        done.push((index, process_stripe(&jobs[index], context)));
                    }
                    done
                })
            })
            .collect::<Vec<_>>();
        for handle in handles {
            // A worker can only fail to join by panicking; its jobs are then
            // left as `None` and reported as errors below.
            if let Ok(done) = handle.join() {
                for (index, outcome) in done {
                    outcomes[index] = Some(outcome);
                }
            }
        }
    });
    outcomes
        .into_iter()
        .zip(jobs)
        .map(|(outcome, job)| {
            outcome.unwrap_or_else(|| {
                Err(PkgError::Pack(format!(
                    "payload worker failed while processing '{}'",
                    job.snap
                )))
            })
        })
        .collect()
}

fn stripe_needs_work(job: &StripeJob, compression: PayloadCompression) -> bool {
    job.store == StoreKind::Blob || compression != PayloadCompression::None
}

fn process_stripe(job: &StripeJob, context: &StripeContext<'_>) -> Result<StripeOutcome, PkgError> {
    let mut store = job.store;
    let mut warning = None;
    let mut fabricated = None;
    if store == StoreKind::Blob {
        // DECISION: fabricate bytecode only through the selected target
        // binary. A request without an absolute executable fails closed in
        // `fabricate`, so packaging never resolves a `node` shim through
        // PATH; the failed stripe is recorded as a warning.
        let request = match context.fabricator_path {
            Some(path) => FabricateRequest::new(&job.snap, &job.raw).with_executable(path),
            None => FabricateRequest::new(&job.snap, &job.raw),
        }
        .with_bakes(context.bakes);
        match context.fabricator_pool.fabricate(request) {
            Ok(bytes) => fabricated = Some(bytes),
            Err(error) if context.fallback_to_source => {
                // JS producer: on fabrication failure with
                // --fallback-to-source, the stripe is shipped as plain
                // source under STORE_CONTENT instead of being skipped.
                warning = Some(PackageWarning::BytecodeFallbackToSource {
                    snap: job.snap.clone(),
                    message: error.to_string(),
                });
                store = StoreKind::Content;
            }
            Err(error) => {
                return Ok(StripeOutcome::Skipped {
                    warning: PackageWarning::BytecodeFabricationFailed {
                        snap: job.snap.clone(),
                        message: error.to_string(),
                    },
                });
            }
        }
    }
    let bytes = match context.compression {
        PayloadCompression::None => fabricated,
        compression => {
            let input = fabricated.as_deref().unwrap_or(&job.raw);
            let mut compressed = Vec::new();
            append_payload(&mut compressed, input, compression)?;
            Some(compressed)
        }
    };
    Ok(StripeOutcome::Stored {
        store,
        bytes,
        warning,
    })
}

fn native_addon_file(file: &str, native_addons: &NativeAddonOptions) -> Option<PathBuf> {
    if Path::new(file)
        .extension()
        .is_none_or(|extension| extension != "node")
    {
        return None;
    }

    let platform = native_addons.platform.as_deref()?;
    let node_version = native_addons.node_version.as_deref()?;
    let candidate = PathBuf::from(format!("{file}.{platform}.{node_version}"));
    if candidate.is_file() {
        return Some(candidate);
    }

    try_native_prebuild_install(Path::new(file), &candidate, native_addons)
        .ok()
        .and_then(|installed| installed.then_some(candidate))
        .filter(|installed| installed.is_file())
}

fn try_native_prebuild_install(
    node_file: &Path,
    native_file: &Path,
    native_addons: &NativeAddonOptions,
) -> Result<bool, PkgError> {
    let Some(prebuild_install) = native_addons.prebuild_install.as_ref() else {
        return Ok(false);
    };
    let Some(install_platform) = native_addons.install_platform.as_deref() else {
        return Ok(false);
    };
    let Some(arch) = native_addons.arch.as_deref() else {
        return Ok(false);
    };
    let Some(node_version) = native_addons.node_version.as_deref() else {
        return Ok(false);
    };
    let Some(package_dir) = find_package_dir(node_file) else {
        return Ok(false);
    };

    let backup = PathBuf::from(format!("{}.bak", node_file.display()));
    if !backup.is_file() {
        fs::copy(node_file, &backup).map_err(|source| PkgError::Io {
            path: backup.display().to_string(),
            source,
        })?;
    }

    let result = run_prebuild_install(
        prebuild_install,
        &package_dir,
        install_platform,
        arch,
        node_version,
        package_uses_napi_versions(&package_dir)?,
    )
    .and_then(|()| {
        fs::copy(node_file, native_file).map_err(|source| PkgError::Io {
            path: native_file.display().to_string(),
            source,
        })?;
        Ok(())
    });

    let restore_result = restore_native_backup(&backup, node_file);
    result.and(restore_result)?;
    Ok(true)
}

fn find_package_dir(node_file: &Path) -> Option<PathBuf> {
    let mut dir = node_file.parent()?;
    loop {
        let package_json = dir.join("package.json");
        if package_json.is_file() {
            return Some(dir.to_path_buf());
        }
        dir = dir.parent()?;
    }
}

fn package_uses_napi_versions(package_dir: &Path) -> Result<bool, PkgError> {
    let package_json = package_dir.join("package.json");
    let body = fs::read_to_string(&package_json).map_err(|source| PkgError::Io {
        path: package_json.display().to_string(),
        source,
    })?;
    let value: serde_json::Value = serde_json::from_str(&body)
        .map_err(|error| PkgError::Pack(format!("package.json parse failed: {error}")))?;
    Ok(value
        .get("binary")
        .and_then(|binary| binary.get("napi_versions"))
        .is_some_and(|versions| !versions.is_null()))
}

fn run_prebuild_install(
    prebuild_install: &Path,
    package_dir: &Path,
    install_platform: &str,
    arch: &str,
    node_version: &str,
    uses_napi_versions: bool,
) -> Result<(), PkgError> {
    let mut command = Command::new(prebuild_install);
    command
        .arg("--platform")
        .arg(install_platform)
        .arg("--arch")
        .arg(arch)
        .current_dir(package_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if !uses_napi_versions {
        command.arg("--target").arg(node_version);
    }

    let output = command.output().map_err(|source| PkgError::Io {
        path: prebuild_install.display().to_string(),
        source,
    })?;
    if output.status.success() {
        return Ok(());
    }

    Err(PkgError::Pack(format!(
        "prebuild-install failed for {}: {}",
        package_dir.display(),
        String::from_utf8_lossy(&output.stderr)
    )))
}

fn restore_native_backup(backup: &Path, node_file: &Path) -> Result<(), PkgError> {
    if !backup.is_file() {
        return Ok(());
    }
    match fs::remove_file(node_file) {
        Ok(()) => {}
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            return Err(PkgError::Io {
                path: node_file.display().to_string(),
                source,
            });
        }
    }
    fs::rename(backup, node_file).map_err(|source| PkgError::Io {
        path: node_file.display().to_string(),
        source,
    })
}

/// Append a stripe's bytes to `payload`, compressing in place so no per-stripe
/// intermediate buffer is allocated. The produced bytes are identical to
/// compressing into a fresh buffer and copying it in.
fn append_payload(
    payload: &mut Vec<u8>,
    bytes: &[u8],
    compression: PayloadCompression,
) -> Result<(), PkgError> {
    match compression {
        PayloadCompression::None => {
            payload.extend_from_slice(bytes);
            Ok(())
        }
        PayloadCompression::Gzip => {
            let mut encoder =
                flate2::write::GzEncoder::new(payload, flate2::Compression::default());
            encoder
                .write_all(bytes)
                .map_err(|error| PkgError::Pack(format!("gzip write failed: {error}")))?;
            encoder
                .finish()
                .map_err(|error| PkgError::Pack(format!("gzip finish failed: {error}")))?;
            Ok(())
        }
        PayloadCompression::Brotli => {
            // DECISION: Node's `createBrotliCompress()` uses zlib's default Brotli
            // parameters. The Rust port uses the standard max-quality/window
            // defaults exposed by the `brotli` crate until fixture parity
            // requires tuning.
            let mut reader = brotli::CompressorReader::new(bytes, 4096, 11, 22);
            reader
                .read_to_end(payload)
                .map_err(|error| PkgError::Pack(format!("brotli compression failed: {error}")))?;
            Ok(())
        }
        PayloadCompression::Zstd => {
            // DECISION: the JS producer compresses through Node's
            // `createZstdCompress()` and therefore needs a Node >= 22.15 build
            // host; the Rust port encodes natively with libzstd at the same
            // default level (3), so only the produced binary keeps the
            // Node >= 22.15 requirement (enforced by the runtime prelude).
            let mut encoder = zstd::stream::write::Encoder::new(payload, 3)
                .map_err(|error| PkgError::Pack(format!("zstd encoder failed: {error}")))?;
            encoder
                .write_all(bytes)
                .map_err(|error| PkgError::Pack(format!("zstd write failed: {error}")))?;
            encoder
                .finish()
                .map_err(|error| PkgError::Pack(format!("zstd finish failed: {error}")))?;
            Ok(())
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::common::StoreKind;

    /// The upstream producer's `VIRTUAL_FILESYSTEM` JSON literal.
    fn upstream_vfs_json(manifest: &ProducerManifest) -> serde_json::Value {
        let map = manifest
            .vfs
            .iter()
            .map(|(path, stores)| {
                let stores = stores
                    .iter()
                    .map(|(store, pointer)| {
                        (
                            store.to_string(),
                            serde_json::json!([pointer.offset, pointer.size]),
                        )
                    })
                    .collect::<serde_json::Map<_, _>>();
                (path.clone(), serde_json::Value::Object(stores))
            })
            .collect::<serde_json::Map<_, _>>();
        serde_json::Value::Object(map)
    }

    fn decode_with_node(source: &str) -> Result<Option<String>, Box<dyn std::error::Error>> {
        let script = format!("process.stdout.write(JSON.stringify({source}))");
        let Ok(output) = Command::new("node").arg("-e").arg(script).output() else {
            eprintln!("skipping: node is not available");
            return Ok(None);
        };
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(Some(String::from_utf8(output.stdout)?))
    }

    fn pointer(offset: u64, size: u64) -> PayloadPointer {
        PayloadPointer { offset, size }
    }

    #[test]
    fn compact_vfs_source_decodes_to_upstream_object() -> Result<(), Box<dyn std::error::Error>> {
        let mut vfs = BTreeMap::new();
        // Sequential stripes, a deduplicated stat, empty stripes, an explicit
        // backwards pointer never written before, a gap, and keys that need
        // escaping or contain multi-unit UTF-16 characters.
        vfs.insert(
            "/snapshot".to_owned(),
            BTreeMap::from([(2, pointer(0, 10)), (3, pointer(10, 5))]),
        );
        vfs.insert(
            "/snapshot/a.js".to_owned(),
            BTreeMap::from([
                (0, pointer(15, 7)),
                (1, pointer(22, 0)),
                (3, pointer(22, 0)),
            ]),
        );
        vfs.insert(
            "/snapshot/b \"q\" \\.js".to_owned(),
            BTreeMap::from([(1, pointer(15, 7)), (3, pointer(10, 5))]),
        );
        vfs.insert(
            "/snapshot/caf\u{e9}/\u{1f600}x.js".to_owned(),
            BTreeMap::from([(1, pointer(3, 4)), (3, pointer(40, 2))]),
        );
        vfs.insert(
            "/snapshot/caf\u{e9}/\u{1f600}y.js".to_owned(),
            BTreeMap::from([(1, pointer(42, 1)), (3, pointer(10, 5))]),
        );
        vfs.insert(
            "/snapshot/caf\u{e9}/\u{1f601}.js".to_owned(),
            BTreeMap::from([(3, pointer(43, 5))]),
        );
        let mut manifest = ProducerManifest {
            entrypoint: "/snapshot/a.js".to_owned(),
            symlinks: BTreeMap::new(),
            vfs,
            path_dictionary: BTreeMap::new(),
            payload_size: 48,
            compression: PayloadCompression::None,
        };
        let source = manifest_vfs_source(&manifest)?;
        let Some(decoded) = decode_with_node(&source)? else {
            return Ok(());
        };
        // Same keys in the same order, same values.
        assert_eq!(
            decoded,
            serde_json::to_string(&upstream_vfs_json(&manifest))?
        );

        // Dictionary-coded keys are emitted in decoded path order instead.
        manifest.compression = PayloadCompression::Gzip;
        manifest.path_dictionary = BTreeMap::from([
            (String::new(), "0".to_owned()),
            ("snapshot".to_owned(), "1".to_owned()),
            ("a.js".to_owned(), "2".to_owned()),
        ]);
        manifest.vfs = BTreeMap::from([
            (
                "0/1/2".to_owned(),
                BTreeMap::from([(1, pointer(5, 3)), (3, pointer(8, 2))]),
            ),
            (
                "0/1".to_owned(),
                BTreeMap::from([(2, pointer(0, 3)), (3, pointer(3, 2))]),
            ),
            ("0/1/x".to_owned(), BTreeMap::from([(3, pointer(3, 2))])),
        ]);
        let source = manifest_vfs_source(&manifest)?;
        let Some(decoded) = decode_with_node(&source)? else {
            return Ok(());
        };
        let decoded: serde_json::Value = serde_json::from_str(&decoded)?;
        assert_eq!(decoded, upstream_vfs_json(&manifest));
        Ok(())
    }

    #[test]
    fn compact_vfs_source_is_smaller_than_json_literal() -> Result<(), PkgError> {
        let vfs = (0..100_u64)
            .map(|index| {
                (
                    format!("/snapshot/project/node_modules/pkg/lib/file{index}.js"),
                    BTreeMap::from([
                        (1, pointer(index * 30, 20)),
                        (3, pointer(index * 30 + 20, 10)),
                    ]),
                )
            })
            .collect();
        let manifest = ProducerManifest {
            entrypoint: "/snapshot/project/index.js".to_owned(),
            symlinks: BTreeMap::new(),
            vfs,
            path_dictionary: BTreeMap::new(),
            payload_size: 3000,
            compression: PayloadCompression::None,
        };
        let compact = manifest_vfs_source(&manifest)?;
        let literal = upstream_vfs_json(&manifest).to_string();
        assert!(compact.len() * 3 < literal.len(), "{compact}");
        Ok(())
    }

    #[test]
    fn dedup_reuses_identical_bytes_and_verifies_content() {
        let mut payload = Vec::new();
        let mut dedup = StripeDedup::default();
        let large_a = [vec![1_u8; 600], vec![2_u8; 100], vec![3_u8; 600]].concat();
        // Same length and same first/last 512 bytes: fingerprint collides.
        let large_b = [vec![1_u8; 600], vec![9_u8; 100], vec![3_u8; 600]].concat();
        let first = dedup.store(&mut payload, b"hello");
        let a = dedup.store(&mut payload, &large_a);
        let b = dedup.store(&mut payload, &large_b);
        let again = dedup.store(&mut payload, b"hello");
        let a_again = dedup.store(&mut payload, &large_a);
        assert_eq!(first, again);
        assert_eq!(a, a_again);
        assert_ne!(a.offset, b.offset);
        assert_eq!(payload.len(), 5 + 1300 + 1300);
        let slice = |pointer: &PayloadPointer| {
            payload
                .get(pointer.offset as usize..(pointer.offset + pointer.size) as usize)
                .map(<[u8]>::to_vec)
        };
        assert_eq!(slice(&b), Some(large_b.clone()));
        assert_eq!(slice(&a_again), Some(large_a.clone()));
    }

    #[cfg(unix)]
    #[test]
    fn explicit_fabricator_path_is_used_for_blob_payload() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp_dir =
            std::env::temp_dir().join(format!("pkg-rust-fabricator-path-{}", std::process::id()));
        let _ignored = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir)?;
        let fabricator = temp_dir.join("fake-node");
        let handler = temp_dir.join("handler.js");
        let args_log = temp_dir.join("fabricator-args.log");
        fs::write(
            &handler,
            format!(
                r#"
const fs = require('fs');
fs.writeFileSync({args_log:?}, process.argv.slice(2).join('\n'));
let stdin = Buffer.alloc(0);
process.stdin.on('data', (chunk) => {{
  stdin = Buffer.concat([stdin, chunk]);
  if (stdin.length < 4) return;
  const snapLength = stdin.readInt32LE(0);
  if (stdin.length < 4 + snapLength + 4) return;
  const bodyLength = stdin.readInt32LE(4 + snapLength);
  if (stdin.length < 4 + snapLength + 4 + bodyLength) return;
  const payload = Buffer.from('TARGET_BYTECODE');
  const header = Buffer.alloc(4);
  header.writeInt32LE(payload.length, 0);
  process.stdout.write(header);
  process.stdout.write(payload);
}});
process.stdin.resume();
"#,
                args_log = args_log.display().to_string()
            ),
        )?;
        fs::write(
            &fabricator,
            format!("#!/bin/sh\nexec node '{}' \"$@\"\n", handler.display()),
        )?;
        let mut permissions = fs::metadata(&fabricator)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&fabricator, permissions)?;

        let bakes = vec!["--prof".to_owned(), "--max-old-space-size=64".to_owned()];
        let produced = write_executable_image_with_fabricator(
            temp_dir.join("out"),
            binary_with_placeholders(),
            PackedOutput {
                entrypoint: "/app.js".to_owned(),
                symlinks: BTreeMap::new(),
                stripes: vec![Stripe {
                    snap: "/app.js".to_owned(),
                    store: StoreKind::Blob,
                    file: None,
                    buffer: Some(b"module.exports = 42;".to_vec()),
                }],
            },
            "%VIRTUAL_FILESYSTEM%\n%DEFAULT_ENTRYPOINT%\n%SYMLINKS%\n%DICT%\n%DOCOMPRESS%",
            ProducerBuildOptions {
                compression: PayloadCompression::None,
                style: PathStyle::Posix,
                bakery: Vec::new(),
                bakes: &bakes,
                fabricator_path: Some(&fabricator),
                fallback_to_source: false,
                native_addons: NativeAddonOptions::default(),
            },
        )?;
        let pointer = produced
            .manifest
            .vfs
            .get("/snapshot/app.js")
            .and_then(|stores| stores.get(&StoreKind::Blob.as_index()))
            .ok_or_else(|| PkgError::Pack("blob payload pointer was missing".to_owned()))?;
        let start = produced.payload_position as usize + pointer.offset as usize;
        let end = start + pointer.size as usize;

        assert_eq!(
            produced
                .bytes
                .get(start..end)
                .ok_or_else(|| PkgError::Pack("payload range was outside image".to_owned()))?,
            b"TARGET_BYTECODE"
        );
        let args = fs::read_to_string(args_log)?;
        assert!(args.contains("--max-old-space-size=64"));
        assert!(!args.contains("--prof"));

        fs::remove_dir_all(temp_dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_blob_fabrication_skips_blob_and_keeps_content()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = std::env::temp_dir().join(format!(
            "pkg-rust-fabricator-failure-{}",
            std::process::id()
        ));
        let _ignored = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir)?;
        let fabricator = temp_dir.join("failing-node");
        fs::write(&fabricator, "#!/bin/sh\nexit 7\n")?;
        let mut permissions = fs::metadata(&fabricator)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&fabricator, permissions)?;

        let produced = write_executable_image_with_fabricator_diagnostics(
            temp_dir.join("out"),
            binary_with_placeholders(),
            PackedOutput {
                entrypoint: "/esm.js".to_owned(),
                symlinks: BTreeMap::new(),
                stripes: vec![
                    Stripe {
                        snap: "/esm.js".to_owned(),
                        store: StoreKind::Blob,
                        file: None,
                        buffer: Some(b"export default 42;".to_vec()),
                    },
                    Stripe {
                        snap: "/esm.js".to_owned(),
                        store: StoreKind::Content,
                        file: None,
                        buffer: Some(b"export default 42;".to_vec()),
                    },
                ],
            },
            "%VIRTUAL_FILESYSTEM%\n%DEFAULT_ENTRYPOINT%\n%SYMLINKS%\n%DICT%\n%DOCOMPRESS%",
            ProducerBuildOptions {
                compression: PayloadCompression::None,
                style: PathStyle::Posix,
                bakery: Vec::new(),
                bakes: &[],
                fabricator_path: Some(&fabricator),
                fallback_to_source: false,
                native_addons: NativeAddonOptions::default(),
            },
        )?;
        assert_eq!(produced.warnings.len(), 1);
        let warning = produced
            .warnings
            .first()
            .ok_or_else(|| PkgError::Pack("bytecode warning was missing".to_owned()))?;
        assert!(matches!(
            warning,
            PackageWarning::BytecodeFabricationFailed { snap, .. } if snap == "/snapshot/esm.js"
        ));
        assert!(
            warning
                .to_cli_message()
                .contains("Failed to generate V8 bytecode for /snapshot/esm.js")
        );
        let produced = produced.executable;

        let stores = produced
            .manifest
            .vfs
            .get("/snapshot/esm.js")
            .ok_or_else(|| PkgError::Pack("content payload pointer was missing".to_owned()))?;
        assert!(!stores.contains_key(&StoreKind::Blob.as_index()));
        let pointer = stores
            .get(&StoreKind::Content.as_index())
            .ok_or_else(|| PkgError::Pack("content payload pointer was missing".to_owned()))?;
        let start = produced.payload_position as usize + pointer.offset as usize;
        let end = start + pointer.size as usize;
        assert_eq!(
            produced
                .bytes
                .get(start..end)
                .ok_or_else(|| PkgError::Pack("payload range was outside image".to_owned()))?,
            b"export default 42;"
        );

        fs::remove_dir_all(temp_dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_blob_fabrication_ships_source_with_fallback_to_source()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = std::env::temp_dir().join(format!(
            "pkg-rust-fabricator-fallback-{}",
            std::process::id()
        ));
        let _ignored = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir)?;
        let fabricator = temp_dir.join("failing-node");
        fs::write(&fabricator, "#!/bin/sh\nexit 7\n")?;
        let mut permissions = fs::metadata(&fabricator)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&fabricator, permissions)?;

        let produced = write_executable_image_with_fabricator_diagnostics(
            temp_dir.join("out"),
            binary_with_placeholders(),
            PackedOutput {
                entrypoint: "/app.js".to_owned(),
                symlinks: BTreeMap::new(),
                stripes: vec![Stripe {
                    snap: "/app.js".to_owned(),
                    store: StoreKind::Blob,
                    file: None,
                    buffer: Some(b"module.exports = 42;".to_vec()),
                }],
            },
            "%VIRTUAL_FILESYSTEM%\n%DEFAULT_ENTRYPOINT%\n%SYMLINKS%\n%DICT%\n%DOCOMPRESS%",
            ProducerBuildOptions {
                compression: PayloadCompression::None,
                style: PathStyle::Posix,
                bakery: Vec::new(),
                bakes: &[],
                fabricator_path: Some(&fabricator),
                fallback_to_source: true,
                native_addons: NativeAddonOptions::default(),
            },
        )?;
        assert_eq!(produced.warnings.len(), 1);
        let warning = produced
            .warnings
            .first()
            .ok_or_else(|| PkgError::Pack("fallback warning was missing".to_owned()))?;
        assert!(matches!(
            warning,
            PackageWarning::BytecodeFallbackToSource { snap, .. } if snap == "/snapshot/app.js"
        ));
        assert!(
            warning
                .to_cli_message()
                .contains("Shipping source instead.")
        );
        let produced = produced.executable;

        let stores = produced
            .manifest
            .vfs
            .get("/snapshot/app.js")
            .ok_or_else(|| PkgError::Pack("payload pointers were missing".to_owned()))?;
        assert!(!stores.contains_key(&StoreKind::Blob.as_index()));
        let pointer = stores
            .get(&StoreKind::Content.as_index())
            .ok_or_else(|| PkgError::Pack("content payload pointer was missing".to_owned()))?;
        let start = produced.payload_position as usize + pointer.offset as usize;
        let end = start + pointer.size as usize;
        assert_eq!(
            produced
                .bytes
                .get(start..end)
                .ok_or_else(|| PkgError::Pack("payload range was outside image".to_owned()))?,
            b"module.exports = 42;"
        );

        fs::remove_dir_all(temp_dir)?;
        Ok(())
    }

    /// Mixed stripes: every third one is a blob, sizes vary so the
    /// largest-first scheduling reorders work relative to stripe order.
    fn mixed_stripes(count: usize) -> Vec<Stripe> {
        (0..count)
            .map(|index| Stripe {
                snap: format!("/dir{}/file{index}.js", index % 5),
                store: if index % 3 == 0 {
                    StoreKind::Blob
                } else {
                    StoreKind::Content
                },
                file: None,
                buffer: Some(
                    format!("module.exports = {index};\n")
                        .repeat(1 + (index * 37) % 200)
                        .into_bytes(),
                ),
            })
            .collect()
    }

    /// Payload bytes, VFS and warned snapshot paths, in stripe order.
    type Layout = (
        Vec<u8>,
        BTreeMap<String, BTreeMap<u8, PayloadPointer>>,
        Vec<String>,
    );

    /// Reference single-threaded layout: the producer before parallelism.
    fn sequential_layout(
        stripes: &[Stripe],
        compression: PayloadCompression,
        fallback_to_source: bool,
    ) -> Result<Layout, PkgError> {
        let mut payload = Vec::new();
        let mut vfs: BTreeMap<String, BTreeMap<u8, PayloadPointer>> = BTreeMap::new();
        let mut dictionary = PathDictionary::default();
        let mut warned = Vec::new();
        for stripe in stripes {
            let snap = snapshotify(&stripe.snap, PathStyle::Posix);
            let mut store = stripe.store;
            if store == StoreKind::Blob {
                warned.push(snap.clone());
                if !fallback_to_source {
                    continue;
                }
                store = StoreKind::Content;
            }
            let offset = payload.len() as u64;
            append_payload(
                &mut payload,
                stripe.buffer.as_deref().unwrap_or_default(),
                compression,
            )?;
            let size = payload.len() as u64 - offset;
            vfs.entry(dictionary.make_key(compression, &snap))
                .or_default()
                .insert(store.as_index(), PayloadPointer { offset, size });
        }
        Ok((payload, vfs, warned))
    }

    #[test]
    fn parallel_payload_matches_sequential_layout() -> Result<(), Box<dyn std::error::Error>> {
        for compression in [
            PayloadCompression::None,
            PayloadCompression::Gzip,
            PayloadCompression::Zstd,
            PayloadCompression::Brotli,
        ] {
            for fallback_to_source in [false, true] {
                let stripes = mixed_stripes(48);
                let (expected_payload, expected_vfs, expected_warned) =
                    sequential_layout(&stripes, compression, fallback_to_source)?;
                // No fabricator path: every blob fails closed without spawning
                // a process, exercising the warning and fallback paths.
                let (manifest, payload, warnings) = build_manifest_and_payload(
                    PackedOutput {
                        entrypoint: "/dir0/file0.js".to_owned(),
                        symlinks: BTreeMap::new(),
                        stripes,
                    },
                    compression,
                    PathStyle::Posix,
                    None,
                    &[],
                    fallback_to_source,
                    &NativeAddonOptions::default(),
                )?;
                assert_eq!(payload, expected_payload, "{compression:?}");
                assert_eq!(manifest.payload_size, payload.len() as u64);
                assert_eq!(manifest.vfs, expected_vfs, "{compression:?}");
                let warned = warnings
                    .iter()
                    .map(|warning| match warning {
                        PackageWarning::BytecodeFallbackToSource { snap, .. }
                            if fallback_to_source =>
                        {
                            Ok(snap.clone())
                        }
                        PackageWarning::BytecodeFabricationFailed { snap, .. }
                            if !fallback_to_source =>
                        {
                            Ok(snap.clone())
                        }
                        other => Err(PkgError::Pack(format!("unexpected warning {other:?}"))),
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                assert_eq!(warned, expected_warned);
            }
        }
        Ok(())
    }

    #[test]
    fn payload_read_error_is_reported_after_earlier_stripes() {
        let mut stripes = mixed_stripes(6);
        stripes.insert(
            3,
            Stripe {
                snap: "/missing.js".to_owned(),
                store: StoreKind::Content,
                file: Some("/nonexistent/pkg-rust-missing-stripe.js".to_owned()),
                buffer: None,
            },
        );
        let result = build_manifest_and_payload(
            PackedOutput {
                entrypoint: "/dir0/file0.js".to_owned(),
                symlinks: BTreeMap::new(),
                stripes,
            },
            PayloadCompression::Gzip,
            PathStyle::Posix,
            None,
            &[],
            false,
            &NativeAddonOptions::default(),
        );
        assert!(matches!(
            result,
            Err(PkgError::Io { path, .. }) if path == "/nonexistent/pkg-rust-missing-stripe.js"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn prebuild_install_caches_native_addon_and_restores_original()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = std::env::temp_dir().join(format!(
            "pkg-rust-prebuild-install-cache-{}",
            std::process::id()
        ));
        let _ignored = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir)?;
        let addon = temp_dir.join("addon.node");
        fs::write(&addon, b"ORIGINAL_NATIVE")?;
        fs::write(
            temp_dir.join("package.json"),
            r#"{"name":"demo","binary":{}}"#,
        )?;
        let prebuild_install = fake_prebuild_install(&temp_dir)?;

        let produced = produce_with_native_addon(
            &temp_dir,
            &addon,
            NativeAddonOptions {
                platform: Some("linux".to_owned()),
                install_platform: Some("linux".to_owned()),
                arch: Some("x64".to_owned()),
                node_version: Some("v18.5.0".to_owned()),
                prebuild_install: Some(prebuild_install),
            },
        )?;

        let native_file = PathBuf::from(format!("{}.linux.v18.5.0", addon.display()));
        assert!(contains_bytes(&produced.bytes, b"GENERATED_NATIVE"));
        assert!(!contains_bytes(&produced.bytes, b"ORIGINAL_NATIVE"));
        assert_eq!(fs::read(&native_file)?, b"GENERATED_NATIVE");
        assert_eq!(fs::read(&addon)?, b"ORIGINAL_NATIVE");
        let args = fs::read_to_string(temp_dir.join("args.txt"))?;
        assert!(args.contains("--platform\nlinux"));
        assert!(args.contains("--arch\nx64"));
        assert!(args.contains("--target\nv18.5.0"));

        fs::remove_dir_all(temp_dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn prebuild_install_skips_target_when_package_uses_napi_versions()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = std::env::temp_dir().join(format!(
            "pkg-rust-prebuild-install-napi-{}",
            std::process::id()
        ));
        let _ignored = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir)?;
        let addon = temp_dir.join("addon.node");
        fs::write(&addon, b"ORIGINAL_NATIVE")?;
        fs::write(
            temp_dir.join("package.json"),
            r#"{"name":"demo","binary":{"napi_versions":[3]}}"#,
        )?;
        let prebuild_install = fake_prebuild_install(&temp_dir)?;

        let produced = produce_with_native_addon(
            &temp_dir,
            &addon,
            NativeAddonOptions {
                platform: Some("linux".to_owned()),
                install_platform: Some("linux".to_owned()),
                arch: Some("x64".to_owned()),
                node_version: Some("v18.5.0".to_owned()),
                prebuild_install: Some(prebuild_install),
            },
        )?;

        assert!(contains_bytes(&produced.bytes, b"GENERATED_NATIVE"));
        let args = fs::read_to_string(temp_dir.join("args.txt"))?;
        assert!(!args.contains("--target"));
        assert_eq!(fs::read(&addon)?, b"ORIGINAL_NATIVE");

        fs::remove_dir_all(temp_dir)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_prebuild_install_falls_back_to_original_addon()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp_dir = std::env::temp_dir().join(format!(
            "pkg-rust-prebuild-install-fallback-{}",
            std::process::id()
        ));
        let _ignored = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir)?;
        let addon = temp_dir.join("addon.node");
        fs::write(&addon, b"ORIGINAL_NATIVE")?;
        fs::write(
            temp_dir.join("package.json"),
            r#"{"name":"demo","binary":{}}"#,
        )?;
        let prebuild_install = temp_dir.join("prebuild-install-fail");
        fs::write(
            &prebuild_install,
            "#!/bin/sh\nprintf BROKEN_NATIVE > addon.node\nprintf failed >&2\nexit 9\n",
        )?;
        let mut permissions = fs::metadata(&prebuild_install)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&prebuild_install, permissions)?;

        let produced = produce_with_native_addon(
            &temp_dir,
            &addon,
            NativeAddonOptions {
                platform: Some("linux".to_owned()),
                install_platform: Some("linux".to_owned()),
                arch: Some("x64".to_owned()),
                node_version: Some("v18.5.0".to_owned()),
                prebuild_install: Some(prebuild_install),
            },
        )?;

        let native_file = PathBuf::from(format!("{}.linux.v18.5.0", addon.display()));
        assert!(contains_bytes(&produced.bytes, b"ORIGINAL_NATIVE"));
        assert!(!contains_bytes(&produced.bytes, b"BROKEN_NATIVE"));
        assert!(!native_file.exists());
        assert_eq!(fs::read(&addon)?, b"ORIGINAL_NATIVE");

        fs::remove_dir_all(temp_dir)?;
        Ok(())
    }

    #[cfg(unix)]
    fn fake_prebuild_install(temp_dir: &Path) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let prebuild_install = temp_dir.join("prebuild-install");
        fs::write(
            &prebuild_install,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > args.txt\nprintf GENERATED_NATIVE > addon.node\n",
        )?;
        let mut permissions = fs::metadata(&prebuild_install)?.permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&prebuild_install, permissions)?;
        Ok(prebuild_install)
    }

    #[cfg(unix)]
    fn produce_with_native_addon(
        temp_dir: &Path,
        addon: &Path,
        native_addons: NativeAddonOptions,
    ) -> Result<ProducedExecutable, PkgError> {
        let file = addon
            .to_str()
            .ok_or_else(|| PkgError::Pack("addon path must be utf-8".to_owned()))?
            .to_owned();
        write_executable_image_with_fabricator(
            temp_dir.join("out"),
            binary_with_placeholders(),
            PackedOutput {
                entrypoint: "/app.js".to_owned(),
                symlinks: BTreeMap::new(),
                stripes: vec![Stripe {
                    snap: "/addon.node".to_owned(),
                    store: StoreKind::Content,
                    file: Some(file),
                    buffer: None,
                }],
            },
            "%VIRTUAL_FILESYSTEM%\n%DEFAULT_ENTRYPOINT%\n%SYMLINKS%\n%DICT%\n%DOCOMPRESS%",
            ProducerBuildOptions {
                compression: PayloadCompression::None,
                style: PathStyle::Posix,
                bakery: Vec::new(),
                bakes: &[],
                fabricator_path: None,
                fallback_to_source: false,
                native_addons,
            },
        )
    }

    #[test]
    fn subslice_finder_matches_naive_search() {
        let haystack =
            b"ab\0// BAKERY x// PAYLOAD_SIZE //\xff\xfe.*+?()[]{}|^$\\// PAYLOAD_SIZE //";
        let needles: [&[u8]; 9] = [
            b"",
            b"a",
            b"\0// BAKERY ",
            b"// PAYLOAD_SIZE //",
            b"\xff\xfe",
            b".*+?()[]{}|^$\\",
            b"//",
            b"missing",
            b"ab\0// BAKERY x// PAYLOAD_SIZE //\xff\xfe.*+?()[]{}|^$\\// PAYLOAD_SIZE //!",
        ];
        for needle in needles {
            for offset in 0..haystack.len() {
                assert_eq!(
                    SubsliceFinder::new(needle).find(&haystack[offset..]),
                    find_subslice(&haystack[offset..], needle),
                    "needle {needle:?} at offset {offset}"
                );
            }
        }
    }

    #[test]
    fn parallel_placeholder_discovery_matches_serial_on_large_binary() {
        let mut binary = vec![b'x'; PARALLEL_DISCOVERY_MIN_LEN];
        // A quoted literal occurrence first (yao-pkg/pkg#86), then the real
        // placeholders, then trailing copies that must be ignored.
        binary.extend_from_slice(b"'// PAYLOAD_SIZE //';");
        binary.extend_from_slice(&binary_with_placeholders());
        binary.extend_from_slice(&binary_with_placeholders());
        assert!(binary.len() >= PARALLEL_DISCOVERY_MIN_LEN);

        let parallel = discover_placeholders(&binary);
        let bakery = bakery_placeholder();
        let serial = PlaceholderSet {
            bakery: discover_placeholder(&binary, &bakery, b'\0'),
            payload_position: discover_placeholder(
                &binary,
                PAYLOAD_POSITION_PLACEHOLDER.as_bytes(),
                b' ',
            ),
            payload_size: discover_placeholder(&binary, PAYLOAD_SIZE_PLACEHOLDER.as_bytes(), b' '),
            prelude_position: discover_placeholder(
                &binary,
                PRELUDE_POSITION_PLACEHOLDER.as_bytes(),
                b' ',
            ),
            prelude_size: discover_placeholder(&binary, PRELUDE_SIZE_PLACEHOLDER.as_bytes(), b' '),
        };
        assert_eq!(parallel, serial);
        let real_start = PARALLEL_DISCOVERY_MIN_LEN + b"'// PAYLOAD_SIZE //';".len();
        assert_eq!(
            parallel.bakery.map(|placeholder| placeholder.position),
            Some(real_start)
        );
        assert_eq!(
            parallel
                .payload_size
                .map(|placeholder| placeholder.position),
            Some(real_start + bakery.len() + PAYLOAD_POSITION_PLACEHOLDER.len())
        );
    }

    #[test]
    fn settling_prefix_placeholders_matches_full_image_discovery() {
        let full = binary_with_placeholders();
        let cases: Vec<(Vec<u8>, Vec<u8>)> = vec![
            // Everything final inside the prefix; payload copies are ignored.
            (full.clone(), full.clone()),
            // Prefix holds only quoted literals; the real sites are in the payload.
            (
                b"x'// PAYLOAD_SIZE //'// PRELUDE_SIZE //".to_vec(),
                full.clone(),
            ),
            // Quoted literal in the prefix and no later occurrence anywhere.
            (b"x'// PAYLOAD_POSITION //".to_vec(), b"tail".to_vec()),
            // Placeholder straddling the prefix/payload boundary.
            (b"abc// PRELUDE_".to_vec(), b"SIZE //rest".to_vec()),
            // Nothing in the prefix at all.
            (b"plain".to_vec(), full.clone()),
            (Vec::new(), Vec::new()),
        ];
        for (prefix, payload) in cases {
            let mut image = prefix.clone();
            image.extend_from_slice(&payload);
            assert_eq!(
                settle_placeholders(discover_placeholder_array(&prefix), &image),
                discover_placeholders(&image),
                "prefix {:?}",
                String::from_utf8_lossy(&prefix)
            );
        }
    }

    fn contains_bytes(bytes: &[u8], needle: &[u8]) -> bool {
        bytes.windows(needle.len()).any(|window| window == needle)
    }

    fn binary_with_placeholders() -> Vec<u8> {
        let mut binary = vec![0_u8];
        for _index in 0..20 {
            binary.extend_from_slice(b"// BAKERY ");
        }
        binary.extend_from_slice(b"// PAYLOAD_POSITION //");
        binary.extend_from_slice(b"// PAYLOAD_SIZE //");
        binary.extend_from_slice(b"// PRELUDE_POSITION //");
        binary.extend_from_slice(b"// PRELUDE_SIZE //");
        binary
    }
}
