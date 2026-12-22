//! The reference `--bundler` plugin, for Rust. A standalone project with no darkmux dependency, on purpose:
//! it proves the public contract is enough for a third-party author. Why: #1319.

mod bundler;
mod contract;
mod diff;
mod facts;
mod scan;

use anyhow::{Context, Result};
use clap::Parser;
use std::path::PathBuf;

/// `<cmd> --worktree <dir> --diff <file>` — the frozen `--bundler`
/// contract's exact argv shape (`worktree` omitted entirely by the
/// caller when there's no checkout to hand over).
#[derive(Parser)]
#[command(name = "darkmux-bundler-rust", version, about)]
struct Args {
    /// Local checkout to read full file contents from, for more reliable
    /// function-boundary resolution. Absent when the caller has no
    /// checkout (darkmux's own self-review workflow never passes this) —
    /// the diff-only path still produces bundles, just from the diff's
    /// own context lines rather than the whole file.
    #[arg(long)]
    worktree: Option<PathBuf>,

    /// The diff file to bundle (unified format, as produced by `git diff`
    /// / `gh pr diff`).
    #[arg(long)]
    diff: PathBuf,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let diff_text = std::fs::read_to_string(&args.diff)
        .with_context(|| format!("reading diff file {}", args.diff.display()))?;

    let set = bundler::build_bundles(args.worktree.as_deref(), &diff_text)?;

    if set.bundles.is_empty() {
        eprintln!(
            "darkmux-bundler-rust: no .rs files with reviewable hunks in this diff — nothing \
             to bundle. (If this diff touches non-Rust files, the built-in bundler or another \
             --bundler plugin may be the right tool for it; this plugin only handles .rs.)"
        );
        std::process::exit(1);
    }

    println!("{}", serde_json::to_string(&set)?);
    Ok(())
}
