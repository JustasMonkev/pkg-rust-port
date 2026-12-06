#![allow(missing_docs)]

use std::path::{Path, PathBuf};

use criterion::{Criterion, criterion_group, criterion_main};
use pkg_rust::{
    Compression, Marker, PackageJson, PackedOutput, PathStyle, PkgError, WalkerParams, pack,
    prelude_template, produce_manifest, refine_walked, render_prelude, walk,
};
use std::hint::black_box;

fn empty_marker() -> Result<Marker, PkgError> {
    let package = PackageJson::parse("{}")
        .map_err(|error| PkgError::Resolve(format!("benchmark package parse failed: {error}")))?;
    Ok(Marker::new(package))
}

fn packed_fixture(fixture_dir: &Path, entrypoint: &Path) -> Result<PackedOutput, PkgError> {
    let walked = walk(
        empty_marker()?,
        entrypoint,
        None,
        WalkerParams::new().with_root(fixture_dir),
    )?;
    let refined = refine_walked(walked, entrypoint, PathStyle::Posix);
    pack(refined, true)
}

/// Pack with bytecode disabled and the top-level source disclosed, so the
/// stripes are content (not blob). The producer then never spawns `node`, which
/// isolates the Rust-side assembly + compression cost.
fn packed_content_fixture(fixture_dir: &Path, entrypoint: &Path) -> Result<PackedOutput, PkgError> {
    let walked = walk(
        empty_marker()?,
        entrypoint,
        None,
        WalkerParams::new()
            .with_root(fixture_dir)
            .with_public_toplevel(true),
    )?;
    let refined = refine_walked(walked, entrypoint, PathStyle::Posix);
    pack(refined, false)
}

/// Number of first-party modules in the synthetic medium fixture.
const SYNTHETIC_MODULES: usize = 2_000;
/// Modules per first-party directory, so directory listings stay realistic.
const SYNTHETIC_MODULES_PER_DIR: usize = 50;
/// `node_modules` packages in the synthetic fixture (one is scoped).
const SYNTHETIC_PACKAGES: [&str; 6] = [
    "alpha",
    "bravo",
    "charlie",
    "delta",
    "echo",
    "@scope/foxtrot",
];
/// Internal files per synthetic package, required from its `main`.
const SYNTHETIC_PACKAGE_FILES: usize = 20;

fn synthetic_module_path(index: usize) -> String {
    format!(
        "src/group{:02}/module{index:04}.js",
        index / SYNTHETIC_MODULES_PER_DIR
    )
}

fn synthetic_relative_require(from: usize, to: usize) -> String {
    let from_dir = from / SYNTHETIC_MODULES_PER_DIR;
    let to_dir = to / SYNTHETIC_MODULES_PER_DIR;
    if from_dir == to_dir {
        format!("./module{to:04}.js")
    } else {
        format!("../group{to_dir:02}/module{to:04}")
    }
}

