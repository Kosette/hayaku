pub mod partial;
pub mod spec;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use crate::error::{HayakuError, Result};

#[derive(Debug, Clone)]
pub struct ShortcutSpec {
    pub target: String,
    pub name: String,
    pub args: Option<String>,
    pub icon: Option<String>,
}

impl ShortcutSpec {
    pub fn from_raw_list(raw: &[Vec<Option<String>>]) -> Vec<Self> {
        raw.iter()
            .filter_map(|items| {
                let target = items.first()?.as_deref()?.trim().to_string();
                let name = items.get(1)?.as_deref()?.trim().to_string();
                if target.is_empty() || name.is_empty() {
                    return None;
                }
                let args = items
                    .get(2)
                    .and_then(|s| s.as_deref())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let icon = items
                    .get(3)
                    .and_then(|s| s.as_deref())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                Some(Self {
                    target,
                    name,
                    args,
                    icon,
                })
            })
            .collect()
    }
}

/// Polymorphic Scoop field: either a single string or a list of strings.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum StringOrVec {
    Single(String),
    Multiple(Vec<String>),
}

impl StringOrVec {
    pub fn into_vec(self) -> Vec<String> {
        match self {
            Self::Single(s) => vec![s],
            Self::Multiple(v) => v,
        }
    }

    pub fn as_vec(&self) -> Vec<String> {
        match self {
            Self::Single(s) => vec![s.clone()],
            Self::Multiple(v) => v.clone(),
        }
    }

    /// Resolve an `extract_dir` / `extract_to` value for URL index `idx`:
    /// - A scalar string applies to all URLs.
    /// - An array applies element `idx` only (out-of-bounds or empty/`.` returns `None`).
    pub fn get_for_url(&self, idx: usize) -> Option<&str> {
        let raw = match self {
            Self::Single(s) => Some(s.as_str()),
            Self::Multiple(v) => v.get(idx).map(String::as_str),
        }?;
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "." {
            None
        } else {
            Some(trimmed)
        }
    }
}

fn merge_hook_scripts(top: Option<&StringOrVec>, arch: Option<&StringOrVec>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(t) = top {
        out.extend(t.as_vec());
    }
    if let Some(a) = arch {
        out.extend(a.as_vec());
    }
    out
}

