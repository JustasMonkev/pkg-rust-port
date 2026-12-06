#![allow(missing_docs)]

use std::fs;
use std::path::PathBuf;

use pkg_rust::{
    Marker, PackageJson, PathStyle, PkgError, StoreKind, WalkerParams, pack, refine_walked, walk,
};

fn empty_marker() -> Result<Marker, PkgError> {
    let package = PackageJson::parse("{}")
        .map_err(|error| PkgError::Resolve(format!("test package parse failed: {error}")))?;
    Ok(Marker::new(package))
}

#[test]
fn packs_content_links_and_stat_stripes() -> Result<(), PkgError> {
    let fixture_dir = PathBuf::from("test/test-50-require-resolve");
    let entrypoint = fixture_dir.join("test-x-index.js");
    let walked = walk(
        empty_marker()?,
        &entrypoint,
        None,
        WalkerParams::new().with_root(&fixture_dir),
    )?;
    let refined = refine_walked(walked, &entrypoint, PathStyle::Posix);
    let packed = pack(refined, true)?;

    assert_eq!(packed.entrypoint, "/test-x-index.js");
    assert!(packed.stripes.iter().any(|stripe| {
        stripe.snap == "/test-z-require-content.css"
            && stripe.store == StoreKind::Content
            && stripe.buffer.is_some()
    }));
    assert!(packed.stripes.iter().any(|stripe| {
        stripe.snap == "/"
            && stripe.store == StoreKind::Links
            && stripe
                .buffer
                .as_ref()
                .is_some_and(|buffer| buffer == br#"["test-x-index.js","test-y-resolve.any","test-z-require-code-1.js","test-z-require-code-2.js","test-z-require-code-3.js","test-z-require-code-4.js","test-z-require-content.css","test-z-require-json-1.json","test-z-require-json-2.json","test-z-require-json-3.json","test-z-require-json-4.json","test-z-require-json-5.json"]"#)
    }));
    assert!(packed.stripes.iter().any(|stripe| {
        stripe.snap == "/test-x-index.js"
            && stripe.store == StoreKind::Stat
            && stripe.buffer.is_some()
    }));
    let stat_text = packed
        .stripes
        .iter()
        .find(|stripe| stripe.snap == "/test-x-index.js" && stripe.store == StoreKind::Stat)
        .and_then(|stripe| stripe.buffer.as_ref())
        .and_then(|buffer| std::str::from_utf8(buffer).ok())
        .ok_or_else(|| PkgError::Pack("test stat stripe missing".to_owned()))?;
    // Compact `[flags,size,mode]`; flag 1 = regular file. The runtime prelude
    // expands it to the upstream `isFileValue`/... object.
    let stat: Vec<u64> = serde_json::from_str(stat_text)
        .map_err(|error| PkgError::Pack(format!("stat stripe is not compact json: {error}")))?;
    assert_eq!(stat.len(), 3);
    assert_eq!(stat[0], 1);
    let metadata = fs::metadata(fixture_dir.join("test-x-index.js"))
        .map_err(|error| PkgError::Pack(error.to_string()))?;
    assert_eq!(stat[1], metadata.len());
    Ok(())
}

#[test]
fn no_bytecode_requires_content_for_blob_records() -> Result<(), PkgError> {
    let fixture_dir = PathBuf::from("test/test-50-require-resolve");
    let entrypoint = fixture_dir.join("test-x-index.js");
    let walked = walk(
        empty_marker()?,
        &entrypoint,
        None,
        WalkerParams::new().with_root(&fixture_dir),
    )?;
    let refined = refine_walked(walked, &entrypoint, PathStyle::Posix);
    let error = pack(refined, false).err();

    assert!(matches!(error, Some(PkgError::Pack(message)) if message.contains("--no-bytecode")));
    Ok(())
}

#[test]
fn blob_and_content_records_keep_shebang_stripped_body() -> Result<(), Box<dyn std::error::Error>> {
    let fixture_dir = std::env::temp_dir().join(format!(
        "pkg-rust-pack-shebang-public-{}",
        std::process::id()
    ));
    let package_dir = fixture_dir.join("node_modules/dep");
    let bin_dir = package_dir.join("bin");
    let _ignored = fs::remove_dir_all(&fixture_dir);
    fs::create_dir_all(&bin_dir)?;
    fs::write(fixture_dir.join("app.js"), "require('dep/bin/cmd.js');\n")?;
    fs::write(
        package_dir.join("package.json"),
        r#"{"name":"dep","main":"bin/cmd.js"}"#,
    )?;
    fs::write(
        bin_dir.join("cmd.js"),
        "#!/usr/bin/env node\nmodule.exports = 42;\n",
    )?;

    let entrypoint = fixture_dir.join("app.js");
    let walked = walk(
        empty_marker()?,
        &entrypoint,
        None,
        WalkerParams::new()
            .with_root(&fixture_dir)
            .with_public_packages(["dep"]),
    )?;
    let refined = refine_walked(walked, &entrypoint, PathStyle::Posix);
    let packed = pack(refined, true)?;
    let blob = packed
        .stripes
        .iter()
        .find(|stripe| {
            stripe.snap == "/node_modules/dep/bin/cmd.js" && stripe.store == StoreKind::Blob
        })
        .and_then(|stripe| stripe.buffer.as_ref())
        .ok_or_else(|| PkgError::Pack("test blob stripe missing".to_owned()))?;

    assert_eq!(blob, b"module.exports = 42;\n");

    fs::remove_dir_all(&fixture_dir)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn carries_walker_symlinks_into_packed_output() -> Result<(), Box<dyn std::error::Error>> {
    let fixture_dir =
        std::env::temp_dir().join(format!("pkg-rust-pack-symlink-{}", std::process::id()));
    let real_file = fixture_dir.join("real.js");
    let link_file = fixture_dir.join("link.js");
    let _ignored = fs::remove_dir_all(&fixture_dir);
    fs::create_dir_all(&fixture_dir)?;
    fs::write(&real_file, "'use strict';\nmodule.exports = 1;\n")?;
    std::os::unix::fs::symlink(&real_file, &link_file)?;

    let walked = walk(
        empty_marker()?,
        &link_file,
        None,
        WalkerParams::new().with_root(&fixture_dir),
    )?;
    let refined = refine_walked(walked, &link_file, PathStyle::Posix);
    let packed = pack(refined, true)?;

    assert_eq!(packed.entrypoint, "/real.js");
    assert_eq!(
        packed.symlinks.get("/link.js").map(String::as_str),
        Some("/real.js")
    );

    fs::remove_dir_all(&fixture_dir)?;
    Ok(())
}

#[test]
fn transformed_mjs_records_are_renamed_to_js_in_snapshot() -> Result<(), Box<dyn std::error::Error>>
{
    let temp_root = std::env::temp_dir().join(format!("pkg-rust-esm-pack-{}", std::process::id()));
    let _ignored = std::fs::remove_dir_all(&temp_root);
    std::fs::create_dir_all(&temp_root)?;
    std::fs::write(
        temp_root.join("entry.mjs"),
        "import { helper } from './helper.mjs';\nconsole.log(helper());\n",
    )?;
    std::fs::write(
        temp_root.join("helper.mjs"),
        "export function helper() { return 42; }\n",
    )?;

    let package = pkg_rust::PackageJson::parse("{}")
        .map_err(|error| pkg_rust::PkgError::Cli(error.to_string()))?;
    let entrypoint = temp_root.join("entry.mjs");
    let walked = pkg_rust::walk(
        pkg_rust::Marker::new(package),
        &entrypoint,
        None,
        pkg_rust::WalkerParams::new().with_root(&temp_root),
    )?;
    let refined = pkg_rust::refine_walked(walked, &entrypoint, pkg_rust::PathStyle::Posix);
    let packed = pkg_rust::pack(refined, true)?;

    assert!(
        packed.entrypoint.ends_with("entry.js"),
        "entrypoint {} should be renamed to .js",
        packed.entrypoint
    );
    assert!(
        packed
            .stripes
            .iter()
            .all(|stripe| !stripe.snap.ends_with(".mjs")),
        "no snapshot path should keep the .mjs extension"
    );
    let entry_blob = packed
        .stripes
        .iter()
        .find(|stripe| {
            stripe.snap.ends_with("entry.js") && stripe.store == pkg_rust::StoreKind::Blob
        })
        .ok_or("missing transformed entry blob")?;
    let body = String::from_utf8_lossy(
        entry_blob
            .buffer
            .as_deref()
            .ok_or("entry blob should carry a transformed buffer")?,
    );
    assert!(
        body.contains(r#"require("./helper.js")"#),
        "transformed body: {body}"
    );
    assert!(!body.contains("import {"));

    std::fs::remove_dir_all(&temp_root)?;
    Ok(())
}

#[test]
fn transformed_type_module_js_rewrites_mjs_requires() -> Result<(), Box<dyn std::error::Error>> {
    let temp_root =
        std::env::temp_dir().join(format!("pkg-rust-esm-typemod-{}", std::process::id()));
    let _ignored = std::fs::remove_dir_all(&temp_root);
    std::fs::create_dir_all(&temp_root)?;
    std::fs::write(temp_root.join("package.json"), r#"{"type":"module"}"#)?;
    std::fs::write(
        temp_root.join("index.js"),
        "import { helper } from './dep.mjs';\nconsole.log(helper());\n",
    )?;
    std::fs::write(
        temp_root.join("dep.mjs"),
        "export function helper() { return 9; }\n",
    )?;

    let package = pkg_rust::PackageJson::parse(r#"{"type":"module"}"#)
        .map_err(|error| pkg_rust::PkgError::Cli(error.to_string()))?;
    let entrypoint = temp_root.join("index.js");
    let walked = pkg_rust::walk(
        pkg_rust::Marker::new(package),
        &entrypoint,
        None,
        pkg_rust::WalkerParams::new().with_root(&temp_root),
    )?;
    let refined = pkg_rust::refine_walked(walked, &entrypoint, pkg_rust::PathStyle::Posix);
    let packed = pkg_rust::pack(refined, true)?;

    // The transformed .js entry keeps its name, while its .mjs dependency is
    // renamed; the entry's require must point at the renamed snapshot.
    assert!(packed.entrypoint.ends_with("index.js"));
    assert!(
        packed
            .stripes
            .iter()
            .any(|stripe| stripe.snap.ends_with("dep.js")),
        "dep.mjs should be renamed to dep.js in the snapshot"
    );
    let entry_blob = packed
        .stripes
        .iter()
        .find(|stripe| {
            stripe.snap.ends_with("index.js") && stripe.store == pkg_rust::StoreKind::Blob
        })
        .ok_or("missing transformed entry blob")?;
    let body = String::from_utf8_lossy(
        entry_blob
            .buffer
            .as_deref()
            .ok_or("entry blob should carry a transformed buffer")?,
    );
    assert!(
        body.contains(r#"require("./dep.js")"#),
        "transformed body should require the renamed dependency: {body}"
    );

    std::fs::remove_dir_all(&temp_root)?;
    Ok(())
}
