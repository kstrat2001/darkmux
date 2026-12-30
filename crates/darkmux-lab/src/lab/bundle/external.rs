//! The `--bundler <cmd>` escape hatch: any executable that emits a [`super::BundleSet`] on stdout. Why: #1236.

use super::{Bundle, BundleSet, BundleSkipReport};
use anyhow::{anyhow, Context, Result};
use std::path::Path;
use std::process::Command;

/// What the `darkmux-bundler-rust` plugin prints to stderr for a diff with no `.rs` hunks. Why: #2119.
pub const PLUGIN_DECLINE_MARKER: &str = "nothing to bundle";

/// A decline makes the caller fall back to the built-in bundler; any other error propagates. Why: #2119.
pub fn is_plugin_decline(err: &anyhow::Error) -> bool {
    err.to_string().contains(PLUGIN_DECLINE_MARKER)
}

/// `worktree` is `None` for a source with no local checkout. Why: #1236.
pub fn external_bundles(cmd: &str, worktree: Option<&Path>, diff_path: &Path) -> Result<BundleSet> {
    let mut c = Command::new(cmd);
    if let Some(wt) = worktree {
        c.args(["--worktree", &wt.display().to_string()]);
        darkmux_types::host_git::work_in(&mut c, wt).with_context(|| format!("running external bundler `{cmd}`"))?;
    }
    c.args(["--diff", &diff_path.display().to_string()]);
    let output = c
        .output()
        .with_context(|| format!("running `{cmd} --worktree <dir> --diff {}`", diff_path.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!(
            "external bundler `{cmd}` exited with {}: {}",
            output.status,
            stderr.trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_bundle_set(&stdout).with_context(|| format!("parsing output of external bundler `{cmd}`"))
}

/// An empty bundle set is an error: a bundler that silently produced nothing must surface. Why: #1236.
fn parse_bundle_set(text: &str) -> Result<BundleSet> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(anyhow!("external bundler produced no output"));
    }
    let value: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|e| anyhow!("external bundler output is not valid JSON: {e}"))?;
    let bundles_value = value
        .get("bundles")
        .ok_or_else(|| anyhow!("external bundler output is missing the top-level `bundles` field"))?;
    let arr = bundles_value
        .as_array()
        .ok_or_else(|| anyhow!("`bundles` must be a JSON array"))?;
    if arr.is_empty() {
        return Err(anyhow!("external bundler produced an empty bundle set (0 bundles)"));
    }
    let mut bundles = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let bundle: Bundle = serde_json::from_value(item.clone())
            .map_err(|e| anyhow!("bundles[{i}] is missing a required field or has the wrong shape: {e}"))?;
        if bundle.id.trim().is_empty() {
            return Err(anyhow!("bundles[{i}] has an empty `id`"));
        }
        if bundle.fact_family.trim().is_empty() {
            return Err(anyhow!("bundles[{i}] (id={}) has an empty `fact_family`", bundle.id));
        }
        if bundle.code.is_empty() {
            return Err(anyhow!("bundles[{i}] (id={}) has an empty `code` array", bundle.id));
        }
        bundles.push(bundle);
    }
    // Empty, never fabricated: a plugin does not report per-file declines. Why: #1605.
    Ok(BundleSet { bundles, skip: BundleSkipReport::default() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    #[cfg(unix)]
    fn write_stub_script(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        let mut f = std::fs::File::create(&path).unwrap();
        writeln!(f, "#!/bin/sh").unwrap();
        f.write_all(body.as_bytes()).unwrap();
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
        path
    }

    #[cfg(unix)]
    #[test]
    fn valid_stub_output_parses() {
        let dir = TempDir::new().unwrap();
        let script = write_stub_script(
            dir.path(),
            "good-bundler.sh",
            r#"cat <<'EOF'
{"bundles":[{"id":"foo@src/a.ts","code":[{"path":"src/a.ts","start":1,"end":3}],"facts":["whole function: 1 references to `x`"],"fact_family":"param-flow"}]}
EOF
"#,
        );
        let diff_path = dir.path().join("d.diff");
        std::fs::write(&diff_path, "").unwrap();
        let set = external_bundles(script.to_str().unwrap(), Some(dir.path()), &diff_path).unwrap();
        assert_eq!(set.bundles.len(), 1);
        assert_eq!(set.bundles[0].id, "foo@src/a.ts");
    }

    /// Why: #3457.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn a_bundler_reads_the_worktree_it_is_given_not_the_callers_repository() {
        darkmux_types::run_in_own_process!();
        use darkmux_types::host_git::fixture::{enter_a_hook_of, repository_at};
        let dir = TempDir::new().unwrap();
        let (user, worktree) = (dir.path().join("user"), dir.path().join("worktree"));
        repository_at(&user);
        repository_at(&worktree);
        let script = write_stub_script(
            dir.path(),
            "git-bundler.sh",
            r#"printf '{"bundles":[{"id":"%s","code":[{"path":"a.txt","start":1,"end":1}],"facts":[],"fact_family":"f"}]}' "$(git -C "$2" rev-parse --absolute-git-dir)"
"#,
        );
        enter_a_hook_of(&user);
        let set = external_bundles(script.to_str().unwrap(), Some(&worktree), &dir.path().join("d.diff")).unwrap();
        assert_eq!(set.bundles[0].id, worktree.canonicalize().unwrap().join(".git").to_str().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn invalid_json_errors_loudly() {
        let dir = TempDir::new().unwrap();
        let script = write_stub_script(dir.path(), "bad-bundler.sh", "echo 'not json at all'\n");
        let diff_path = dir.path().join("d.diff");
        std::fs::write(&diff_path, "").unwrap();
        let err = external_bundles(script.to_str().unwrap(), Some(dir.path()), &diff_path).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not valid JSON"), "unexpected error message: {msg}");
    }

    #[cfg(unix)]
    #[test]
    fn empty_bundle_array_errors_loudly() {
        let dir = TempDir::new().unwrap();
        let script = write_stub_script(dir.path(), "empty-bundler.sh", r#"echo '{"bundles":[]}'"#);
        let diff_path = dir.path().join("d.diff");
        std::fs::write(&diff_path, "").unwrap();
        let err = external_bundles(script.to_str().unwrap(), Some(dir.path()), &diff_path).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("empty bundle set"), "unexpected error message: {msg}");
    }

    #[cfg(unix)]
    #[test]
    fn missing_required_field_errors_loudly() {
        let dir = TempDir::new().unwrap();
        let script = write_stub_script(
            dir.path(),
            "missing-field-bundler.sh",
            r#"echo '{"bundles":[{"id":"foo@a.ts","facts":[],"fact_family":"param-flow"}]}'"#,
        );
        let diff_path = dir.path().join("d.diff");
        std::fs::write(&diff_path, "").unwrap();
        let err = external_bundles(script.to_str().unwrap(), Some(dir.path()), &diff_path).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("missing a required field") || msg.contains("wrong shape"),
            "unexpected error message: {msg}"
        );
    }

    // Why: #2119.
    #[cfg(unix)]
    #[test]
    fn a_decline_phrased_like_the_reference_rust_plugin_is_recognized() {
        let dir = TempDir::new().unwrap();
        let script = write_stub_script(
            dir.path(),
            "declining-bundler.sh",
            "echo 'darkmux-bundler-rust: no .rs files with reviewable hunks in this diff — \
             nothing to bundle.' >&2\nexit 1\n",
        );
        let diff_path = dir.path().join("d.diff");
        std::fs::write(&diff_path, "").unwrap();
        let err = external_bundles(script.to_str().unwrap(), Some(dir.path()), &diff_path).unwrap_err();
        assert!(is_plugin_decline(&err), "expected a decline, got: {err:#}");
    }

    #[cfg(unix)]
    #[test]
    fn a_genuine_plugin_failure_is_not_read_as_a_decline() {
        let dir = TempDir::new().unwrap();
        let script = write_stub_script(
            dir.path(),
            "crashing-bundler.sh",
            "echo 'darkmux-bundler-rust: panicked reading diff file' >&2\nexit 1\n",
        );
        let diff_path = dir.path().join("d.diff");
        std::fs::write(&diff_path, "").unwrap();
        let err = external_bundles(script.to_str().unwrap(), Some(dir.path()), &diff_path).unwrap_err();
        assert!(!is_plugin_decline(&err), "expected NOT a decline, got: {err:#}");
    }
}
