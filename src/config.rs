use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use thiserror::Error;

/// Parsed `package.json` subset needed by the port.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PackageJson {
    /// Package name.
    pub name: Option<String>,
    /// Whether the package is private.
    #[serde(default)]
    pub private: bool,
    /// Common npm `license` field.
    pub license: Option<Value>,
    /// Legacy npm `licenses` field.
    pub licenses: Option<Value>,
    /// Main module entrypoint.
    #[serde(default, deserialize_with = "optional_string")]
    pub main: Option<String>,
    /// Binary entrypoint declaration.
    pub bin: Option<BinField>,
    /// Runtime dependencies.
    #[serde(default)]
    pub dependencies: Map<String, Value>,
    /// npm files list.
    #[serde(default)]
    pub files: Vec<String>,
    /// `pkg` configuration.
    pub pkg: Option<PkgConfig>,
}

fn optional_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| match value {
        Value::String(string) => Some(string),
        _ => None,
    }))
}

impl PackageJson {
    /// Parse a `package.json` string.
    ///
    /// # Example
    ///
    /// ```
    /// let package = pkg_rust::PackageJson::parse(r#"{"name":"app","bin":"cli.js"}"#)?;
    /// assert_eq!(package.package_basename().as_deref(), Some("app"));
    /// # Ok::<(), pkg_rust::PackageJsonError>(())
    /// ```
    pub fn parse(input: &str) -> Result<Self, PackageJsonError> {
        serde_json::from_str(input).map_err(PackageJsonError::Json)
    }

    /// Return the package name segment used for object-form `bin` lookup.
    ///
    /// # Example
    ///
    /// ```
    /// let package = pkg_rust::PackageJson::parse(r#"{"name":"@scope/app"}"#)?;
    /// assert_eq!(package.package_basename().as_deref(), Some("app"));
    /// # Ok::<(), pkg_rust::PackageJsonError>(())
    /// ```
    #[must_use]
    pub fn package_basename(&self) -> Option<String> {
        self.name
            .as_deref()
            .and_then(|name| name.rsplit('/').next())
            .map(ToOwned::to_owned)
    }

    /// Select the binary entrypoint according to the JavaScript implementation.
    ///
    /// String-form `bin` is used directly. Object-form `bin` prefers the key
    /// matching the package basename and otherwise falls back to the first key
    /// in JSON order.
    ///
    /// # Example
    ///
    /// ```
    /// let package = pkg_rust::PackageJson::parse(
    ///     r#"{"name":"@scope/app","bin":{"other":"other.js","app":"app.js"}}"#
    /// )?;
    /// assert_eq!(package.selected_bin().as_deref(), Some("app.js"));
    /// # Ok::<(), pkg_rust::PackageJsonError>(())
    /// ```
    #[must_use]
    pub fn selected_bin(&self) -> Option<String> {
        match self.bin.as_ref()? {
            BinField::String(path) => Some(path.clone()),
            BinField::Map(entries) => {
                if let Some(name) = self.package_basename()
                    && let Some(value) = entries.get(&name)
                    && let Some(path) = value.as_str()
                {
                    return Some(path.to_owned());
                }

                entries
                    .values()
                    .find_map(Value::as_str)
                    .map(ToOwned::to_owned)
            }
        }
    }

    /// Resolve the selected `bin` path relative to a package file.
    ///
    /// # Example
    ///
    /// ```
    /// # use std::path::Path;
    /// let package = pkg_rust::PackageJson::parse(r#"{"bin":"cli.js"}"#)?;
    /// assert_eq!(
    ///     package.resolve_selected_bin(Path::new("/project/package.json")).as_deref(),
    ///     Some(Path::new("/project/cli.js"))
    /// );
    /// # Ok::<(), pkg_rust::PackageJsonError>(())
    /// ```
    #[must_use]
    pub fn resolve_selected_bin(&self, package_path: &Path) -> Option<PathBuf> {
        let bin = self.selected_bin()?;
        package_path.parent().map(|parent| parent.join(bin))
    }
}

/// npm `bin` field.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(untagged)]
pub enum BinField {
    /// `"bin": "cli.js"`.
    String(String),
    /// `"bin": { "name": "cli.js" }`.
    Map(Map<String, Value>),
}

