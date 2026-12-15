use std::collections::HashSet;

use crate::cli::HoldArgs;
use crate::config::ScoopPaths;
use crate::core::lock::AppLock;
use crate::core::state::{find_installed_app, read_installed_app, set_app_hold};
use crate::error::{HayakuError, Result};
use crate::manifest::spec::AppSpec;
use crate::ui;

pub async fn run_hold(paths: &ScoopPaths, args: HoldArgs) -> Result<()> {
    toggle_hold(paths, args, true)
}

pub async fn run_unhold(paths: &ScoopPaths, args: HoldArgs) -> Result<()> {
    toggle_hold(paths, args, false)
}

fn toggle_hold(paths: &ScoopPaths, args: HoldArgs, hold: bool) -> Result<()> {
    let mut seen = HashSet::new();

    for raw in &args.apps {
        let spec = AppSpec::parse(raw)?;
        let inst = if args.global {
            read_installed_app(paths, &spec.name, true)
        } else {
            find_installed_app(paths, &spec.name)
        };
        let Some(inst) = inst else {
            return Err(HayakuError::AppNotInstalled(spec.name));
        };
        if !seen.insert((inst.name.to_ascii_lowercase(), inst.global)) {
            continue;
        }
        if inst.failed {
            return Err(HayakuError::Other(format!(
                "'{}' has a broken installation (missing 'current'); run 'hk reset {}' or reinstall first",
                inst.name, inst.name
            )));
        }

        let _lock = AppLock::try_acquire(paths, &inst.name)?;
        if inst.held == hold {
            if hold {
                println!(
                    "{}",
                    ui::style_yellow(&format!("'{}' is already held.", inst.name))
                );
            } else {
                println!(
                    "{}",
                    ui::style_yellow(&format!("'{}' is not currently held.", inst.name))
                );
            }
            continue;
        }

        ui::verbose(&format!(
            "{} '{}' in {}",
            if hold { "holding" } else { "unholding" },
            inst.name,
            inst.current_dir.display()
        ));
        set_app_hold(&inst.current_dir, hold)?;

        if hold {
            println!(
                "{}",
                ui::style_green(&format!(
                    "'{}' is now held and will be skipped by updates.",
                    inst.name
                ))
            );
        } else {
            println!(
                "{}",
                ui::style_green(&format!(
                    "'{}' is no longer held and can be updated again.",
                    inst.name
                ))
            );
        }
    }

    Ok(())
}
