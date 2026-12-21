//! Process helpers that are not about any one engine: #316.

use std::process::Command;

/// Pins a child's cwd to `/`, so it survives a deleted worktree cwd: #1863. Named, with
/// `pin_cwd_conformance` asserting every spawn calls it: #2534.
pub fn pin_cwd(cmd: &mut Command) {
    cmd.current_dir("/");
}
