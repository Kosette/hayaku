use crate::cli::PrefixArgs;
use crate::config::ScoopPaths;
use crate::core::state::{find_installed_app, read_installed_app};
use crate::error::{HayakuError, Result};
use crate::manifest::spec::AppSpec;
use crate::ui;

pub async fn run(paths: &ScoopPaths, args: PrefixArgs) -> Result<()> {
    let spec = AppSpec::parse(&args.app)?;
    let inst = if args.global {
        read_installed_app(paths, &spec.name, true)
    } else {
        find_installed_app(paths, &spec.name)
    };
    let Some(inst) = inst else {
        return Err(HayakuError::AppNotInstalled(spec.name));
    };
    if inst.failed {
        return Err(HayakuError::Other(format!(
            "'{}' has a broken installation (missing 'current'); run 'hk reset {}' or reinstall",
            inst.name, inst.name
        )));
    }

    ui::verbose(&format!(
        "prefix '{}' (global={}) -> {}",
        inst.name,
        inst.global,
        inst.current_dir.display()
    ));
    // Bare path with no ANSI escape codes so it works cleanly in shell substitution (`cd $(hk prefix app)`)
    println!("{}", inst.current_dir.display());
    Ok(())
}
