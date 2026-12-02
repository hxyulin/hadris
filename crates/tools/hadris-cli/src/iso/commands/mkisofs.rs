use anyhow::Result;
use hadris_iso::{Hybrid, IsoId, IsoOptions};

use super::super::args::MkisofsArgs;

use super::{with_boot, with_extensions, write_image};
use crate::common::{build_time, read_source};

/// xorriso-compatible mkisofs mode
pub fn mkisofs(args: MkisofsArgs) -> Result<()> {
    let output_path = args.output.unwrap_or_else(|| {
        let mut p = args.source.clone();
        p.set_extension("iso");
        p
    });

    let tree = read_source(&args.source)?;

    let volume = args.volume_name.as_deref().unwrap_or("CDROM");
    let mut options = IsoOptions::default()
        .with_id(IsoId::Volume, volume)
        .with_time(build_time()?);
    options = with_extensions(options, args.joliet, args.rock_ridge);

    if let Some(boot_path) = &args.boot_image {
        options = with_boot(
            options,
            Some(boot_path),
            args.efi_boot.as_deref(),
            Some(args.boot_load_size.unwrap_or(4)),
            args.boot_info_table,
        );
    }

    if let Some(mbr) = &args.isohybrid_mbr {
        options = options.with_hybrid(Hybrid::mbr().with_bootstrap(&std::fs::read(mbr)?));
    }

    let target = crate::common::Target {
        output: output_path,
        force: args.force,
    };
    let report = write_image(&target, &tree, &options, false)?;
    println!(
        "Written to {} ({} bytes)",
        target.output.display(),
        report.size().max(32 * 2048)
    );

    Ok(())
}
