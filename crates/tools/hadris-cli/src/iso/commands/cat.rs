use std::io::{self, Write};

use anyhow::{Context, Result};
use hadris_fs::OpenOptions;
use hadris_fs::sync::Volume;

use crate::optical::CatArgs;

use super::view_for;

/// Print file contents to stdout
pub fn cat(args: CatArgs) -> Result<()> {
    let vol = Volume::new(view_for(args.locate.open(&args.input)?, &args.path)?);
    let mut file = vol
        .open(&args.path, OpenOptions::new().read())
        .with_context(|| format!("File not found: {}", args.path))?;
    let mut stdout = io::stdout().lock();
    io::copy(&mut file, &mut stdout)?;
    stdout.flush()?;
    Ok(())
}