/// Extract file stem cleanly even when a Windows manifest uses `\` on a Unix host.
fn cross_platform_file_stem(target: &str) -> Option<String> {
    let filename = target.rsplit(['/', '\\']).next()?;
    if filename.is_empty() {
        return None;
    }
    Path::new(filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Scoop `bin` entry: `"path/to/foo.exe"` or `["path/to/foo.exe", "alias", "--flag"]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BinEntry {
    Simple(String),
    Detailed(Vec<String>),
}

impl BinEntry {
    pub fn to_spec(&self) -> Option<BinSpec> {
        match self {
            Self::Simple(target) => {
                let target = target.trim();
                if target.is_empty() {
                    return None;
                }
                let alias = cross_platform_file_stem(target)?;
                Some(BinSpec {
                    target: target.to_string(),
                    alias,
                    args: Vec::new(),
                })
            }
            Self::Detailed(items) => {
                let target = items.first()?.trim().to_string();
                if target.is_empty() {
                    return None;
                }
                let alias = items
                    .get(1)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| cross_platform_file_stem(&target))?;
                let args = if items.len() > 2 {
                    items[2..].to_vec()
                } else {
                    Vec::new()
                };
                Some(BinSpec {
                    target,
                    alias,
                    args,
                })
            }
        }
    }

    pub fn display_name(&self) -> Option<String> {
        self.to_spec().map(|s| s.alias)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinSpec {
    pub target: String,
    pub alias: String,
    pub args: Vec<String>,
}

/// Scoop `bin` field: single string or array of entries (`String` or `[target, alias, args...]`).
///
/// NOTE: `Single` MUST be `String` (not `BinEntry`) so a JSON array of strings like
/// `["foo.exe", "bar.exe"]` deserializes as `Multiple` (two shims), matching Scoop's spec.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum BinList {
    Single(String),
    Multiple(Vec<BinEntry>),
}

impl BinList {
    pub fn to_specs(&self) -> Vec<BinSpec> {
        match self {
            Self::Single(s) => BinEntry::Simple(s.clone()).to_spec().into_iter().collect(),
            Self::Multiple(v) => v.iter().filter_map(|e| e.to_spec()).collect(),
        }
    }
}

/// Scoop `persist` entry: `"dir"` or `["source_in_app", "target_in_persist"]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PersistEntry {
    Simple(String),
    Mapped(Vec<String>),
}

impl PersistEntry {
    pub fn to_spec(&self) -> Option<PersistSpec> {
        match self {
            Self::Simple(s) => {
                let s = s.trim();
                (!s.is_empty()).then(|| PersistSpec {
                    source: s.to_string(),
                    target: s.to_string(),
                })
            }
            Self::Mapped(v) => {
                let source = v.first()?.trim().to_string();
                if source.is_empty() {
                    return None;
                }
                let target = v
                    .get(1)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| source.clone());
                Some(PersistSpec { source, target })
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct PersistSpec {
    pub source: String,
    pub target: String,
}

/// Scoop `persist` field: single string or array of entries (`String` or `[source, target]`).
///
/// NOTE: `Single` MUST be `String` (not `PersistEntry`) so `["dir1", "dir2"]` deserializes
/// as two independent persisted paths instead of a single `dir1 -> dir2` mapping.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PersistList {
    Single(String),
    Multiple(Vec<PersistEntry>),
}

impl PersistList {
    pub fn to_specs(&self) -> Vec<PersistSpec> {
        match self {
            Self::Single(s) => PersistEntry::Simple(s.clone())
                .to_spec()
                .into_iter()
                .collect(),
            Self::Multiple(v) => v.iter().filter_map(|e| e.to_spec()).collect(),
        }
    }
}

/// Scoop `license` field: `"MIT"` or `{ "identifier": "MIT", "url": "..." }`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum License {
    Simple(String),
    Object {
        identifier: String,
        #[serde(default)]
        url: Option<String>,
    },
}

impl License {
    pub fn display(&self) -> String {
        match self {
            Self::Simple(s) => s.clone(),
            Self::Object { identifier, url } => match url {
                Some(u) => format!("{identifier} ({u})"),
                None => identifier.clone(),
            },
        }
    }
}

/// Scoop `installer` / `uninstaller` object.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InstallerSpec {
    #[serde(default)]
    pub file: Option<String>,
    #[serde(default)]
    pub args: Option<StringOrVec>,
    #[serde(default)]
    pub script: Option<StringOrVec>,
    #[serde(default)]
    pub keep: Option<bool>,
}

/// Per-architecture overrides inside `manifest.architecture`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArchSpec {
    #[serde(default)]
    pub url: Option<StringOrVec>,
    #[serde(default)]
    pub hash: Option<StringOrVec>,
    #[serde(default)]
    pub extract_dir: Option<StringOrVec>,
    #[serde(default)]
    pub extract_to: Option<StringOrVec>,
    #[serde(default)]
    pub bin: Option<BinList>,
    #[serde(default)]
    pub shortcuts: Option<Vec<Vec<Option<String>>>>,
    #[serde(default)]
    pub env_add_path: Option<StringOrVec>,
    #[serde(default)]
    pub env_set: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub pre_install: Option<StringOrVec>,
    #[serde(default)]
    pub post_install: Option<StringOrVec>,
    #[serde(default)]
    pub pre_uninstall: Option<StringOrVec>,
    #[serde(default)]
    pub post_uninstall: Option<StringOrVec>,
    #[serde(default)]
    pub installer: Option<InstallerSpec>,
    #[serde(default)]
    pub uninstaller: Option<InstallerSpec>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArchMap {
    #[serde(rename = "64bit", default)]
    pub bit64: Option<ArchSpec>,
    #[serde(rename = "32bit", default)]
    pub bit32: Option<ArchSpec>,
    #[serde(default)]
    pub arm64: Option<ArchSpec>,
}

/// Scoop `psmodule` specification (`{ "name": "module-name" }`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PsModuleSpec {
    #[serde(default)]
    pub name: String,
}

/// Full Scoop Manifest schema.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Manifest {
    pub version: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub homepage: Option<String>,
    #[serde(default)]
    pub license: Option<License>,
    #[serde(default)]
    pub notes: Option<StringOrVec>,
    #[serde(default)]
    pub depends: Option<StringOrVec>,
    #[serde(default)]
    pub suggest: Option<BTreeMap<String, StringOrVec>>,
    #[serde(default)]
    pub url: Option<StringOrVec>,
    #[serde(default)]
    pub hash: Option<StringOrVec>,
    #[serde(default)]
    pub cookie: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub extract_dir: Option<StringOrVec>,
    #[serde(default)]
    pub extract_to: Option<StringOrVec>,
    #[serde(default)]
    pub bin: Option<BinList>,
    #[serde(default)]
    pub shortcuts: Option<Vec<Vec<Option<String>>>>,
    #[serde(default)]
    pub env_add_path: Option<StringOrVec>,
    #[serde(default)]
    pub env_set: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub persist: Option<PersistList>,
    #[serde(default)]
    pub psmodule: Option<PsModuleSpec>,
    #[serde(default)]
    pub pre_install: Option<StringOrVec>,
    #[serde(default)]
    pub post_install: Option<StringOrVec>,
    #[serde(default)]
    pub pre_uninstall: Option<StringOrVec>,
    #[serde(default)]
    pub post_uninstall: Option<StringOrVec>,
    #[serde(default)]
    pub installer: Option<InstallerSpec>,
    #[serde(default)]
    pub uninstaller: Option<InstallerSpec>,
    #[serde(default)]
    pub architecture: Option<ArchMap>,
    #[serde(default)]
    pub innosetup: Option<bool>,
}

