//! Rust port of `pkg`.
//!
//! This crate is being ported from the JavaScript implementation in small,
//! parity-tested slices. The public API starts with typed equivalents of the
//! original CLI seams and grows only as each JS behavior is covered by Rust
//! tests.
//!
//! # Example
//!
//! ```
//! use pkg_rust::{Compression, StoreKind};
//!
//! # fn main() -> Result<(), pkg_rust::CompressionParseError> {
//! let compression: Compression = "gzip".parse()?;
//! assert_eq!(compression, Compression::Gzip);
//! assert_eq!(StoreKind::Blob.as_index(), 0);
//! # Ok(())
//! # }
//! ```

mod cli;
mod common;
mod compress;
mod config;
mod detect;
mod dictionary;
mod elf_compact;
mod error;
mod esm;
mod fabricate;
mod fetch;
mod fsx;
mod macho;
mod pack;
mod package;
mod prelude;
mod prelude_assets;
mod produce;
mod refine;
mod resolve;
mod sea;
mod sea_inject;
mod target;
mod walk;

pub use crate::cli::{PackagePlan, PlannedOutput, exec, plan_package};
pub use crate::common::{
    AliasKind, PathStyle, StoreKind, inside_snapshot, normalize_path_text, remove_uplevels,
    retrieve_denominator, snapshotify, strip_snapshot, substitute_denominator,
};
pub use crate::compress::{Compression, CompressionLevelError, CompressionParseError};
pub use crate::config::{BinField, PackageJson, PackageJsonError, PkgConfig, StringOrList};
pub use crate::detect::{
    Derivative, DetectedUse, DetectionKind, detect, non_literal_and_cwd_debug_lines,
    successful_debug_lines,
};
pub use crate::dictionary::{
    DictionaryDependency, DictionaryEntry, DictionaryLog, active_dependencies,
    apply_dictionary_entry, lookup_dictionary,
};
pub use crate::error::PkgError;
pub use crate::fabricate::{
    FabricateRequest, FabricatorPool, fabricate, fabricate_twice, shutdown_fabricators,
};
pub use crate::fetch::{BinaryKind, PkgFetchCache, SourceBuildRequirement};
pub use crate::fsx::plus_x;
pub use crate::macho::{patch_macho_executable, sign_macho_executable};
pub use crate::pack::{PackedOutput, Stripe, pack};
pub use crate::package::{
    PackageBuild, ProducedOutput, TargetBinary, TargetBinaryProvider, build_package_with_provider,
    fabricator_for_target,
};
pub use crate::prelude::{PKG_VERSION, prelude_template};
pub use crate::produce::{
    PayloadPointer, Placeholder, PlaceholderKind, PlaceholderSet, PlaceholderValues,
    ProducedExecutable, ProducerManifest, discover_placeholders, inject_placeholders,
    produce_executable_image, produce_manifest, render_prelude, write_executable_image,
};
pub use crate::refine::{RefinedOutput, SymlinkMap, refine, refine_walked};
pub use crate::resolve::{
    ResolveOptions, ResolvedModule, resolve_module, resolve_module_with_metadata,
};
pub use crate::sea::{
    sea_assert_host_node_version, sea_assert_single_target_major, sea_node_arch,
    sea_node_archive_filename, sea_node_dist_urls, sea_node_os,
    sea_pick_matching_host_target_index, sea_resolve_min_target_major,
    sea_validate_node_version_format,
};
pub use crate::target::{
    Arch, NodeTarget, ParsedTargets, Platform, TargetDefaults, TargetParseError, output_names,
    parse_targets,
};
pub use crate::walk::{
    FileRecord, FileStat, Marker, PackageWarning, WalkOutput, WalkTaskRecord, WalkerParams, walk,
};
