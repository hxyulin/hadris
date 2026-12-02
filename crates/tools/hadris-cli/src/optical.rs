//! Arguments and extraction output shared by the ISO and UDF commands.

use std::path::PathBuf;

use anyhow::{Context, Result};
use hadris_fs::sync::FileSystem;
use hadris_iso::Namespace;

use crate::common::Locate;
use crate::vfs::{Extraction, NamePolicy};

#[derive(Debug, Clone, clap::Parser)]
pub struct LsArgs {
    pub input: PathBuf,
    #[command(flatten)]
    pub locate: Locate,
    /// Directory path within the image (default: root)
    #[arg(default_value = "/")]
    pub path: String,
    /// Use long listing format
    #[arg(short, long)]
    pub long: bool,
    /// Show all entries including . and ..
    #[arg(short, long)]
    pub all: bool,
}

#[derive(Debug, Clone, clap::Parser)]
pub struct TreeArgs {
    pub input: PathBuf,
    #[command(flatten)]
    pub locate: Locate,
    /// Starting directory path within the image
    #[arg(default_value = "/")]
    pub path: String,
    /// Maximum depth to display
    #[arg(short, long)]
    pub depth: Option<usize>,
}

#[derive(Debug, Clone, clap::Parser)]
pub struct CatArgs {
    pub input: PathBuf,
    #[command(flatten)]
    pub locate: Locate,
    /// Path within the image
    pub path: String,
}

#[derive(Debug, Clone, clap::Parser)]
pub struct ExtractArgs {
    pub input: PathBuf,
    #[command(flatten)]
    pub locate: Locate,
    /// Output directory for extracted files
    #[arg(short, long, default_value = ".")]
    pub output: PathBuf,
    /// Path within the image to extract (default: extract all); a path
    /// other than the root is written to `<output>/<name>`
    #[arg(short, long)]
    pub path: Option<String>,
    /// Verbose output
    #[arg(short, long)]
    pub verbose: bool,
}

impl ExtractArgs {
    pub fn source(&self) -> &str {
        self.path.as_deref().unwrap_or("/")
    }
}

pub fn read_help(
    command: clap::Command,
    input: &'static str,
    path: Option<&'static str>,
) -> clap::Command {
    if !matches!(command.get_name(), "ls" | "tree" | "cat" | "extract") {
        return command;
    }
    command.mut_args(|arg| match (arg.get_id().as_str(), path) {
        ("input", _) => arg.help(input),
        ("path", Some(help)) => arg.help(help),
        _ => arg,
    })
}

pub fn extract<F: FileSystem + Send + 'static>(
    args: ExtractArgs,
    mut fs: F,
    namespace: Option<Namespace>,
) -> Result<()> {
    let from = args.source();
    let plan = Extraction::plan(&mut fs, from, &args.output, NamePolicy::Lossy)
        .with_context(|| format!("Not found: {from}"))?;
    let destination = plan.destination.display();
    if args.verbose {
        match namespace {
            Some(namespace) => {
                println!("Extracting {from} from the {namespace:?} tree to {destination}")
            }
            None => println!("Extracting {from} to {destination}"),
        }
    }
    plan.run(fs)
        .with_context(|| format!("Failed to extract {from}"))?;
    println!("Extracted {from} to {destination}");
    Ok(())
}