/// Parsed URL item (handles Scoop's `#/custom_name.ext` fragment rename syntax).
#[derive(Debug, Clone)]
pub struct DownloadItem {
    /// Raw URL as written in manifest (including fragment, used for cache naming)
    pub raw_url: String,
    /// Actual HTTP URL without `#/...` fragment
    pub fetch_url: String,
    /// Filename to save/detect archive format from
    pub filename: String,
    /// Optional expected hash (`sha256:...`, `sha512:...`, `sha1:...`, `md5:...`, or bare sha256)
    pub hash: Option<String>,
    /// Optional HTTP Cookie header (`k1=v1; k2=v2`) from manifest `cookie`
    pub cookie: Option<String>,
    pub extract_dir: Option<String>,
    pub extract_to: Option<String>,
}

/// Architecture-merged, ready-to-execute manifest representation.
#[derive(Debug, Clone)]
pub struct ResolvedManifest {
    pub version: String,
    pub architecture: String,
    pub description: Option<String>,
    pub homepage: Option<String>,
    pub license: Option<License>,
    pub notes: Vec<String>,
    pub depends: Vec<String>,
    pub suggest: BTreeMap<String, Vec<String>>,
    pub downloads: Vec<DownloadItem>,
    pub bins: Vec<BinSpec>,
    pub shortcuts: Vec<ShortcutSpec>,
    pub env_add_path: Vec<String>,
    pub env_set: BTreeMap<String, String>,
    pub persist: Vec<PersistSpec>,
    pub psmodule: Option<PsModuleSpec>,
    pub pre_install: Vec<String>,
    pub post_install: Vec<String>,
    pub pre_uninstall: Vec<String>,
    pub post_uninstall: Vec<String>,
    pub installer: Option<InstallerSpec>,
    pub uninstaller: Option<InstallerSpec>,
    pub innosetup: bool,
}

