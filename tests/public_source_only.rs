#![allow(missing_docs)]

//! Store selection for `--public-source-only`: files that already ship their
//! source drop the duplicate bytecode blob; everything else is unchanged.

use std::fs;
use std::path::PathBuf;

use pkg_rust::{Marker, PackageJson, PkgError, StoreKind, WalkerParams, walk};

fn empty_marker() -> Result<Marker, PkgError> {
    let package = PackageJson::parse("{}")
        .map_err(|error| PkgError::Resolve(format!("test package parse failed: {error}")))?;
    Ok(Marker::new(package))
}

#[test]
fn public_source_only_drops_bytecode_only_where_source_ships() -> Result<(), PkgError> {
    let fixture_dir = PathBuf::from("test/test-50-public-source-only");
    let entrypoint = fixture_dir.join("test-x-index.js");
    let public_file = fixture_dir.join("node_modules/pubdep/index.js");
    let files_entry = fixture_dir.join("node_modules/filesdep/lib/index.js");
    let files_helper = fixture_dir.join("node_modules/filesdep/lib/helper.js");
    let marker = || Marker::from_package_path(fixture_dir.join("package.json"));

    // Default: disclosed sources ship next to their bytecode (upstream parity).
    assert!(!WalkerParams::new().public_source_only);
    let default_output = walk(
        marker()?,
        &entrypoint,
        None,
        WalkerParams::new().with_root(&fixture_dir),
    )?;
    for file in [&public_file, &files_entry, &files_helper] {
        assert!(
            default_output.contains_store(file, StoreKind::Blob),
            "{file:?}"
        );
        assert!(
            default_output.contains_store(file, StoreKind::Content),
            "{file:?}"
        );
    }
    assert!(default_output.contains_store(&entrypoint, StoreKind::Blob));
    assert!(!default_output.contains_store(&entrypoint, StoreKind::Content));

    let output = walk(
        marker()?,
        &entrypoint,
        None,
        WalkerParams::new()
            .with_root(&fixture_dir)
            .with_public_source_only(true),
    )?;
    for file in [&public_file, &files_entry, &files_helper] {
        assert!(!output.contains_store(file, StoreKind::Blob), "{file:?}");
        assert!(output.contains_store(file, StoreKind::Content), "{file:?}");
    }
    // Private code without shipped source keeps its bytecode and stays hidden.
    assert!(output.contains_store(&entrypoint, StoreKind::Blob));
    assert!(!output.contains_store(&entrypoint, StoreKind::Content));
    // The shipped source is still the blob step's processed body (shebang
    // stripped), exactly what `--no-bytecode` would ship.
    let body = output
        .record(&files_helper)
        .and_then(|record| record.body.as_ref())
        .map(|body| String::from_utf8_lossy(body).into_owned())
        .ok_or_else(|| PkgError::Resolve("missing filesdep helper body".to_owned()))?;
    assert!(!body.contains("#!/usr/bin/env node"));
    assert!(body.contains("function sum(a, b)"));
    // Every other walk detail (records, warnings, task order) is unchanged.
    assert_eq!(output.task_log, default_output.task_log);
    assert_eq!(output.warnings, default_output.warnings);
    assert_eq!(
        output.records.keys().collect::<Vec<_>>(),
        default_output.records.keys().collect::<Vec<_>>()
    );

    let refined = pkg_rust::refine_walked(output, &entrypoint, pkg_rust::PathStyle::Posix);
    let packed = pkg_rust::pack(refined, true)?;
    let public_stores = packed
        .stripes
        .iter()
        .filter(|stripe| stripe.snap.ends_with("pubdep/index.js"))
        .map(|stripe| stripe.store)
        .collect::<Vec<_>>();
    assert!(public_stores.contains(&StoreKind::Content));
    assert!(!public_stores.contains(&StoreKind::Blob));
    Ok(())
}

