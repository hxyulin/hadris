use clap::Parser;
use std::path::PathBuf;

use crate::common::{Locate, RevisionArg, Target};
use crate::iso::IsoFlags;
use crate::optical::{self, CatArgs, ExtractArgs, LsArgs, TreeArgs};

#[derive(Debug, Clone, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    pub cmd: Command,
}

#[derive(Debug, Clone, clap::Subcommand)]
#[command(mut_subcommands(|command| optical::read_help(command, "Path to UDF image", None)))]
pub enum Command {
    /// Display information about a UDF image
    Info(InfoArgs),
    /// List directory contents
    #[command(alias = "list")]
    Ls(LsArgs),
    /// Display directory tree
    Tree(TreeArgs),
    /// Print file contents to stdout
    Cat(CatArgs),
    /// Extract files from a UDF image
    Extract(ExtractArgs),
    /// Create a new UDF image
    Create(CreateArgs),
    /// Verify UDF image structural integrity
    #[command(alias = "check")]
    Verify(VerifyArgs),
    /// Create an ISO 9660 and UDF bridge image
    Bridge(BridgeArgs),
    /// Compare the ISO 9660 and UDF trees of a bridge image
    Compare(CompareArgs),
}

/// Display information about a UDF image
#[derive(Debug, Clone, Parser)]
pub struct InfoArgs {
    /// Path to UDF image
    pub input: PathBuf,
    #[command(flatten)]
    pub locate: Locate,
    /// Show detailed information
    #[arg(short, long)]
    pub verbose: bool,
    /// Probe a whole optical disc for remaining recording space on Linux
    #[arg(long, conflicts_with_all = ["offset", "partition"])]
    pub recording_space: bool,
}

/// Create a new UDF image
#[derive(Debug, Clone, Parser)]
pub struct CreateArgs {
    /// Directory containing files to include
    pub source: PathBuf,
    #[command(flatten)]
    pub target: Target,
    /// Volume name
    #[arg(short = 'V', long, default_value = "UDF_VOLUME")]
    pub volume_name: String,
    /// Writable UDF revision (1.02, 1.50, 2.00, or 2.01)
    #[arg(short, long, default_value = "1.02")]
    pub revision: RevisionArg,
    /// Verbose output
    #[arg(short, long)]
    pub verbose: bool,
    /// Dry run: estimate size without creating the image
    #[arg(long)]
    pub dry_run: bool,
}

/// Verify UDF image structural integrity
#[derive(Debug, Clone, Parser)]
pub struct VerifyArgs {
    /// Path to UDF image
    pub input: PathBuf,
    #[command(flatten)]
    pub locate: Locate,
    /// Print every path as it is checked
    #[arg(short, long)]
    pub verbose: bool,
}

/// Create an ISO 9660 and UDF bridge image
#[derive(Debug, Clone, Parser)]
pub struct BridgeArgs {
    /// Directory containing files to include
    pub source: PathBuf,
    #[command(flatten)]
    pub target: Target,
    /// ISO 9660 options; the volume name names both volumes
    #[command(flatten)]
    pub iso: IsoFlags,
    /// Writable UDF revision (1.02, 1.50, 2.00, or 2.01)
    #[arg(short, long, default_value = "1.02")]
    pub revision: RevisionArg,
    /// Verbose output
    #[arg(short, long)]
    pub verbose: bool,
    /// Dry run: estimate size without creating the image
    #[arg(long)]
    pub dry_run: bool,
}

/// Compare the ISO 9660 and UDF trees of a bridge image
#[derive(Debug, Clone, Parser)]
pub struct CompareArgs {
    /// Path to the bridge image
    pub input: PathBuf,
}
