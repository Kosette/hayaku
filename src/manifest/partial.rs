use serde::Deserialize;

use super::BinEntry;

/// Minimal borrowed-friendly manifest representation for ultra-fast cold indexing & search.
/// Skips `url`, `hash`, `autoupdate`, `checkver`, `shortcuts`, `notes`, etc.
#[derive(Debug, Deserialize)]
pub struct IndexManifest {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub bin: Option<BinField>,
    #[serde(default)]
    pub architecture: Option<PartialArchMap>,
}

#[derive(Debug, Deserialize)]
pub struct PartialArchMap {
    #[serde(rename = "64bit")]
    pub bit64: Option<PartialArchSpec>,
    #[serde(rename = "32bit")]
    pub bit32: Option<PartialArchSpec>,
    pub arm64: Option<PartialArchSpec>,
}

#[derive(Debug, Deserialize)]
pub struct PartialArchSpec {
    #[serde(default)]
    pub bin: Option<BinField>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum BinField {
    Single(BinEntry),
    Multiple(Vec<BinEntry>),
}

impl IndexManifest {
    /// Extract all shim/executable names referenced by this manifest across architectures.
    pub fn collect_bin_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        let mut push_field = |bf: &Option<BinField>| {
            if let Some(field) = bf {
                match field {
                    BinField::Single(e) => {
                        if let Some(n) = e.display_name() {
                            if !names.iter().any(|x: &String| x.eq_ignore_ascii_case(&n)) {
                                names.push(n);
                            }
                        }
                    }
                    BinField::Multiple(list) => {
                        for e in list {
                            if let Some(n) = e.display_name() {
                                if !names.iter().any(|x: &String| x.eq_ignore_ascii_case(&n)) {
                                    names.push(n);
                                }
                            }
                        }
                    }
                }
            }
        };

        push_field(&self.bin);
        if let Some(arch) = &self.architecture {
            if let Some(s) = &arch.bit64 {
                push_field(&s.bin);
            }
            if let Some(s) = &arch.bit32 {
                push_field(&s.bin);
            }
            if let Some(s) = &arch.arm64 {
                push_field(&s.bin);
            }
        }
        names
    }
}

/// Ultra-minimal manifest struct for `status` version comparisons.
#[derive(Debug, Deserialize)]
pub struct VersionOnlyManifest {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub depends: Option<super::StringOrVec>,
}