#[test]
fn public_source_only_keeps_dictionary_patches_and_esm_transforms()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture_dir = std::env::temp_dir().join(format!(
        "pkg-rust-public-source-only-{}",
        std::process::id()
    ));
    let _ignored = fs::remove_dir_all(&fixture_dir);
    let rc_dir = fixture_dir.join("node_modules/rc");
    let esm_dir = fixture_dir.join("node_modules/esm-dep");
    fs::create_dir_all(rc_dir.join("lib"))?;
    fs::create_dir_all(&esm_dir)?;
    fs::write(
        fixture_dir.join("app.js"),
        "require('rc');\nrequire('esm-dep');\n",
    )?;
    // `rc` has a built-in dictionary entry (a patch), so its source ships.
    fs::write(
        rc_dir.join("package.json"),
        r#"{"name":"rc","main":"index.js"}"#,
    )?;
    fs::write(rc_dir.join("index.js"), "require('./lib/utils');\n")?;
    fs::write(
        rc_dir.join("lib/utils.js"),
        "module.exports = process.cwd();\n",
    )?;
    fs::write(
        esm_dir.join("package.json"),
        r#"{"name":"esm-dep","license":"MIT","type":"module","main":"index.js"}"#,
    )?;
    fs::write(esm_dir.join("index.js"), "export default 42;\n")?;

    let output = walk(
        empty_marker()?,
        fixture_dir.join("app.js"),
        None,
        WalkerParams::new()
            .with_root(&fixture_dir)
            .with_public_source_only(true),
    )?;
    let utils = rc_dir.join("lib/utils.js");
    assert!(!output.contains_store(&utils, StoreKind::Blob));
    assert!(output.contains_store(&utils, StoreKind::Content));
    let patched = output
        .record(&utils)
        .and_then(|record| record.body.as_ref())
        .map(|body| String::from_utf8_lossy(body).into_owned())
        .ok_or("missing rc utils body")?;
    assert!(patched.contains("require('path').dirname(require.main.filename)"));

    let esm = esm_dir.join("index.js");
    assert!(!output.contains_store(&esm, StoreKind::Blob));
    assert!(output.contains_store(&esm, StoreKind::Content));
    let esm_record = output.record(&esm).ok_or("missing esm record")?;
    assert!(esm_record.was_transformed);
    let transformed = esm_record
        .body
        .as_ref()
        .map(|body| String::from_utf8_lossy(body).into_owned())
        .ok_or("missing esm body")?;
    assert!(!transformed.contains("export default"));

    // The private entrypoint keeps bytecode only.
    let app = fixture_dir.join("app.js");
    assert!(output.contains_store(&app, StoreKind::Blob));
    assert!(!output.contains_store(&app, StoreKind::Content));

    fs::remove_dir_all(&fixture_dir)?;
    Ok(())
}

#[test]
fn public_source_only_resolves_from_cli_and_config() -> Result<(), Box<dyn std::error::Error>> {
    use std::ffi::OsString;

    let temp_root = std::env::temp_dir().join(format!(
        "pkg-rust-public-source-only-plan-{}",
        std::process::id()
    ));
    let _ignored = fs::remove_dir_all(&temp_root);
    fs::create_dir_all(&temp_root)?;
    fs::write(temp_root.join("app.js"), "console.log('ok');\n")?;
    let args = |extra: &[&str]| {
        let mut args = vec![
            OsString::from("--targets"),
            OsString::from("node22-linux-x64"),
            OsString::from("--output"),
            OsString::from(temp_root.join("out").as_os_str()),
        ];
        args.extend(extra.iter().map(OsString::from));
        args.push(OsString::from(temp_root.join("app.js").as_os_str()));
        args
    };

    // Off by default.
    assert!(!pkg_rust::plan_package(args(&[]))?.public_source_only);
    assert!(pkg_rust::plan_package(args(&["--public-source-only"]))?.public_source_only);

    // Config key, with CLI precedence.
    fs::write(temp_root.join(".pkgrc"), r#"{"publicSourceOnly":true}"#)?;
    assert!(pkg_rust::plan_package(args(&[]))?.public_source_only);
    assert!(!pkg_rust::plan_package(args(&["--no-public-source-only"]))?.public_source_only);

    fs::remove_dir_all(temp_root)?;
    Ok(())
}
