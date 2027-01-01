//! What the host's sandbox stopped for memory, said in the result of the command it happened in: #3999.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};

/// The file the host's sandbox writes, where the kernel's own limit says nothing; unset elsewhere: #3999.
pub const NOTICE_ENV: &str = "DARKMUX_RUNTIME_MEMORY_NOTICE";

/// A result names at most this many stopped processes, the latest.
const SHOWN: usize = 5;

/// The sandbox writes its line before it stops a process, so this command's is there once the command ended.
pub fn added_to(result: String) -> String {
    static READ: AtomicUsize = AtomicUsize::new(0);
    match std::env::var_os(NOTICE_ENV) {
        Some(file) => added_from(Path::new(&file), &READ, result),
        None => result,
    }
}

fn added_from(file: &Path, read: &AtomicUsize, result: String) -> String {
    let said = std::fs::read_to_string(file).unwrap_or_default();
    let new: Vec<&str> = said.lines().skip(read.swap(said.lines().count(), Ordering::SeqCst)).collect();
    if new.is_empty() {
        return result;
    }
    let shown = new[new.len().saturating_sub(SHOWN)..].join("\n");
    format!("{result}\n--- memory limit ---\nThe sandbox stopped {} for going over its memory limit:\n{shown}", processes(new.len()))
}

fn processes(n: usize) -> String {
    if n == 1 { "a process".into() } else { format!("{n} processes") }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: #3999.
    #[test]
    fn a_stopped_process_is_said_once_in_the_result_it_happened_in() {
        let dir = tempfile::tempdir().unwrap();
        let (file, read) = (dir.path().join("limit"), AtomicUsize::new(0));
        let after = |result: &str| added_from(&file, &read, result.to_string());
        assert_eq!(after("exit: 0"), "exit: 0", "nothing stopped yet, and no file");
        std::fs::write(&file, "node was stopped while it held 4.1 GiB\n").unwrap();
        assert_eq!(
            after("exit: 137"),
            "exit: 137\n--- memory limit ---\nThe sandbox stopped a process for going over its memory limit:\nnode was stopped while it held 4.1 GiB"
        );
        assert_eq!(after("exit: 0"), "exit: 0", "the next command did not go over it");
        std::fs::write(&file, format!("node was stopped while it held 4.1 GiB\n{}", "x\n".repeat(7))).unwrap();
        let many = after("exit: 1");
        assert!(many.contains("stopped 7 processes") && many.ends_with(":\nx\nx\nx\nx\nx"), "{many}");
    }

    /// Why: #3999. A tail of the output hides the exit code, so the section is what tells the model.
    #[test]
    #[serial_test::serial(runtime_workspace_env)]
    fn the_bash_tool_says_what_the_sandbox_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("limit");
        std::env::set_var(NOTICE_ENV, &file);
        std::env::set_var(super::super::workspace::WORKSPACE_ENV, dir.path());
        let run = super::super::Tool::Bash.execute(&format!(r#"{{"command":"echo 'node was stopped' > {} | tail -1"}}"#, file.display())).unwrap();
        std::env::remove_var(NOTICE_ENV);
        std::env::remove_var(super::super::workspace::WORKSPACE_ENV);
        assert!(run.result.starts_with("exit: 0") && run.result.ends_with(":\nnode was stopped"), "{}", run.result);
        assert!(crate::failure_rate::classify_outcome("bash", &run.result).tool_worked());
    }
}
