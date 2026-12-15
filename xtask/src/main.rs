//! tmplay's build automation, in the `cargo xtask` shape.
//!
//! `cargo xtask <task>` is an alias in `.cargo/config.toml`; the tasks replace
//! the shell scripts that used to live under `scripts/`.

mod ffmpeg;
mod release;
mod util;
mod workflows;

use anyhow::Result;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "xtask", about = "tmplay build automation")]
struct Cli {
    #[command(subcommand)]
    task: Task,
}

#[derive(Subcommand)]
enum Task {
    /// Build with the static FFmpeg for a target (default: the host).
    Static { target: Option<String> },
    /// Build and archive a release.
    Release {
        #[arg(long)]
        target: Option<String>,
        /// Build the pure-Rust backend (no FFmpeg prefix or FFmpeg licences).
        #[arg(long)]
        pure: bool,
        /// The tag; the workspace version or a pre-release of it.
        tag: Option<String>,
    },
    /// The pinned static FFmpeg prefix.
    Ffmpeg {
        #[command(subcommand)]
        command: Ffmpeg,
    },
    /// Lint the workflow files with actionlint.
    Workflows,
    /// Report what building the static FFmpeg prefix needs on this host.
    Doctor,
}

#[derive(Subcommand)]
enum Ffmpeg {
    /// Print the release tag and asset for a target.
    Resolve { target: Option<String> },
    /// Print where a target's prefix lives.
    Prefix { target: Option<String> },
    /// Build the prefix from the pinned source.
    Build { target: Option<String> },
    /// Pack a built prefix into the release asset.
    Pack { target: Option<String> },
    /// Publish a packed prefix as a prerelease.
    Publish { target: Option<String> },
    /// Install the published prefix for a target.
    Fetch { target: Option<String> },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    // Tasks are invoked from the workspace root by `just` and CI, but a shell
    // left in a crate directory should work the same way.
    std::env::set_current_dir(util::root())?;
    match cli.task {
        Task::Static { target } => ffmpeg::static_build(target.as_deref()),
        Task::Release { target, pure, tag } => release::run(target, tag, pure),
        Task::Ffmpeg { command } => match command {
            Ffmpeg::Resolve { target } => ffmpeg::resolve(target.as_deref()),
            Ffmpeg::Prefix { target } => ffmpeg::prefix(target.as_deref()),
            Ffmpeg::Build { target } => ffmpeg::build(target.as_deref()),
            Ffmpeg::Pack { target } => ffmpeg::pack(target.as_deref()),
            Ffmpeg::Publish { target } => ffmpeg::publish(target.as_deref()),
            Ffmpeg::Fetch { target } => ffmpeg::fetch(target.as_deref()),
        },
        Task::Workflows => workflows::run(),
        Task::Doctor => ffmpeg::doctor(),
    }
}
