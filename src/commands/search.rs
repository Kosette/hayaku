use rayon::prelude::*;
use regex::{Regex, RegexBuilder};
use serde::Serialize;
use std::io::{self, BufWriter, Write};

use crate::cli::SearchArgs;
use crate::config::ScoopPaths;
use crate::error::Result;
use crate::index::load_or_build_index;
use crate::ui;

#[derive(Debug, Serialize)]
pub struct SearchHit {
    pub bucket: String,
    pub name: String,
    pub version: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub matched_bins: Vec<String>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub description: String,
}

enum Matcher {
    All,
    Substring(String),
    Regex(Regex),
}

impl Matcher {
    fn new(query: Option<&str>) -> Self {
        let Some(q) = query.filter(|s| !s.is_empty()) else {
            return Self::All;
        };
        let has_regex_meta = q.bytes().any(|b| {
            matches!(
                b,
                b'^' | b'$'
                    | b'*'
                    | b'+'
                    | b'?'
                    | b'('
                    | b')'
                    | b'['
                    | b']'
                    | b'{'
                    | b'}'
                    | b'|'
                    | b'\\'
            )
        });
        if has_regex_meta {
            if let Ok(re) = RegexBuilder::new(q).case_insensitive(true).build() {
                return Self::Regex(re);
            }
        }
        Self::Substring(q.to_ascii_lowercase())
    }

    #[inline]
    fn is_match(&self, haystack: &str) -> bool {
        match self {
            Self::All => true,
            Self::Substring(needle) => contains_ascii_ci(haystack, needle),
            Self::Regex(re) => re.is_match(haystack),
        }
    }
}

/// Fast zero-allocation ASCII case-insensitive substring search (falls back to Unicode lowercase if non-ASCII).
#[inline]
fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let h = haystack.as_bytes();
        let n = needle_lower.as_bytes();
        if n.len() > h.len() {
            return false;
        }
        let first_lo = n[0];
        let first_hi = first_lo.to_ascii_uppercase();
        let last_start = h.len() - n.len();
        let mut i = 0;
        while i <= last_start {
            // Fast scan using memchr2 for the first byte (lower or upper)
            let offset = if first_lo == first_hi {
                memchr::memchr(first_lo, &h[i..=last_start])
            } else {
                memchr::memchr2(first_lo, first_hi, &h[i..=last_start])
            };
            let Some(pos) = offset else {
                return false;
            };
            let idx = i + pos;
            if h[idx..idx + n.len()].eq_ignore_ascii_case(n) {
                return true;
            }
            i = idx + 1;
        }
        false
    } else {
        haystack
            .to_lowercase()
            .contains(&needle_lower.to_lowercase())
    }
}

pub async fn run(paths: &ScoopPaths, args: SearchArgs) -> Result<()> {
    let paths_clone = paths.clone();
    let query = args.query.clone();
    let search_desc = args.desc;
    let no_cache = args.no_cache;

    // Offload mmap/index loading and parallel search onto blocking/Rayon pool (never blocks Tokio)
    let grouped_hits: Vec<(String, Vec<SearchHit>)> = tokio::task::spawn_blocking(move || {
        let matcher = Matcher::new(query.as_deref());
        let index_buf = load_or_build_index(&paths_clone, no_cache);
        let Some(archived) = index_buf.as_archived() else {
            return Vec::new();
        };

        archived
            .buckets
            .as_slice()
            .par_iter()
            .filter_map(|bucket| {
                let bucket_name = bucket.name.as_str();
                let hits: Vec<SearchHit> = bucket
                    .apps
                    .as_slice()
                    .par_iter()
                    .filter_map(|app| {
                        let name = app.name.as_str();
                        let name_match = matcher.is_match(name);
                        let matched_bins: Vec<String> = app
                            .bins
                            .iter()
                            .filter(|b| matcher.is_match(b.as_str()))
                            .map(|b| b.as_str().to_string())
                            .collect();
                        let desc = app.description.as_str();
                        let desc_match = search_desc && !desc.is_empty() && matcher.is_match(desc);

                        if name_match || !matched_bins.is_empty() || desc_match {
                            Some(SearchHit {
                                bucket: bucket_name.to_string(),
                                name: name.to_string(),
                                version: app.version.as_str().to_string(),
                                matched_bins: if name_match { Vec::new() } else { matched_bins },
                                description: if search_desc {
                                    desc.to_string()
                                } else {
                                    String::new()
                                },
                            })
                        } else {
                            None
                        }
                    })
                    .collect();

                if hits.is_empty() {
                    None
                } else {
                    Some((bucket_name.to_string(), hits))
                }
            })
            .collect()
    })
    .await
    .map_err(|e| crate::error::HayakuError::Other(e.to_string()))?;

    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());

    if args.json {
        let flat: Vec<&SearchHit> = grouped_hits.iter().flat_map(|(_, h)| h.iter()).collect();
        serde_json::to_writer_pretty(&mut out, &flat).map_err(|e| {
            crate::error::HayakuError::Json {
                context: "search output".into(),
                source: e,
            }
        })?;
        writeln!(out)?;
        out.flush()?;
        return Ok(());
    }

    if grouped_hits.is_empty() {
        writeln!(out, "WARN  No matches found.")?;
        out.flush()?;
        return Ok(());
    }

    writeln!(out, "Results from local buckets...\n")?;
    for (bucket, hits) in &grouped_hits {
        writeln!(out, "'{}' bucket:", ui::style_cyan(bucket))?;
        for hit in hits {
            let mut line = format!(
                "    {} {}",
                ui::style_green(&hit.name),
                ui::style_dim(&format!("({})", hit.version))
            );
            if !hit.matched_bins.is_empty() {
                line.push_str(&format!(
                    " --> includes '{}'",
                    ui::style_yellow(&hit.matched_bins.join("', '"))
                ));
            }
            if args.desc && !hit.description.is_empty() {
                line.push_str(&format!(" — {}", hit.description));
            }
            writeln!(out, "{line}")?;
        }
        writeln!(out)?;
        // Stream bucket-by-bucket so user sees matches immediately
        out.flush()?;
    }

    Ok(())
}