impl Manifest {
    pub fn from_file(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path).map_err(|e| HayakuError::io_path(path, e))?;
        Self::parse_str(&raw, &path.display().to_string())
    }

    pub fn parse_str(raw: &str, context: &str) -> Result<Self> {
        let clean = crate::core::fs_ops::strip_utf8_bom_str(raw);
        serde_json::from_str(clean).map_err(|e| HayakuError::Json {
            context: context.to_string(),
            source: e,
        })
    }

    /// Resolve architecture-specific fields with fallback chain (e.g. arm64 -> 64bit -> 32bit -> top-level).
    pub fn resolve_for_arch(&self, requested_arch: &str) -> ResolvedManifest {
        let (chosen_arch, arch_spec) = self.pick_arch_spec(requested_arch);

        let urls = arch_spec
            .and_then(|a| a.url.as_ref())
            .or(self.url.as_ref())
            .map(StringOrVec::as_vec)
            .unwrap_or_default();

        let hashes = arch_spec
            .and_then(|a| a.hash.as_ref())
            .or(self.hash.as_ref())
            .map(StringOrVec::as_vec)
            .unwrap_or_default();

        let extract_dir_field = arch_spec
            .and_then(|a| a.extract_dir.as_ref())
            .or(self.extract_dir.as_ref());

        let extract_to_field = arch_spec
            .and_then(|a| a.extract_to.as_ref())
            .or(self.extract_to.as_ref());

        let cookie_header = self.cookie.as_ref().and_then(|map| {
            let pairs: Vec<String> = map
                .iter()
                .filter_map(|(k, v)| {
                    let k = k.trim();
                    let v = v.trim();
                    if k.is_empty()
                        || k.contains([';', '='])
                        || k.chars().any(|c| c.is_control())
                        || v.chars().any(|c| c.is_control())
                    {
                        return None;
                    }
                    Some(format!("{k}={v}"))
                })
                .collect();
            (!pairs.is_empty()).then(|| pairs.join("; "))
        });

        let downloads = urls
            .into_iter()
            .enumerate()
            .map(|(i, raw_url)| {
                let (fetch_url, filename) = parse_scoop_url(&raw_url);
                let hash = hashes.get(i).cloned();
                let extract_dir = extract_dir_field
                    .and_then(|f| f.get_for_url(i))
                    .map(str::to_string);
                let extract_to = extract_to_field
                    .and_then(|f| f.get_for_url(i))
                    .map(str::to_string);
                DownloadItem {
                    raw_url,
                    fetch_url,
                    filename,
                    hash,
                    cookie: cookie_header.clone(),
                    extract_dir,
                    extract_to,
                }
            })
            .collect();

        let bins = arch_spec
            .and_then(|a| a.bin.as_ref())
            .or(self.bin.as_ref())
            .map(BinList::to_specs)
            .unwrap_or_default();

        let shortcuts = arch_spec
            .and_then(|a| a.shortcuts.as_ref())
            .or(self.shortcuts.as_ref())
            .map(|v| ShortcutSpec::from_raw_list(v))
            .unwrap_or_default();

        let env_add_path = arch_spec
            .and_then(|a| a.env_add_path.as_ref())
            .or(self.env_add_path.as_ref())
            .map(StringOrVec::as_vec)
            .unwrap_or_default();

        let mut env_set = self.env_set.clone().unwrap_or_default();
        if let Some(arch_env) = arch_spec.and_then(|a| a.env_set.as_ref()) {
            for (k, v) in arch_env {
                env_set.insert(k.clone(), v.clone());
            }
        }

        let persist = self
            .persist
            .as_ref()
            .map(PersistList::to_specs)
            .unwrap_or_default();

        let psmodule = self
            .psmodule
            .as_ref()
            .filter(|m| !m.name.trim().is_empty())
            .cloned();

        let suggest: BTreeMap<String, Vec<String>> = self
            .suggest
            .as_ref()
            .map(|m| {
                m.iter()
                    .map(|(k, v)| {
                        let vals: Vec<String> = v
                            .as_vec()
                            .into_iter()
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        (k.clone(), vals)
                    })
                    .filter(|(_, vals)| !vals.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let pre_install = merge_hook_scripts(
            self.pre_install.as_ref(),
            arch_spec.and_then(|a| a.pre_install.as_ref()),
        );
        let post_install = merge_hook_scripts(
            self.post_install.as_ref(),
            arch_spec.and_then(|a| a.post_install.as_ref()),
        );
        let pre_uninstall = merge_hook_scripts(
            self.pre_uninstall.as_ref(),
            arch_spec.and_then(|a| a.pre_uninstall.as_ref()),
        );
        let post_uninstall = merge_hook_scripts(
            self.post_uninstall.as_ref(),
            arch_spec.and_then(|a| a.post_uninstall.as_ref()),
        );

        let installer = arch_spec
            .and_then(|a| a.installer.clone())
            .or_else(|| self.installer.clone());

        let uninstaller = arch_spec
            .and_then(|a| a.uninstaller.clone())
            .or_else(|| self.uninstaller.clone());

        ResolvedManifest {
            version: self.version.clone(),
            architecture: chosen_arch.to_string(),
            description: self.description.clone(),
            homepage: self.homepage.clone(),
            license: self.license.clone(),
            notes: self
                .notes
                .as_ref()
                .map(StringOrVec::as_vec)
                .unwrap_or_default(),
            depends: self
                .depends
                .as_ref()
                .map(StringOrVec::as_vec)
                .unwrap_or_default(),
            suggest,
            downloads,
            bins,
            shortcuts,
            env_add_path,
            env_set,
            persist,
            psmodule,
            pre_install,
            post_install,
            pre_uninstall,
            post_uninstall,
            installer,
            uninstaller,
            innosetup: self.innosetup.unwrap_or(false),
        }
    }

    fn pick_arch_spec<'a>(&'a self, requested: &'a str) -> (&'a str, Option<&'a ArchSpec>) {
        let Some(map) = &self.architecture else {
            return (requested, None);
        };
        match requested {
            "arm64" => {
                if let Some(s) = map.arm64.as_ref() {
                    ("arm64", Some(s))
                } else if let Some(s) = map.bit64.as_ref() {
                    ("64bit", Some(s))
                } else if let Some(s) = map.bit32.as_ref() {
                    ("32bit", Some(s))
                } else {
                    (requested, None)
                }
            }
            "32bit" => {
                if let Some(s) = map.bit32.as_ref() {
                    ("32bit", Some(s))
                } else if let Some(s) = map.bit64.as_ref() {
                    ("64bit", Some(s))
                } else {
                    (requested, None)
                }
            }
            _ => {
                if let Some(s) = map.bit64.as_ref() {
                    ("64bit", Some(s))
                } else if let Some(s) = map.bit32.as_ref() {
                    ("32bit", Some(s))
                } else if let Some(s) = map.arm64.as_ref() {
                    ("arm64", Some(s))
                } else {
                    (requested, None)
                }
            }
        }
    }
}

/// Parse Scoop URL syntax `https://example.com/file.zip#/dl.7z` -> `(fetch_url, filename)`.
pub fn parse_scoop_url(raw: &str) -> (String, String) {
    if let Some((base, frag)) = raw.split_once("#/") {
        let renamed = frag
            .rsplit(['/', '\\'])
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "." && *s != "..")
            .unwrap_or("download");
        return (base.to_string(), renamed.to_string());
    }

    let without_frag = raw.split('#').next().unwrap_or(raw);
    let raw_name = url::Url::parse(without_frag)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut segs| segs.next_back().map(|s| s.to_string()))
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            without_frag
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or("download")
                .split('?')
                .next()
                .unwrap_or("download")
                .to_string()
        });

    let safe_name = raw_name
        .rsplit(['/', '\\'])
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "." && *s != "..")
        .unwrap_or("download")
        .to_string();

    (without_frag.to_string(), safe_name)
}

