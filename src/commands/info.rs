use serde::Serialize;
use std::collections::BTreeMap;
use std::io::{self, BufWriter, Write};

use crate::cli::InfoArgs;
use crate::config::ScoopPaths;
use crate::core::state::find_installed_app;
use crate::error::Result;
use crate::manifest::spec::{AppSpec, resolve_manifest};
use crate::manifest::{Manifest, ScoopVarContext};
use crate::platform;
use crate::ui;

#[derive(Debug, Serialize)]
struct InfoReport {
    name: String,
    description: Option<String>,
    version: String,
    bucket: Option<String>,
    website: Option<String>,
    license: Option<String>,
    installed: Option<String>,
    installed_path: Option<String>,
    binaries: Vec<String>,
    dependencies: Vec<String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    suggestions: BTreeMap<String, Vec<String>>,
    notes: Vec<String>,
    manifest_path: String,
}

pub async fn run(paths: &ScoopPaths, args: InfoArgs) -> Result<()> {
    let spec = AppSpec::parse(&args.app)?;
    let loc = resolve_manifest(paths, &spec)?;
    let manifest = Manifest::from_file(&loc.path)?;
    let resolved = manifest.resolve_for_arch(platform::default_arch());
    let installed = find_installed_app(paths, &loc.app);

    let var_ctx = match &installed {
        Some(inst) => ScoopVarContext::from_paths(paths, &loc.app, &inst.version, inst.global)
            .with_dir(inst.current_dir.clone()),
        None => ScoopVarContext::from_paths(paths, &loc.app, &resolved.version, false),
    };
    let expanded_notes = var_ctx.expand_lines(&resolved.notes);

    let report = InfoReport {
        name: loc.app.clone(),
        description: resolved.description.clone(),
        version: resolved.version.clone(),
        bucket: loc.bucket.clone(),
        website: resolved.homepage.clone(),
        license: resolved.license.as_ref().map(|l| l.display()),
        installed: installed.as_ref().map(|i| {
            let mut s = i.version.clone();
            let tags = i.info_tags();
            if !tags.is_empty() {
                s.push_str(&format!(" ({tags})"));
            }
            s
        }),
        installed_path: installed
            .as_ref()
            .map(|i| i.current_dir.display().to_string()),
        binaries: resolved.bins.iter().map(|b| b.alias.clone()).collect(),
        dependencies: resolved.depends.clone(),
        suggestions: resolved.suggest.clone(),
        notes: expanded_notes,
        manifest_path: loc.path.display().to_string(),
    };

    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());

    if args.json {
        serde_json::to_writer_pretty(&mut out, &report).map_err(|e| {
            crate::error::HayakuError::Json {
                context: "info output".into(),
                source: e,
            }
        })?;
        writeln!(out)?;
        out.flush()?;
        return Ok(());
    }

    let mut row = |label: &str, val: &str| -> io::Result<()> {
        writeln!(out, "{:<13}: {}", ui::style_bold(label), val)
    };

    row("Name", &ui::style_green(&report.name))?;
    if let Some(ref d) = report.description {
        row("Description", d)?;
    }
    row("Version", &report.version)?;
    if let Some(ref b) = report.bucket {
        row("Bucket", &ui::style_cyan(b))?;
    }
    if let Some(ref w) = report.website {
        row("Website", w)?;
    }
    if let Some(ref l) = report.license {
        row("License", l)?;
    }
    if let Some(ref inst) = report.installed {
        row("Installed", &ui::style_green(inst))?;
        if let Some(ref p) = report.installed_path {
            row("Path", &ui::style_dim(p))?;
        }
    } else {
        row("Installed", &ui::style_dim("No"))?;
    }
    if !report.binaries.is_empty() {
        row("Binaries", &report.binaries.join(" "))?;
    }
    if !report.dependencies.is_empty() {
        row("Dependencies", &report.dependencies.join(", "))?;
    }
    if !report.suggestions.is_empty() {
        let summary: Vec<String> = report
            .suggestions
            .iter()
            .map(|(feat, cands)| format!("{feat}: {}", cands.join(" | ")))
            .collect();
        row("Suggestions", &summary.join("; "))?;
    }
    if ui::is_verbose() {
        row("Manifest", &report.manifest_path)?;
        for (idx, dl) in resolved.downloads.iter().enumerate() {
            row(&format!("URL[{}]", idx), &dl.fetch_url)?;
            if let Some(ref h) = dl.hash {
                row(&format!("Hash[{}]", idx), h)?;
            }
        }
    }
    if !report.notes.is_empty() {
        writeln!(out, "\n{}:", ui::style_bold("Notes"))?;
        for line in &report.notes {
            writeln!(out, "  {line}")?;
        }
    }

    out.flush()?;
    Ok(())
}
