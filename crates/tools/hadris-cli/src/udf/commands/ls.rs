use anyhow::Result;

use super::{entries, open};
use crate::optical::LsArgs;
use crate::vfs::print_optical_listing;

/// List directory contents
pub fn ls(args: LsArgs) -> Result<()> {
    let mut udf = open(&args.input, &args.locate)?;
    print_optical_listing(entries(&mut udf, &args.path)?, args.long, args.all, None)
}
