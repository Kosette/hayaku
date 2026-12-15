use std::fs::File;
use std::io::{self, BufReader, BufWriter, Write};

use crate::cli::CatArgs;
use crate::config::ScoopPaths;
use crate::error::{HayakuError, Result};
use crate::manifest::spec::{AppSpec, resolve_manifest};
use crate::ui;

pub async fn run(paths: &ScoopPaths, args: CatArgs) -> Result<()> {
    let spec = AppSpec::parse(&args.app)?;
    let loc = resolve_manifest(paths, &spec)?;

    let stdout = io::stdout();
    let mut handle = stdout.lock();

    // Fast zero-copy path when piped or --raw or color disabled
    if args.raw || !ui::color_enabled() {
        let mut reader =
            BufReader::new(File::open(&loc.path).map_err(|e| HayakuError::io_path(&loc.path, e))?);
        io::copy(&mut reader, &mut handle)?;
        handle.flush()?;
        return Ok(());
    }

    // Pretty syntax-highlighted TTY path
    let raw = std::fs::read_to_string(&loc.path).map_err(|e| HayakuError::io_path(&loc.path, e))?;
    let mut writer = BufWriter::new(handle);
    ui::write_highlighted_json(&mut writer, &raw)?;
    if !raw.ends_with('\n') {
        writeln!(writer)?;
    }
    writer.flush()?;
    Ok(())
}
