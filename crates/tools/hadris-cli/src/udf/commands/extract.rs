use anyhow::Result;

use super::open;
use crate::optical::{self, ExtractArgs};

/// Extract files from a UDF image. The root is merged into the output
/// directory; any other path lands at `<output>/<name>`.
pub fn extract(args: ExtractArgs) -> Result<()> {
    let udf = open(&args.input, &args.locate)?;
    optical::extract(args, udf, None)
}