/// Longest known Scoop template variable name (`original_dir`, 12 bytes).
const MAX_SCOOP_VAR_NAME_LEN: usize = 12;

/// Context for expanding Scoop manifest template variables (e.g. `$dir`, `$persist_dir`, `$version`, `$fname`)
/// in `notes`, `env_set`, `bin.args`, `shortcuts`, and `installer`/`uninstaller` arguments.
#[derive(Debug, Clone)]
pub struct ScoopVarContext {
    pub app: String,
    pub version: String,
    pub dir: std::path::PathBuf,
    pub original_dir: std::path::PathBuf,
    pub persist_dir: std::path::PathBuf,
    pub scoop_dir: std::path::PathBuf,
    pub global_dir: std::path::PathBuf,
    pub buckets_dir: std::path::PathBuf,
    pub cache_dir: std::path::PathBuf,
    pub fname: Option<String>,
    pub architecture: Option<String>,
}

impl ScoopVarContext {
    pub fn from_paths(
        paths: &crate::config::ScoopPaths,
        app: &str,
        version: &str,
        global: bool,
    ) -> Self {
        Self {
            app: app.to_string(),
            version: version.to_string(),
            dir: paths.app_current_dir(app, global),
            original_dir: paths.app_version_dir(app, version, global),
            persist_dir: paths.app_persist_dir(app, global),
            scoop_dir: paths.root.clone(),
            global_dir: paths.global_root.clone(),
            buckets_dir: paths.buckets_dir(),
            cache_dir: paths.cache.clone(),
            fname: None,
            architecture: None,
        }
    }

    pub fn with_dir(mut self, dir: std::path::PathBuf) -> Self {
        self.dir = dir;
        self
    }

    pub fn with_fname(mut self, fname: Option<String>) -> Self {
        self.fname = fname;
        self
    }

    pub fn with_arch(mut self, arch: impl Into<String>) -> Self {
        self.architecture = Some(arch.into());
        self
    }

