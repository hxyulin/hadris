use anyhow::Result;

use crate::optical::{self, ExtractArgs};

use super::view_for;

/// Extract files from an ISO image. The root is merged into the output
/// directory; any other path lands at `<output>/<name>`.
pub fn extract(args: ExtractArgs) -> Result<()> {
    let view = view_for(args.locate.open(&args.input)?, args.source())?;
    let namespace = view.namespace();
    optical::extract(args, view, Some(namespace))
}
