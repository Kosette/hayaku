use chrono::{DateTime, Local};
use regex::RegexBuilder;
use std::io::{self, BufWriter, Write};

use crate::cli::ListArgs;
use crate::config::ScoopPaths;
use crate::core::state::{InstalledApp, list_installed_apps};
use crate::error::Result;
use crate::ui;

pub async fn run(paths: &ScoopPaths, args: ListArgs) -> Result<()> {
    let paths_clone = paths.clone();
    let mut apps = tokio::task::spawn_blocking(move || list_installed_apps(&paths_clone))
        .await
        .map_err(|e| crate::error::HayakuError::Other(e.to_string()))?;

    if let Some(ref query) = args.query {
        let re = RegexBuilder::new(query).case_insensitive(true).build().ok();
        let q_lower = query.to_ascii_lowercase();
        apps.retain(|a| match &re {
            Some(r) => r.is_match(&a.name),
            None => a.name.to_ascii_lowercase().contains(&q_lower),
        });
    }

    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());

    if args.json {
        serde_json::to_writer_pretty(&mut out, &apps).map_err(|e| {
            crate::error::HayakuError::Json {
                context: "list output".into(),
                source: e,
            }
        })?;
        writeln!(out)?;
        out.flush()?;
        return Ok(());
    }

    if apps.is_empty() {
        if let Some(q) = args.query {
            writeln!(out, "No installed apps matching '{q}'.")?;
        } else {
            writeln!(out, "There aren't any apps installed.")?;
        }
        out.flush()?;
        return Ok(());
    }

    writeln!(out, "Installed apps:\n")?;
    let rows: Vec<Vec<String>> = apps.iter().map(format_app_row).collect();
    ui::write_table(
        &mut out,
        &["Name", "Version", "Source", "Updated", "Info"],
        &rows,
    )?;
    writeln!(out)?;
    out.flush()?;
    Ok(())
}

fn format_app_row(app: &InstalledApp) -> Vec<String> {
    let updated = app
        .updated_unix
        .and_then(|ts| DateTime::from_timestamp(ts, 0))
        .map(|dt| {
            let local: DateTime<Local> = dt.with_timezone(&Local);
            local.format("%Y-%m-%d %H:%M:%S").to_string()
        })
        .unwrap_or_default();

    let name = if app.failed {
        ui::style_red(&app.name)
    } else {
        ui::style_green(&app.name)
    };

    let info = app.info_tags();
    let info_styled = if app.failed {
        ui::style_red(&info)
    } else if app.held {
        ui::style_yellow(&info)
    } else {
        info
    };

    vec![
        name,
        app.version.clone(),
        ui::style_cyan(&app.source),
        ui::style_dim(&updated),
        info_styled,
    ]
}