    /// Expand Scoop variables (`$var` and `${var}`, ASCII case-insensitive) in strict $O(N)$ single pass:
    /// - Uses `memchr` to jump directly to `$` bytes (UTF-8 safe because `$`, `{`, `}`, `` ` `` and ASCII
    ///   identifier bytes never appear as UTF-8 continuation bytes).
    /// - Caps `${...}` lookahead to `MAX_SCOOP_VAR_NAME_LEN`, preventing quadratic scans on unclosed `${`.
    /// - Respects PowerShell backtick escaping (`` `$dir `` -> literal `$dir`).
    /// - Never double-expands substituted values or partially matches identifiers like `$dir_other`.
    pub fn expand_str(&self, input: &str) -> String {
        let bytes = input.as_bytes();
        let len = bytes.len();
        let Some(first_dollar) = memchr::memchr(b'$', bytes) else {
            return input.to_string();
        };

        let mut out = String::with_capacity(len + 32);
        let mut last = 0usize;
        let mut i = first_dollar;

        while i < len {
            let Some(rel) = memchr::memchr(b'$', &bytes[i..]) else {
                break;
            };
            let dollar = i + rel;

            // PowerShell backtick escape: `` `$var `` -> literal `$var`
            if dollar > last && bytes[dollar - 1] == b'`' {
                out.push_str(&input[last..dollar - 1]);
                out.push('$');
                i = dollar + 1;
                last = i;
                continue;
            }

            // Form 1: `${var}` with bounded lookahead (strictly O(N))
            if dollar + 1 < len && bytes[dollar + 1] == b'{' {
                let name_start = dollar + 2;
                let search_end = (name_start + MAX_SCOOP_VAR_NAME_LEN + 1).min(len);
                if let Some(rel_close) = memchr::memchr(b'}', &bytes[name_start..search_end]) {
                    let var_name = &input[name_start..name_start + rel_close];
                    if let Some(val) = self.resolve_var(var_name) {
                        out.push_str(&input[last..dollar]);
                        out.push_str(&val);
                        i = name_start + rel_close + 1;
                        last = i;
                        continue;
                    }
                }
                i = dollar + 1;
                continue;
            }

            // Form 2: `$var` (read full identifier `[A-Za-z0-9_]+`)
            let start = dollar + 1;
            let mut end = start;
            while end < len && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            if end > start {
                let var_name = &input[start..end];
                if let Some(val) = self.resolve_var(var_name) {
                    out.push_str(&input[last..dollar]);
                    out.push_str(&val);
                    i = end;
                    last = i;
                    continue;
                }
            }

            i = dollar + 1;
        }

        if last == 0 {
            return input.to_string();
        }
        out.push_str(&input[last..]);
        out
    }

    pub fn expand_lines(&self, lines: &[String]) -> Vec<String> {
        lines.iter().map(|line| self.expand_str(line)).collect()
    }

