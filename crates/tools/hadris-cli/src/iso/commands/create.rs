use anyhow::Result;
use hadris_fs::DateTime;
use hadris_iso::{Hybrid, IsoId, IsoOptions};

use super::super::args::{CreateArgs, IsoFlags};

use super::{with_boot, with_extensions, write_image};
use crate::common::{build_time, print_warnings, read_source};

/// Create a new ISO image
pub fn create(args: CreateArgs) -> Result<()> {
    let output = &args.target.output;
    if args.verbose {
        println!("Creating ISO from: {}", args.source.display());
        println!("Output: {}", output.display());
    }

    let tree = read_source(&args.source)?;
    let options = iso_options(&args.iso, build_time()?);

    if args.dry_run {
        let report = hadris_iso::plan(&tree, &options)?;
        println!(
            "Estimated size: {} bytes ({} sectors)",
            report.size(),
            report.size() / 2048
        );
        print_warnings(&report, args.verbose);
        return Ok(());
    }

    let report = write_image(&args.target, &tree, &options, args.verbose)?;

    if args.verbose {
        println!(
            "Created ISO: {} ({} bytes)",
            output.display(),
            report.size()
        );
    } else {
        println!("Created: {}", output.display());
    }

    Ok(())
}

/// The writer options `flags` ask for, dated `time`.
pub fn iso_options(flags: &IsoFlags, time: DateTime) -> IsoOptions {
    let mut options = IsoOptions::default()
        .with_level(flags.level.level)
        .with_name_case(flags.level.name_case)
        .with_time(time);
    let ids = [
        (IsoId::Volume, Some(&flags.volume_name), true),
        (IsoId::System, flags.system_id.as_ref(), false),
        (IsoId::VolumeSet, flags.volume_set_id.as_ref(), true),
        (IsoId::Publisher, flags.publisher_id.as_ref(), false),
        (IsoId::Preparer, flags.preparer_id.as_ref(), false),
        (IsoId::Application, flags.application_id.as_ref(), false),
    ];
    for (id, value, d_chars) in ids {
        if let Some(value) = value {
            let value = if flags.strict_charset {
                strict(value, d_chars)
            } else {
                value.clone()
            };
            options = options.with_id(id, &value);
        }
    }
    options = with_extensions(options, flags.joliet, flags.rock_ridge);
    options = with_boot(
        options,
        flags.boot.as_deref(),
        flags.efi_boot.as_deref(),
        (flags.boot_load_size != 0).then_some(flags.boot_load_size),
        flags.boot_info_table,
    );

    let hybrid = match (flags.hybrid_mbr, flags.hybrid_gpt) {
        (true, true) => Some(Hybrid::gpt_hybrid_mbr()),
        (false, true) => Some(Hybrid::gpt()),
        (true, false) => Some(Hybrid::mbr()),
        (false, false) => None,
    };
    if let Some(hybrid) = hybrid {
        options = options.with_hybrid(hybrid);
    }
    options
}

/// `id` in the ECMA-119 d-characters, or a-characters without `d_chars`:
/// lowercase becomes uppercase and other characters `_`.
fn strict(id: &str, d_chars: bool) -> String {
    id.chars()
        .map(|ch| {
            let ch = ch.to_ascii_uppercase();
            if ch.is_ascii_uppercase()
                || ch.is_ascii_digit()
                || ch == '_'
                || (!d_chars && " !\"%&'()*+,-./:;<=>?".contains(ch))
            {
                ch
            } else {
                '_'
            }
        })
        .collect()
}
