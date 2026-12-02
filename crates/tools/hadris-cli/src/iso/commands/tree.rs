use anyhow::Result;

use super::view_for;
use crate::optical::TreeArgs;
use crate::vfs::{TreeStyle, print_tree};

/// Display directory tree
pub fn tree(args: TreeArgs) -> Result<()> {
    let mut view = view_for(args.locate.open(&args.input)?, &args.path)?;
    print_tree(&mut view, &args.path, args.depth, TreeStyle::Iso)
}