/// Parsed `pkg` configuration subset.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PkgConfig {
    /// Explicit script globs.
    #[serde(default)]
    pub scripts: Value,
    /// Explicit asset globs.
    #[serde(default)]
    pub assets: Value,
    /// Target list from package config.
    #[serde(default)]
    pub targets: Vec<String>,
    /// Output directory for auto-generated executable names.
    pub output_path: Option<String>,
    /// File patches.
    #[serde(default)]
    pub patches: Map<String, Value>,
    /// Files that cannot be embedded and must be deployed with the executable.
    #[serde(default)]
    pub deploy_files: Value,
    /// Glob patterns for files excluded from the package (yao-pkg `ignore`).
    #[serde(default)]
    pub ignore: Value,
    /// Extra dictionary entries.
    #[serde(default)]
    pub dictionary: Map<String, Value>,
    /// Config-file equivalent of `--debug`.
    pub debug: Option<bool>,
    /// Config-file equivalent of `--compress`.
    pub compress: Option<String>,
    /// Config-file equivalent of `--compress-level`.
    pub compress_level: Option<u32>,
    /// Config-file equivalent of `--no-bytecode` (as `bytecode: false`).
    pub bytecode: Option<bool>,
    /// Config-file equivalent of `--no-native-build` (as `nativeBuild: false`).
    pub native_build: Option<bool>,
    /// Config-file equivalent of `--no-signature` (as `signature: false`).
    pub signature: Option<bool>,
    /// Config-file equivalent of `--fallback-to-source`.
    pub fallback_to_source: Option<bool>,
    /// Config-file equivalent of `--public`.
    pub public: Option<bool>,
    /// Config-file equivalent of `--sea` (build a single executable application).
    pub sea: Option<bool>,
    /// Config-file equivalent of `--public-packages`.
    pub public_packages: Option<StringOrList>,
    /// Config-file equivalent of `--public-source-only`.
    pub public_source_only: Option<bool>,
    /// Config-file equivalent of `--no-dict` (as `noDictionary`).
    pub no_dictionary: Option<StringOrList>,
    /// Config-file equivalent of `--options` (baked v8 options).
    pub options: Option<StringOrList>,
    /// Config-file equivalent of `--exclude-dev-files`.
    pub exclude_dev_files: Option<bool>,
}

/// Config value accepted as either a comma-joined string or a string list.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(untagged)]
pub enum StringOrList {
    /// `"a,b"` form.
    String(String),
    /// `["a", "b"]` form.
    List(Vec<String>),
}

impl StringOrList {
    /// Flatten into a comma-joined string, the shape CLI list flags use.
    ///
    /// # Example
    ///
    /// ```
    /// let list = pkg_rust::StringOrList::List(vec!["a".into(), "b".into()]);
    /// assert_eq!(list.to_comma_joined(), "a,b");
    /// ```
    #[must_use]
    pub fn to_comma_joined(&self) -> String {
        match self {
            Self::String(value) => value.clone(),
            Self::List(values) => values.join(","),
        }
    }
}

impl PkgConfig {
    /// Build a `pkg` config with explicit script globs.
    ///
    /// # Example
    ///
    /// ```
    /// let config = pkg_rust::PkgConfig::with_scripts(["lib/**/*.js"]);
    /// assert_eq!(config.scripts, serde_json::json!(["lib/**/*.js"]));
    /// ```
    pub fn with_scripts<I, S>(scripts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            scripts: Value::Array(
                scripts
                    .into_iter()
                    .map(|item| Value::String(item.into()))
                    .collect(),
            ),
            ..Self::default()
        }
    }

    /// Build a `pkg` config with explicit asset globs.
    ///
    /// # Example
    ///
    /// ```
    /// let config = pkg_rust::PkgConfig::with_assets(["data/**/*.dat"]);
    /// assert_eq!(config.assets, serde_json::json!(["data/**/*.dat"]));
    /// ```
    pub fn with_assets<I, S>(assets: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            assets: Value::Array(
                assets
                    .into_iter()
                    .map(|item| Value::String(item.into()))
                    .collect(),
            ),
            ..Self::default()
        }
    }
}

/// Errors returned while parsing package metadata.
#[derive(Debug, Error)]
pub enum PackageJsonError {
    /// JSON parsing failed.
    #[error("invalid package json: {0}")]
    Json(serde_json::Error),
}
