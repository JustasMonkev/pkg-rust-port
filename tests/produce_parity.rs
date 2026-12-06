#![allow(missing_docs)]

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use pkg_rust::{
    Compression, Marker, PackageJson, PathStyle, PkgError, PlaceholderKind, PlaceholderValues,
    StoreKind, Stripe, WalkerParams, discover_placeholders, inject_placeholders, pack,
    produce_executable_image, produce_manifest, refine_walked, render_prelude, walk,
    write_executable_image,
};

fn empty_marker() -> Result<Marker, PkgError> {
    let package = PackageJson::parse("{}")
        .map_err(|error| PkgError::Resolve(format!("test package parse failed: {error}")))?;
    Ok(Marker::new(package))
}

#[test]
fn builds_uncompressed_vfs_manifest_from_packed_stripes() -> Result<(), PkgError> {
    let packed = packed_content_and_stat("/app.js", b"console.log('hi');");
    let manifest = produce_manifest(packed, Compression::None, PathStyle::Posix)?;

    assert_eq!(manifest.entrypoint, "/snapshot/app.js");
    assert!(manifest.payload_size > 0);
    let content_pointer = manifest
        .vfs
        .get("/snapshot/app.js")
        .and_then(|stores| stores.get(&StoreKind::Content.as_index()));
    assert!(content_pointer.is_some_and(|pointer| pointer.size > 0));
    let stat_pointer = manifest
        .vfs
        .get("/snapshot/app.js")
        .and_then(|stores| stores.get(&StoreKind::Stat.as_index()));
    assert!(stat_pointer.is_some_and(|pointer| pointer.size > 0));
    Ok(())
}

#[test]
fn identical_stripes_share_one_payload_copy() -> Result<(), PkgError> {
    let mut packed = packed_content_and_stat("/a/index.js", b"module.exports = 1;");
    let copy = packed_content_and_stat("/b/index.js", b"module.exports = 1;");
    packed.stripes.extend(copy.stripes);
    let manifest = produce_manifest(packed, Compression::None, PathStyle::Posix)?;

    let first = &manifest.vfs["/snapshot/a/index.js"];
    let second = &manifest.vfs["/snapshot/b/index.js"];
    assert_eq!(first, second);
    let content = &first[&StoreKind::Content.as_index()];
    let stat = &first[&StoreKind::Stat.as_index()];
    assert_eq!(manifest.payload_size, content.size + stat.size);
    Ok(())
}

#[test]
fn snapshotifies_symlinks_in_manifest() -> Result<(), PkgError> {
    let mut packed = packed_content_and_stat("/real.js", b"module.exports = 1;");
    packed
        .symlinks
        .insert("/link.js".to_owned(), "/real.js".to_owned());
    let manifest = produce_manifest(packed, Compression::None, PathStyle::Posix)?;

    assert_eq!(manifest.entrypoint, "/snapshot/real.js");
    assert_eq!(
        manifest
            .symlinks
            .get("/snapshot/link.js")
            .map(String::as_str),
        Some("/snapshot/real.js")
    );
    Ok(())
}

#[test]
fn gzip_manifest_compresses_payload_accounting_and_vfs_keys() -> Result<(), PkgError> {
    let fixture_dir = PathBuf::from("test/test-50-require-resolve");
    let entrypoint = fixture_dir.join("test-z-require-content.css");
    let walked = walk(
        empty_marker()?,
        &entrypoint,
        None,
        WalkerParams::new().with_root(&fixture_dir),
    )?;
    let refined = refine_walked(walked, &entrypoint, PathStyle::Posix);
    let packed = pack(refined, false)?;
    let manifest = produce_manifest(packed, Compression::Gzip, PathStyle::Posix)?;

    assert_eq!(manifest.compression, Compression::Gzip);
    assert_eq!(manifest.entrypoint, "/snapshot/test-z-require-content.css");
    assert_eq!(
        manifest.path_dictionary.get("").map(String::as_str),
        Some("0")
    );
    assert_eq!(
        manifest.path_dictionary.get("snapshot").map(String::as_str),
        Some("1")
    );
    assert!(manifest.vfs.keys().any(|key| key.starts_with("0/1/")));
    assert!(manifest.payload_size > 0);
    Ok(())
}

