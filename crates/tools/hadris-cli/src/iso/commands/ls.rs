use anyhow::Result;

use crate::optical::LsArgs;

use super::{first_block, list_dir, view_for};
use crate::vfs::print_optical_listing;

/// List directory contents
pub fn ls(args: LsArgs) -> Result<()> {
    let mut view = view_for(args.locate.open(&args.input)?, &args.path)?;
    let entries = list_dir(&mut view, &args.path)?;

    print_optical_listing(
        entries,
        args.long,
        args.all,
        Some(&mut |node| first_block(&mut view, node)),
    )
}
