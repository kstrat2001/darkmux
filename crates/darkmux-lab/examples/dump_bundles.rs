// Dumps the built-in bundler's output as JSON, to diff against the Python reference's. Why: #1236.
use darkmux_lab::lab::bundle::{build_bundles, source::FileSource};

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let worktree = args.next().expect("usage: dump_bundles <worktree> <diff>");
    let diff_path = args.next().expect("usage: dump_bundles <worktree> <diff>");
    let diff = std::fs::read_to_string(&diff_path)?;
    let set = build_bundles(&FileSource::Worktree(worktree.into()), &diff)?;
    println!("{}", serde_json::to_string_pretty(&set)?);
    Ok(())
}
