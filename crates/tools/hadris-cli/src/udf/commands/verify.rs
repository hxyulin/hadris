use std::io;

use anyhow::Result;
use hadris_fs::FileType;
use hadris_fs::sync::FileSystem;

use super::super::args::VerifyArgs;
use super::copy_node;
use crate::common::Negative;
use crate::vfs::{WalkEvent, lossy_entries, walk_listed, with_node};

/// Verify UDF image structural integrity: open the volume, then walk the
/// whole tree and read every file.
pub fn verify(args: VerifyArgs) -> Result<()> {
    println!("Verifying: {}", args.input.display());

    let mut udf = match super::open(&args.input, &args.locate) {
        Ok(udf) => {
            println!("  [OK] Anchor, volume descriptors and file set descriptor");
            udf
        }
        Err(e) => {
            println!("  [FAIL] Could not open UDF image: {e}");
            return Err(e);
        }
    };
    println!(
        "  Volume ID:    {}",
        udf.info().id(hadris_udf::UdfId::Volume)
    );
    println!("  UDF revision: {}", udf.info().revision());

    let (mut files, mut dirs, mut errors) = (0, 0, Vec::new());
    let root = udf.root();
    walk_listed(
        &mut udf,
        root,
        |udf, dir, _| lossy_entries(udf, dir),
        |udf, path, event| {
            match event {
                WalkEvent::Entry { parent, entry } => {
                    if args.verbose {
                        println!("  {path}");
                    }
                    let kind = entry.meta.file_type();
                    dirs += usize::from(kind.is_dir());
                    files += usize::from(!kind.is_dir());
                    if kind == FileType::File {
                        let read = udf
                            .lookup(parent, entry.name())
                            .map_err(Into::into)
                            .and_then(|node| {
                                with_node(udf, node, |udf, node| {
                                    copy_node(udf, node, &mut io::sink())
                                })
                            });
                        if let Err(error) = read {
                            errors.push(format!("{path}: {error}"));
                        }
                    }
                }
                WalkEvent::ListError(error) => errors.push(format!("{path}: {error}")),
                WalkEvent::AncestorError(error) => errors.push(error.to_string()),
            }
            Ok(())
        },
    )?;
    println!(
        "  Directory tree: {files} files, {dirs} directories, {} errors",
        errors.len()
    );
    if errors.is_empty() {
        println!("Verification passed: No issues found");
        return Ok(());
    }
    for error in &errors {
        println!("  [FAIL] {error}");
    }
    Err(Negative(format!("{} error(s) found", errors.len())).into())
}