#[test]
fn compressed_paths_reuse_dictionary_ids_across_stores_and_symlinks() -> Result<(), PkgError> {
    let entrypoint = format!(
        "/{}",
        (0..37)
            .map(|index| format!("p{index}"))
            .collect::<Vec<_>>()
            .join("/")
    );
    let mut packed = packed_content_and_stat(&entrypoint, b"console.log('hi');");
    packed
        .symlinks
        .insert("/alias/p0".to_owned(), entrypoint.clone());
    let manifest = produce_manifest(packed, Compression::Gzip, PathStyle::Posix)?;

    let key = "0/1/2/3/4/5/6/7/8/9/a/b/c/d/e/f/g/h/i/j/k/l/m/n/o/p/q/r/s/t/u/v/w/x/y/z/10/11/12";
    assert_eq!(manifest.entrypoint, format!("/snapshot{entrypoint}"));
    assert_eq!(manifest.path_dictionary.len(), 40);
    for (component, id) in [("p33", "z"), ("p34", "10"), ("p36", "12"), ("alias", "13")] {
        assert_eq!(
            manifest.path_dictionary.get(component).map(String::as_str),
            Some(id)
        );
    }
    assert_eq!(
        manifest.symlinks,
        BTreeMap::from([("0/1/13/2".to_owned(), key.to_owned())])
    );
    assert_eq!(manifest.vfs.len(), 1);
    let stores = &manifest.vfs[key];
    assert_eq!(stores.len(), 2);
    let content = &stores[&StoreKind::Content.as_index()];
    let stat = &stores[&StoreKind::Stat.as_index()];
    assert!(content.size > 0 && stat.size > 0);
    assert_eq!(content.offset, 0);
    assert_eq!(stat.offset, content.size);
    assert_eq!(stat.offset + stat.size, manifest.payload_size);
    Ok(())
}

#[test]
fn brotli_manifest_compresses_payload_accounting() -> Result<(), PkgError> {
    let fixture_dir = PathBuf::from("test/test-50-require-resolve");
    let entrypoint = fixture_dir.join("test-z-require-content.css");
    let walked = walk(
        empty_marker()?,
        &entrypoint,
        None,
        WalkerParams::new().with_root(&fixture_dir),
    )?;
    let refined = refine_walked(walked, &entrypoint, PathStyle::Posix);
    let packed = pack(refined, false)?;
    let manifest = produce_manifest(packed, Compression::Brotli, PathStyle::Posix)?;

    assert_eq!(manifest.compression, Compression::Brotli);
    assert!(manifest.payload_size > 0);
    assert!(manifest.vfs.keys().any(|key| key.starts_with("0/1/")));
    Ok(())
}

#[test]
fn zstd_manifest_compresses_payload_accounting() -> Result<(), PkgError> {
    let fixture_dir = PathBuf::from("test/test-50-require-resolve");
    let entrypoint = fixture_dir.join("test-z-require-content.css");
    let walked = walk(
        empty_marker()?,
        &entrypoint,
        None,
        WalkerParams::new().with_root(&fixture_dir),
    )?;
    let refined = refine_walked(walked, &entrypoint, PathStyle::Posix);
    let packed = pack(refined, false)?;
    let manifest = produce_manifest(packed, Compression::Zstd, PathStyle::Posix)?;

    assert_eq!(manifest.compression, Compression::Zstd);
    assert!(manifest.payload_size > 0);
    assert!(manifest.vfs.keys().any(|key| key.starts_with("0/1/")));
    Ok(())
}

#[test]
fn zstd_prelude_renders_docompress_index() -> Result<(), PkgError> {
    let packed = packed_content_and_stat("/test-x-index.js", b"console.log('hi');");
    let manifest = produce_manifest(packed, Compression::Zstd, PathStyle::Posix)?;
    let rendered = render_prelude("%DOCOMPRESS%", &manifest)?;

    assert_eq!(rendered, "3");
    Ok(())
}