/// Generate a medium-sized project in `root`: an entrypoint, `SYNTHETIC_MODULES`
/// first-party modules wired as a binary tree of `require` calls (with both
/// extensionful and extensionless specifiers), a JSON data file, and a handful
/// of `node_modules` packages with their own `package.json` and internal files.
/// Everything is reachable from `index.js`, so walk/refine/pack/produce see
/// roughly 2,150 files without needing network access or an `npm install`.
fn write_synthetic_project(root: &Path) -> std::io::Result<PathBuf> {
    use std::fs;

    fs::write(
        root.join("package.json"),
        r#"{"name":"synthetic-medium","version":"1.0.0","main":"index.js"}"#,
    )?;
    fs::write(
        root.join("index.js"),
        "'use strict';\nconst root = require('./src/group00/module0000.js');\n\
         const data = require('./data/config.json');\nmodule.exports = { root, data };\n",
    )?;
    fs::create_dir_all(root.join("data"))?;
    fs::write(
        root.join("data/config.json"),
        r#"{"answer":42,"names":["a","b","c"]}"#,
    )?;

    for index in 0..SYNTHETIC_MODULES {
        let path = root.join(synthetic_module_path(index));
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut source = format!("'use strict';\n// synthetic module {index}\n");
        for child in [2 * index + 1, 2 * index + 2] {
            if child < SYNTHETIC_MODULES {
                source.push_str(&format!(
                    "exports.m{child} = require('{}');\n",
                    synthetic_relative_require(index, child)
                ));
            }
        }
        if index % 97 == 0 {
            let package = SYNTHETIC_PACKAGES[index % SYNTHETIC_PACKAGES.len()];
            source.push_str(&format!("exports.dep = require('{package}');\n"));
        }
        source.push_str(&format!(
            "exports.value = function value{index}(input) {{\n  return [input, {index}].join(':');\n}};\n"
        ));
        fs::write(path, source)?;
    }

    for package in SYNTHETIC_PACKAGES {
        let package_dir = root.join("node_modules").join(package);
        fs::create_dir_all(package_dir.join("lib"))?;
        fs::write(
            package_dir.join("package.json"),
            format!(r#"{{"name":"{package}","version":"1.2.3","main":"lib/index.js"}}"#),
        )?;
        let mut main = String::from("'use strict';\n");
        for file in 0..SYNTHETIC_PACKAGE_FILES {
            main.push_str(&format!("exports.u{file} = require('./util{file}');\n"));
            fs::write(
                package_dir.join(format!("lib/util{file}.js")),
                format!(
                    "module.exports = function util{file}() {{ return '{package}:{file}'; }};\n"
                ),
            )?;
        }
        fs::write(package_dir.join("lib/index.js"), main)?;
    }

    Ok(root.join("index.js"))
}

/// Full classic pipeline on the synthetic fixture with every file disclosed, so
/// the producer only assembles content stripes and never spawns `node`.
fn synthetic_pipeline(
    root: &Path,
    entrypoint: &Path,
    compression: Compression,
) -> Result<pkg_rust::ProducerManifest, PkgError> {
    let walked = walk(
        empty_marker()?,
        entrypoint,
        None,
        WalkerParams::new()
            .with_root(root)
            .with_public_toplevel(true)
            .with_public_packages(["*"]),
    )?;
    let refined = refine_walked(walked, entrypoint, PathStyle::Posix);
    let packed = pack(refined, false)?;
    produce_manifest(packed, compression, PathStyle::Posix)
}

fn synthetic_benchmarks(criterion: &mut Criterion) {
    let temp = require(
        tempfile::tempdir(),
        "failed to create synthetic fixture dir",
    );
    let root = temp.path().to_path_buf();
    let entrypoint = require(
        write_synthetic_project(&root),
        "failed to write synthetic fixture",
    );

    // Sanity-check the fixture once so a silently broken generator (e.g. an
    // unresolved require) cannot turn the benchmark into a no-op.
    let manifest = require(
        synthetic_pipeline(&root, &entrypoint, Compression::None),
        "failed to package synthetic fixture",
    );
    let expected_files =
        SYNTHETIC_MODULES + SYNTHETIC_PACKAGES.len() * (SYNTHETIC_PACKAGE_FILES + 2);
    let content_index = pkg_rust::StoreKind::Content.as_index();
    let content_files = manifest
        .vfs
        .values()
        .filter(|stores| stores.contains_key(&content_index))
        .count();
    if content_files < expected_files {
        eprintln!(
            "synthetic fixture only packaged {content_files} content files, expected at least {expected_files}"
        );
        std::process::exit(1);
    }

    let mut group = criterion.benchmark_group("synthetic_medium");
    group.sample_size(10);
    group.bench_function("walk_refine_pack_produce_none", |bencher| {
        bencher.iter(|| {
            let result =
                synthetic_pipeline(black_box(&root), black_box(&entrypoint), Compression::None);
            black_box(require(
                result,
                "failed to run synthetic pipeline benchmark",
            ))
        });
    });

    // Refine + pack in isolation (walk output cloned per iteration) so a
    // regression in the cheap middle stages is not hidden by walk noise.
    let walked = require(
        walk(
            require(empty_marker(), "failed to build marker"),
            &entrypoint,
            None,
            WalkerParams::new()
                .with_root(&root)
                .with_public_toplevel(true)
                .with_public_packages(["*"]),
        ),
        "failed to walk synthetic fixture",
    );
    group.bench_function("refine_pack", |bencher| {
        bencher.iter_batched(
            || walked.clone(),
            |input| {
                let refined = refine_walked(input, black_box(&entrypoint), PathStyle::Posix);
                black_box(require(
                    pack(refined, false),
                    "failed to run synthetic refine/pack benchmark",
                ))
            },
            criterion::BatchSize::LargeInput,
        );
    });
    group.finish();
}

fn require<T, E: std::fmt::Display>(result: Result<T, E>, context: &str) -> T {
    match result {
        Ok(value) => value,
        Err(error) => {
            eprintln!("{context}: {error}");
            std::process::exit(1);
        }
    }
}

fn packaging_benchmarks(criterion: &mut Criterion) {
    let fixture_dir = PathBuf::from("test/test-50-require-resolve");
    let entrypoint = fixture_dir.join("test-x-index.js");

    criterion.bench_function("walk_refine_pack_require_resolve_fixture", |bencher| {
        bencher.iter(|| {
            let result = packed_fixture(black_box(&fixture_dir), black_box(&entrypoint));
            black_box(require(result, "failed to run walk/refine/pack benchmark"))
        });
    });

    // Fabrication-free payload assembly: bytecode disabled means content stripes
    // only, so the producer never spawns `node`. Producing a manifest from
    // bytecode stripes fails closed without an external fabricator, so these
    // content benches isolate the Rust-side assembly + compression cost across
    // every compression algorithm.
    let packed_content = require(
        packed_content_fixture(&fixture_dir, &entrypoint),
        "failed to build content-only benchmark fixture",
    );
    for (label, compression) in [
        ("none", Compression::None),
        ("gzip", Compression::Gzip),
        ("brotli", Compression::Brotli),
    ] {
        let name = format!("produce_manifest_{label}_content_only_require_resolve_fixture");
        criterion.bench_function(&name, |bencher| {
            bencher.iter_batched(
                || packed_content.clone(),
                |input| {
                    let result = produce_manifest(
                        black_box(input),
                        black_box(compression),
                        black_box(PathStyle::Posix),
                    );
                    black_box(require(
                        result,
                        "failed to run content-only manifest benchmark",
                    ))
                },
                criterion::BatchSize::SmallInput,
            );
        });
    }

    // Render the runtime prelude from a real manifest -- this is on the hot path
    // of every executable image write.
    let manifest = require(
        produce_manifest(packed_content.clone(), Compression::Gzip, PathStyle::Posix),
        "failed to build benchmark manifest",
    );
    let template = prelude_template(false);
    criterion.bench_function("render_prelude_require_resolve_fixture", |bencher| {
        bencher.iter(|| {
            let result = render_prelude(black_box(&template), black_box(&manifest));
            black_box(require(result, "failed to run prelude render benchmark"))
        });
    });

    criterion.bench_function("prelude_template_release", |bencher| {
        bencher.iter(|| black_box(prelude_template(black_box(false))));
    });

    criterion.bench_function("prelude_template_debug", |bencher| {
        bencher.iter(|| black_box(prelude_template(black_box(true))));
    });
}

criterion_group!(benches, packaging_benchmarks, synthetic_benchmarks);
criterion_main!(benches);
