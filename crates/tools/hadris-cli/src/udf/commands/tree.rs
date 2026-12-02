use anyhow::Result;

use super::open;
use crate::optical::TreeArgs;
use crate::vfs::{TreeStyle, print_tree};

/// Display directory tree
pub fn tree(args: TreeArgs) -> Result<()> {
    let mut udf = open(&args.input, &args.locate)?;
    print_tree(&mut udf, &args.path, args.depth, TreeStyle::Udf)
}