    fn resolve_var(&self, name: &str) -> Option<std::borrow::Cow<'_, str>> {
        use std::borrow::Cow;
        if name.eq_ignore_ascii_case("dir") {
            Some(self.dir.to_string_lossy())
        } else if name.eq_ignore_ascii_case("original_dir") {
            Some(self.original_dir.to_string_lossy())
        } else if name.eq_ignore_ascii_case("persist_dir") {
            Some(self.persist_dir.to_string_lossy())
        } else if name.eq_ignore_ascii_case("version") {
            Some(Cow::Borrowed(&self.version))
        } else if name.eq_ignore_ascii_case("app") {
            Some(Cow::Borrowed(&self.app))
        } else if name.eq_ignore_ascii_case("scoopdir") {
            Some(self.scoop_dir.to_string_lossy())
        } else if name.eq_ignore_ascii_case("globaldir") {
            Some(self.global_dir.to_string_lossy())
        } else if name.eq_ignore_ascii_case("bucketsdir") {
            Some(self.buckets_dir.to_string_lossy())
        } else if name.eq_ignore_ascii_case("cachedir") {
            Some(self.cache_dir.to_string_lossy())
        } else if name.eq_ignore_ascii_case("fname") {
            self.fname.as_deref().map(Cow::Borrowed)
        } else if name.eq_ignore_ascii_case("architecture") {
            self.architecture.as_deref().map(Cow::Borrowed)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn sample_ctx() -> ScoopVarContext {
        ScoopVarContext {
            app: "vscode".into(),
            version: "1.95.0".into(),
            dir: PathBuf::from(r"C:\Scoop\apps\vscode\current"),
            original_dir: PathBuf::from(r"C:\Scoop\apps\vscode\1.95.0"),
            persist_dir: PathBuf::from(r"C:\Scoop\persist\vscode"),
            scoop_dir: PathBuf::from(r"C:\Scoop"),
            global_dir: PathBuf::from(r"C:\ProgramData\scoop"),
            buckets_dir: PathBuf::from(r"C:\Scoop\buckets"),
            cache_dir: PathBuf::from(r"C:\Scoop\cache"),
            fname: Some("setup.exe".into()),
            architecture: Some("64bit".into()),
        }
    }

    #[test]
    fn test_scoop_var_expansion() {
        let ctx = sample_ctx();

        assert_eq!(
            ctx.expand_str(r#"reg import "$dir\install-context.reg""#),
            r#"reg import "C:\Scoop\apps\vscode\current\install-context.reg""#
        );
        assert_eq!(
            ctx.expand_str(r#"${dir}\a $Dir\b $persist_dir\c $original_dir $version $app"#),
            r#"C:\Scoop\apps\vscode\current\a C:\Scoop\apps\vscode\current\b C:\Scoop\persist\vscode\c C:\Scoop\apps\vscode\1.95.0 1.95.0 vscode"#
        );
        // Must not partially match unknown identifiers starting with a known prefix
        assert_eq!(
            ctx.expand_str("keep $dir_extra and $unknown untouched"),
            "keep $dir_extra and $unknown untouched"
        );
    }

    #[test]
    fn test_scoop_var_edge_cases() {
        let ctx = sample_ctx();

        // Backtick escape preserves literal `$dir`
        assert_eq!(
            ctx.expand_str(r#"literal `$dir vs real $dir"#),
            r#"literal $dir vs real C:\Scoop\apps\vscode\current"#
        );
        // Unclosed `${` and nested `${` handled in O(N) without panicking
        assert_eq!(
            ctx.expand_str("${unclosed ${dir} and ${very_long_unclosed_name"),
            r#"${unclosed C:\Scoop\apps\vscode\current and ${very_long_unclosed_name"#
        );
        // Multi-byte UTF-8 (Chinese characters)
        assert_eq!(
            ctx.expand_str(r#"请运行 "$dir\安装右键菜单.reg"（版本 $version）"#),
            r#"请运行 "C:\Scoop\apps\vscode\current\安装右键菜单.reg"（版本 1.95.0）"#
        );
        // No double-expansion even if a substituted value itself contains `$app`
        let tricky = ScoopVarContext {
            dir: PathBuf::from(r"C:\Users\$app\scoop\apps\vscode\current"),
            ..ctx
        };
        assert_eq!(
            tricky.expand_str("$dir"),
            r"C:\Users\$app\scoop\apps\vscode\current"
        );
    }

    #[test]
    fn test_bin_and_persist_list_parsing() {
        let m = Manifest::parse_str(
            r#"{
              "version": "1.0.0",
              "bin": ["bin\\foo.exe", "bar.exe", ["sub/app.exe", "myalias", "--cfg", "$persist_dir"]],
              "persist": ["config", "logs", ["a/src", "dst"]]
            }"#,
            "test",
        )
        .unwrap();
        let res = m.resolve_for_arch("64bit");

        assert_eq!(res.bins.len(), 3);
        assert_eq!(res.bins[0].alias, "foo");
        assert_eq!(res.bins[1].alias, "bar");
        assert_eq!(res.bins[2].alias, "myalias");
        assert_eq!(res.bins[2].args, vec!["--cfg", "$persist_dir"]);

        assert_eq!(res.persist.len(), 3);
        assert_eq!(res.persist[0].source, "config");
        assert_eq!(res.persist[0].target, "config");
        assert_eq!(res.persist[1].source, "logs");
        assert_eq!(res.persist[1].target, "logs");
        assert_eq!(res.persist[2].source, "a/src");
        assert_eq!(res.persist[2].target, "dst");

        let single = Manifest::parse_str(
            r#"{"version":"1.0.0","bin":"rg.exe","persist":"data"}"#,
            "single",
        )
        .unwrap()
        .resolve_for_arch("64bit");
        assert_eq!(single.bins.len(), 1);
        assert_eq!(single.bins[0].alias, "rg");
        assert_eq!(single.persist.len(), 1);
        assert_eq!(single.persist[0].target, "data");
    }

    #[test]
    fn test_shortcuts_null_hooks_merge_and_extract_indexing() {
        let m = Manifest::parse_str(
            r#"{
              "version": "2.0.0",
              "url": ["https://example.com/a.zip", "https://example.com/b.zip"],
              "extract_dir": "shared_dir",
              "extract_to": ["", "plugins"],
              "shortcuts": [["app.exe", "My App", null, "app.ico"]],
              "pre_install": "echo top-pre",
              "post_install": ["echo top-post"],
              "architecture": {
                "64bit": {
                  "pre_install": "echo arch-pre",
                  "post_install": "echo arch-post"
                }
              }
            }"#,
            "test",
        )
        .unwrap();
        let res = m.resolve_for_arch("64bit");

        assert_eq!(res.shortcuts.len(), 1);
        assert_eq!(res.shortcuts[0].args, None);
        assert_eq!(res.shortcuts[0].icon.as_deref(), Some("app.ico"));

        // Scalar extract_dir broadcasts to all URLs; array extract_to maps by index
        assert_eq!(res.downloads[0].extract_dir.as_deref(), Some("shared_dir"));
        assert_eq!(res.downloads[1].extract_dir.as_deref(), Some("shared_dir"));
        assert_eq!(res.downloads[0].extract_to, None);
        assert_eq!(res.downloads[1].extract_to.as_deref(), Some("plugins"));

        // Single-element array must NOT broadcast to URL[1]
        let arr1 = Manifest::parse_str(
            r#"{
              "version": "2.0.0",
              "url": ["https://example.com/a.zip", "https://example.com/b.zip"],
              "extract_to": ["only-first"]
            }"#,
            "arr1",
        )
        .unwrap()
        .resolve_for_arch("64bit");
        assert_eq!(arr1.downloads[0].extract_to.as_deref(), Some("only-first"));
        assert_eq!(arr1.downloads[1].extract_to, None);

        // Top-level and arch-specific lifecycle scripts execute in order
        assert_eq!(res.pre_install, vec!["echo top-pre", "echo arch-pre"]);
        assert_eq!(res.post_install, vec!["echo top-post", "echo arch-post"]);
    }

    #[test]
    fn test_suggest_psmodule_cookie_innosetup_and_fname_var() {
        let m = Manifest::parse_str(
            r#"{
              "version": "3.0.0",
              "url": "https://example.com/setup.exe",
              "innosetup": true,
              "cookie": { "oraclelicense": "accept", "region": "us" },
              "psmodule": { "name": "posh-git" },
              "suggest": {
                "JDK": ["extras/oraclejdk", "openjdk"],
                "Runtime": "vcredist"
              }
            }"#,
            "batch2",
        )
        .unwrap();
        let res = m.resolve_for_arch("64bit");

        assert!(res.innosetup);
        assert_eq!(res.psmodule.as_ref().unwrap().name, "posh-git");
        assert_eq!(
            res.downloads[0].cookie.as_deref(),
            Some("oraclelicense=accept; region=us")
        );
        assert_eq!(res.suggest["JDK"], vec!["extras/oraclejdk", "openjdk"]);
        assert_eq!(res.suggest["Runtime"], vec!["vcredist"]);

        let ctx = sample_ctx();
        assert_eq!(
            ctx.expand_str("/S /FILE=$fname /ARCH=$architecture"),
            "/S /FILE=setup.exe /ARCH=64bit"
        );
    }

    #[test]
    fn test_url_fragment_cookie_and_path_segment_hardening() {
        // Backslash/dotdot traversal in `#/` fragment must be stripped to safe filename
        let (fetch, fname) = parse_scoop_url(r"https://example.com/app.zip#/..\..\evil.exe");
        assert_eq!(fetch, "https://example.com/app.zip");
        assert_eq!(fname, "evil.exe");

        let (_, fname_dotdot) = parse_scoop_url("https://example.com/app.zip#/..");
        assert_eq!(fname_dotdot, "download");

        // Cookie sanitization drops keys/values with control chars or `;`/`=` in keys
        let m = Manifest::parse_str(
            r#"{
              "version": "1.0.0",
              "url": "https://example.com/a.zip",
              "cookie": {
                "good": "val",
                "bad;key": "1",
                "bad=key": "2",
                "crlf": "ok\r\nX-Injected: 1",
                "bad\nkey": "3"
              }
            }"#,
            "cookie-sec",
        )
        .unwrap()
        .resolve_for_arch("64bit");
        assert_eq!(m.downloads[0].cookie.as_deref(), Some("good=val"));

        // validate_path_segment rejects traversal, drive prefixes, control chars
        use crate::core::fs_ops::validate_path_segment;
        assert!(validate_path_segment("1.2.3-rc1", "version").is_ok());
        for bad in ["", ".", "..", "a/b", r"a\b", "C:foo", "a\nb", "a\0b"] {
            assert!(
                validate_path_segment(bad, "test").is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }
}
