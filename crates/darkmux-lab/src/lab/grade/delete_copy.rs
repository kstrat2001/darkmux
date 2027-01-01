//! Deletes a copy the result's tests ran in, by `rm`: `std::fs::remove_dir_all` overflows its stack in a very deep
//! folder. What a test locked stays. Why: #3774.

use anyhow::{bail, Result};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(60);

pub(super) fn delete_copy(at: &Path) -> Result<()> {
    let rm = if Path::new("/bin/rm").exists() { "/bin/rm" } else { "rm" };
    deleted_by(Command::new(rm), at, LIMIT)
}

fn deleted_by(mut rm: Command, at: &Path, limit: Duration) -> Result<()> {
    if is_gone(at) {
        return Ok(());
    }
    let why = match ended_within(rm.arg("-rf").arg("--").arg(at), limit) {
        Ok(true) => String::new(),
        Ok(false) => ": `rm` did not end in time".to_string(),
        Err(e) => format!(": `rm` could not start: {e}"),
    };
    if is_gone(at) {
        return Ok(());
    }
    bail!("{} cannot be deleted{why}", at.display())
}

/// `false` when it was killed at `limit`.
fn ended_within(rm: &mut Command, limit: Duration) -> std::io::Result<bool> {
    let mut child = rm.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    let until = Instant::now() + limit;
    while child.try_wait()?.is_none() {
        if Instant::now() >= until {
            let _ = child.kill();
            let _ = child.wait();
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(true)
}

fn is_gone(at: &Path) -> bool {
    std::fs::symlink_metadata(at).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_rm_that_does_not_end_is_stopped_at_the_limit_and_the_folder_is_named() {
        let tmp = tempfile::tempdir().unwrap();
        let mut slow = Command::new("sh");
        slow.args(["-c", "exec sleep 30"]);
        let start = Instant::now();
        let e = deleted_by(slow, tmp.path(), Duration::from_millis(200)).unwrap_err().to_string();
        assert!(start.elapsed() < Duration::from_secs(20), "{:?}", start.elapsed());
        assert_eq!(e, format!("{} cannot be deleted: `rm` did not end in time", tmp.path().display()));
    }

    #[test]
    fn an_rm_that_cannot_start_is_not_called_slow() {
        let tmp = tempfile::tempdir().unwrap();
        let e = deleted_by(Command::new(tmp.path().join("no-rm")), tmp.path(), LIMIT).unwrap_err().to_string();
        assert!(e.contains("cannot be deleted: `rm` could not start: ") && !e.contains("in time"), "{e}");
    }

    #[test]
    fn a_very_deep_folder_is_deleted_and_a_link_is_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let (at, outside) = (tmp.path().join("deep"), tmp.path().join("outside"));
        std::fs::create_dir(&at).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("kept"), "").unwrap();
        std::os::unix::fs::symlink(&outside, at.join("link")).unwrap();
        let dig = format!("for i in $(seq 20); do mkdir -p {0} && cd -P {0} || exit 1; done", "dddddddd/".repeat(80));
        assert!(Command::new("sh").arg("-c").arg(dig).current_dir(&at).status().unwrap().success());
        delete_copy(&at).unwrap();
        assert!(is_gone(&at) && outside.join("kept").exists());
        delete_copy(&at).expect("one that is not there is deleted already");
    }
}