#[test]
fn renders_prelude_placeholders_from_manifest() -> Result<(), PkgError> {
    let packed = packed_content_and_stat("/test-x-index.js", b"console.log('hi');");
    let manifest = produce_manifest(packed, Compression::None, PathStyle::Posix)?;
    let rendered = render_prelude(
        "%VIRTUAL_FILESYSTEM%\n%DEFAULT_ENTRYPOINT%\n%SYMLINKS%\n%DICT%\n%DOCOMPRESS%",
        &manifest,
    )?;

    // The VFS is a compact expression (see `manifest_vfs_source`): the key
    // is front-coded and the content (store 1) + stat (store 3) pointers are
    // written as mask 0b1010 followed by their sequential sizes.
    assert!(rendered.contains("pkgVfs"));
    assert!(rendered.contains(r#"[0,"/snapshot/test-x-index.js"],[10,18,2]"#));
    assert!(rendered.contains(r#""/snapshot/test-x-index.js""#));
    assert!(rendered.contains("{}"));
    assert!(!rendered.ends_with('\n'));
    assert!(rendered.ends_with('0'));
    Ok(())
}

#[test]
fn renders_compressed_prelude_dictionary() -> Result<(), PkgError> {
    let fixture_dir = PathBuf::from("test/test-50-require-resolve");
    let entrypoint = fixture_dir.join("test-z-require-content.css");
    let walked = walk(
        empty_marker()?,
        &entrypoint,
        None,
        WalkerParams::new().with_root(&fixture_dir),
    )?;
    let refined = refine_walked(walked, &entrypoint, PathStyle::Posix);
    let packed = pack(refined, false)?;
    let manifest = produce_manifest(packed, Compression::Gzip, PathStyle::Posix)?;
    let rendered = render_prelude("%VIRTUAL_FILESYSTEM%\n%DICT%\n%DOCOMPRESS%", &manifest)?;

    assert!(rendered.contains(r#""":"0""#));
    assert!(rendered.contains(r#""snapshot":"1""#));
    assert!(rendered.ends_with('1'));
    Ok(())
}

#[test]
fn blob_stripes_without_target_fabricator_return_an_error() {
    let packed = pkg_rust::PackedOutput {
        entrypoint: "/app.js".to_owned(),
        symlinks: BTreeMap::new(),
        stripes: vec![Stripe {
            snap: "/app.js".to_owned(),
            store: StoreKind::Blob,
            file: None,
            buffer: Some(b"module.exports = 42;".to_vec()),
        }],
    };
    let error = produce_executable_image(
        binary_with_placeholders(),
        packed,
        "%VIRTUAL_FILESYSTEM%\n%DEFAULT_ENTRYPOINT%\n%SYMLINKS%\n%DICT%\n%DOCOMPRESS%",
        Compression::None,
        PathStyle::Posix,
        Vec::new(),
    )
    .err();

    assert!(
        matches!(error, Some(PkgError::Pack(message)) if message.contains("bytecode fabricator executable path is required"))
    );
}

#[test]
fn produce_manifest_errors_when_blob_lacks_fabricator() {
    let packed = pkg_rust::PackedOutput {
        entrypoint: "/app.js".to_owned(),
        symlinks: BTreeMap::new(),
        stripes: vec![Stripe {
            snap: "/app.js".to_owned(),
            store: StoreKind::Blob,
            file: None,
            buffer: Some(b"module.exports = 42;".to_vec()),
        }],
    };
    let error = produce_manifest(packed, Compression::None, PathStyle::Posix).err();

    assert!(
        matches!(error, Some(PkgError::Pack(message)) if message.contains("bytecode fabricator executable path is required"))
    );
}

#[test]
fn write_executable_image_errors_without_blob_fabricator() -> Result<(), Box<dyn std::error::Error>>
{
    let packed = pkg_rust::PackedOutput {
        entrypoint: "/app.js".to_owned(),
        symlinks: BTreeMap::new(),
        stripes: vec![Stripe {
            snap: "/app.js".to_owned(),
            store: StoreKind::Blob,
            file: None,
            buffer: Some(b"module.exports = 42;".to_vec()),
        }],
    };
    let output = std::env::temp_dir().join(format!(
        "pkg-rust-produced-blob-error-{}",
        std::process::id()
    ));
    let error = write_executable_image(
        &output,
        binary_with_placeholders(),
        packed,
        "%VIRTUAL_FILESYSTEM%\n%DEFAULT_ENTRYPOINT%\n%SYMLINKS%\n%DICT%\n%DOCOMPRESS%",
        Compression::None,
        PathStyle::Posix,
        Vec::new(),
    )
    .err();

    assert!(
        matches!(error, Some(PkgError::Pack(message)) if message.contains("bytecode fabricator executable path is required"))
    );
    assert!(!output.exists());
    Ok(())
}

#[test]
fn placeholder_discovery_skips_apostrophe_quoted_source_literal() -> Result<(), PkgError> {
    // yao-pkg/pkg#86: a quoted occurrence of the placeholder text inside the
    // binary's embedded source must not shadow the real injection site.
    let mut binary = Vec::new();
    binary.extend_from_slice(b"var s = '// PAYLOAD_POSITION //';");
    let quoted_position = binary
        .windows(b"// PAYLOAD_POSITION //".len())
        .position(|window| window == b"// PAYLOAD_POSITION //")
        .ok_or_else(|| PkgError::Pack("missing quoted occurrence".to_owned()))?;
    binary.extend_from_slice(b"real:");
    let real_position = binary.len();
    binary.extend_from_slice(b"// PAYLOAD_POSITION //");
    binary.extend_from_slice(&bakery_placeholder());
    binary.extend_from_slice(b"// PAYLOAD_SIZE //// PRELUDE_POSITION //// PRELUDE_SIZE //");

    let placeholders = discover_placeholders(&binary);
    let payload_position = placeholders
        .payload_position
        .ok_or_else(|| PkgError::Pack("payload position placeholder missing".to_owned()))?;
    assert_eq!(payload_position.position, real_position);
    assert_ne!(payload_position.position, quoted_position);
    Ok(())
}

#[test]
fn discovers_and_injects_binary_placeholders() -> Result<(), PkgError> {
    let mut binary = Vec::new();
    binary.extend_from_slice(b"prefix");
    binary.extend_from_slice(&bakery_placeholder());
    binary.extend_from_slice(b"// PAYLOAD_POSITION //");
    binary.extend_from_slice(b"// PAYLOAD_SIZE //");
    binary.extend_from_slice(b"// PRELUDE_POSITION //");
    binary.extend_from_slice(b"// PRELUDE_SIZE //");

    let placeholders = discover_placeholders(&binary);
    assert!(placeholders.bakery.is_some());
    assert!(placeholders.payload_position.is_some());
    assert!(placeholders.payload_size.is_some());
    assert!(placeholders.prelude_position.is_some());
    assert!(placeholders.prelude_size.is_some());

    let values = PlaceholderValues {
        bakery: b"--trace".to_vec(),
        payload_position: 123,
        payload_size: 456,
        prelude_position: 789,
        prelude_size: 10,
    };
    inject_placeholders(
        &mut binary,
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

    let text = String::from_utf8_lossy(&binary);
    assert!(text.contains("--trace"));
    assert!(text.contains("123"));
    assert!(text.contains("456"));
    assert!(text.contains("789"));
    assert!(text.contains("10"));
    Ok(())
}

#[test]
fn injection_errors_when_placeholder_is_missing() {
    let mut binary = b"no placeholders".to_vec();
    let placeholders = discover_placeholders(&binary);
    let values = PlaceholderValues {
        bakery: Vec::new(),
        payload_position: 1,
        payload_size: 2,
        prelude_position: 3,
        prelude_size: 4,
    };
    let error = inject_placeholders(
        &mut binary,
        &placeholders,
        &values,
        &[PlaceholderKind::PayloadSize],
    )
    .err();

    assert!(matches!(error, Some(PkgError::Pack(message)) if message.contains("was not found")));
}

#[test]
fn injection_rejects_overflowing_placeholder_ranges() -> Result<(), PkgError> {
    let mut binary = binary_with_placeholders();
    let mut placeholders = discover_placeholders(&binary);
    let placeholder = placeholders
        .payload_size
        .as_mut()
        .ok_or_else(|| PkgError::Pack("missing test placeholder".to_owned()))?;
    placeholder.position = usize::MAX;
    let values = PlaceholderValues {
        bakery: Vec::new(),
        payload_position: 1,
        payload_size: 2,
        prelude_position: 3,
        prelude_size: 4,
    };
    assert!(
        matches!(inject_placeholders(&mut binary, &placeholders, &values,
        &[PlaceholderKind::PayloadSize]), Err(PkgError::Pack(message)) if message.contains("outside binary"))
    );
    Ok(())
}

#[test]
fn produces_executable_image_and_injects_layout_placeholders() -> Result<(), PkgError> {
    let fixture_dir = PathBuf::from("test/test-50-require-resolve");
    let entrypoint = fixture_dir.join("test-z-require-content.css");
    let walked = walk(
        empty_marker()?,
        &entrypoint,
        None,
        WalkerParams::new().with_root(&fixture_dir),
    )?;
    let refined = refine_walked(walked, &entrypoint, PathStyle::Posix);
    let packed = pack(refined, false)?;
    let binary = binary_with_placeholders();
    let binary_len = binary.len();
    let produced = produce_executable_image(
        binary,
        packed,
        "%VIRTUAL_FILESYSTEM%\n%DEFAULT_ENTRYPOINT%\n%SYMLINKS%\n%DICT%\n%DOCOMPRESS%",
        Compression::None,
        PathStyle::Posix,
        b"--trace".to_vec(),
    )?;

    assert_eq!(produced.payload_position, binary_len as u64);
    assert_eq!(
        produced.prelude_position,
        produced.payload_position + produced.manifest.payload_size
    );
    assert_eq!(
        produced.bytes.len() as u64,
        produced.prelude_position + produced.prelude_size
    );
    let binary_text = String::from_utf8_lossy(&produced.bytes[..binary_len]);
    assert!(binary_text.contains("--trace"));
    assert!(binary_text.contains(&produced.payload_position.to_string()));
    assert!(binary_text.contains(&produced.manifest.payload_size.to_string()));
    assert!(binary_text.contains(&produced.prelude_position.to_string()));
    assert!(binary_text.contains(&produced.prelude_size.to_string()));
    Ok(())
}

#[test]
fn produced_image_errors_when_required_placeholder_is_missing() -> Result<(), PkgError> {
    let fixture_dir = PathBuf::from("test/test-50-require-resolve");
    let entrypoint = fixture_dir.join("test-z-require-content.css");
    let walked = walk(
        empty_marker()?,
        &entrypoint,
        None,
        WalkerParams::new().with_root(&fixture_dir),
    )?;
    let refined = refine_walked(walked, &entrypoint, PathStyle::Posix);
    let packed = pack(refined, false)?;
    let error = produce_executable_image(
        b"no placeholders".to_vec(),
        packed,
        "%VIRTUAL_FILESYSTEM%",
        Compression::None,
        PathStyle::Posix,
        Vec::new(),
    )
    .err();

    assert!(matches!(error, Some(PkgError::Pack(message)) if message.contains("was not found")));
    Ok(())
}

#[test]
fn writes_executable_image_to_output_file() -> Result<(), Box<dyn std::error::Error>> {
    let fixture_dir = PathBuf::from("test/test-50-require-resolve");
    let entrypoint = fixture_dir.join("test-z-require-content.css");
    let walked = walk(
        empty_marker()?,
        &entrypoint,
        None,
        WalkerParams::new().with_root(&fixture_dir),
    )?;
    let refined = refine_walked(walked, &entrypoint, PathStyle::Posix);
    let packed = pack(refined, false)?;
    let output =
        std::env::temp_dir().join(format!("pkg-rust-produced-image-{}", std::process::id()));
    let produced = write_executable_image(
        &output,
        binary_with_placeholders(),
        packed,
        "%VIRTUAL_FILESYSTEM%\n%DEFAULT_ENTRYPOINT%\n%SYMLINKS%\n%DICT%\n%DOCOMPRESS%",
        Compression::None,
        PathStyle::Posix,
        Vec::new(),
    )?;

    assert_eq!(fs::read(&output)?, produced.bytes);
    fs::remove_file(output)?;
    Ok(())
}

fn binary_with_placeholders() -> Vec<u8> {
    let mut binary = Vec::from(&b"prefix"[..]);
    binary.extend_from_slice(&bakery_placeholder());
    binary.extend_from_slice(b"// PAYLOAD_POSITION //");
    binary.extend_from_slice(b"// PAYLOAD_SIZE //");
    binary.extend_from_slice(b"// PRELUDE_POSITION //");
    binary.extend_from_slice(b"// PRELUDE_SIZE //");
    binary
}

fn packed_content_and_stat(entrypoint: &str, content: &[u8]) -> pkg_rust::PackedOutput {
    pkg_rust::PackedOutput {
        entrypoint: entrypoint.to_owned(),
        symlinks: BTreeMap::new(),
        stripes: vec![
            Stripe {
                snap: entrypoint.to_owned(),
                store: StoreKind::Content,
                file: None,
                buffer: Some(content.to_vec()),
            },
            Stripe {
                snap: entrypoint.to_owned(),
                store: StoreKind::Stat,
                file: None,
                buffer: Some(b"{}".to_vec()),
            },
        ],
    }
}

fn bakery_placeholder() -> Vec<u8> {
    let mut value = vec![0_u8];
    for _index in 0..20 {
        value.extend_from_slice(b"// BAKERY ");
    }
    value
}
