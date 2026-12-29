//! `hadris detect`: every format an image or device holds.

use std::path::PathBuf;

use anyhow::{Context, Result};
use hadris::ImageFormat;

use crate::common::Negative;
use crate::dmg::Image;

#[derive(clap::Args)]
pub struct Args {
    /// Path to the image or device
    image: PathBuf,
}

/// Prints each format `hadris::sync::detect` finds, most specific first,
/// with the damage a mount would report. Fails when nothing is recognized.
pub fn run(args: Args) -> Result<()> {
    let mut dev = Image::open(&args.image)?;
    let found = hadris::sync::detect(&mut dev)
        .with_context(|| format!("cannot read {}", args.image.display()))?;
    if matches!(dev, Image::Dmg(_)) {
        println!("DMG (UDIF)");
    } else if found.first().is_none() {
        return Err(Negative(format!("no known format in {}", args.image.display())).into());
    }
    for candidate in found.iter() {
        let name = name(candidate.format());
        match candidate.damage() {
            Some(err) => println!("{name} (damaged: {err})"),
            None => println!("{name}"),
        }
    }
    Ok(())
}

pub fn name(format: ImageFormat) -> String {
    match format {
        ImageFormat::Fat(kind) => format!("{kind:?}").to_uppercase(),
        ImageFormat::ExFat => "exFAT".into(),
        ImageFormat::Iso => "ISO 9660".into(),
        ImageFormat::Udf => "UDF".into(),
        ImageFormat::IsoUdfBridge => "ISO 9660 and UDF bridge".into(),
        ImageFormat::Cpio(format) => format!("cpio ({format:?})"),
        ImageFormat::Apm => "Apple Partition Map".into(),
        ImageFormat::Mbr => "MBR partition table".into(),
        ImageFormat::Gpt => "GPT partition table".into(),
        ImageFormat::Apfs => "APFS container".into(),
        ImageFormat::HfsPlus => "HFS+".into(),
        ImageFormat::HfsX => "HFSX".into(),
        ImageFormat::Ntfs => "NTFS".into(),
        other => format!("{other:?}"),
    }
}
