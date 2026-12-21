//! Routed before clap or any setting is read: a helper's output is a contract its caller parses, and in
//! a sandbox the home directory is the sandbox's own, so a config warning would be wrong. Why: #3112.

use std::ffi::OsString;
use std::process::{ExitCode, Termination};

type Entry = fn() -> ExitCode;

const HELPERS: &[(&str, Entry)] = &[
    ("runtime", runtime),
    (darkmux_sandbox::landlock::HELPER_ARG, landlock),
];

fn runtime() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(2).collect();
    darkmux_runtime::main_with(&args)
}

fn landlock() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(2).collect();
    darkmux_sandbox::landlock::helper(&args)
}

fn helper(argv: &[OsString]) -> Option<&'static (&'static str, Entry)> {
    let first = argv.get(1)?;
    HELPERS.iter().find(|(name, _)| first == name)
}

pub(crate) fn hand_over() -> Option<ExitCode> {
    // Git's askpass for one client git route push or fetch: the variable darkmux set on that child tells the mode. Why: #3681.
    if std::env::var_os(darkmux_serve::client_git_route::ASKPASS_ENV).as_deref() == Some(std::ffi::OsStr::new("1")) {
        return Some(darkmux_serve::client_git_route::askpass_main());
    }
    let argv: Vec<OsString> = std::env::args_os().collect();
    helper(&argv).map(|(_, entry)| entry())
}

pub(crate) enum Exit {
    Helper(ExitCode),
    Darkmux(anyhow::Result<()>),
}

impl Termination for Exit {
    fn report(self) -> ExitCode {
        match self {
            Exit::Helper(code) => code,
            Exit::Darkmux(Ok(())) => ExitCode::SUCCESS,
            Exit::Darkmux(Err(e)) => {
                eprintln!("{}", error_report(&e));
                ExitCode::FAILURE
            }
        }
    }
}

/// An error chain can quote what another system sent, so its escapes print as text. Why: #3641.
pub(crate) fn error_report(e: &anyhow::Error) -> String {
    format!("Error: {}", darkmux_types::user_files::escape_text_keeping_lines(&format!("{e:?}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn routes_to_runtime(args: &[&str]) -> bool {
        helper(&argv(args)).is_some_and(|(name, _)| *name == "runtime")
    }

    #[test]
    fn only_a_helpers_name_as_the_first_argument_routes_to_it() {
        assert!(routes_to_runtime(&["darkmux", "runtime"]));
        assert!(routes_to_runtime(&["/opt/homebrew/bin/darkmux", "runtime", "run", "--model", "m"]));
        let landlock = helper(&argv(&["darkmux", "__darkmux-landlock", "/d", "sh"]));
        assert!(landlock.is_some_and(|(name, _)| *name == darkmux_sandbox::landlock::HELPER_ARG));
        for ordinary in [
            &["darkmux"][..],
            &["darkmux", "run", "list"],
            &["darkmux", "--verbose", "runtime"],
            &["darkmux", "runtimes"],
            &["darkmux", "dispatch", "runtime"],
        ] {
            assert!(helper(&argv(ordinary)).is_none(), "{ordinary:?} is an ordinary command line");
        }
    }

    #[test]
    fn helper_names_are_unique_and_none_is_a_darkmux_command() {
        use clap::CommandFactory;
        let names: Vec<&str> = HELPERS.iter().map(|(n, _)| *n).collect();
        let mut unique = names.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), names.len(), "{names:?}");
        let cli = crate::cli::Cli::command();
        for name in names {
            assert!(cli.find_subcommand(name).is_none(), "`{name}` would hide the darkmux command of that name");
        }
    }

    #[test]
    fn a_hostile_error_is_reported_inert_and_a_plain_one_as_std_reports_it() {
        let e = anyhow::anyhow!("body: \x1b]0;owned\x07\x1b[2J\x1b]52;c;aGk=\x07\u{9b}2J\u{202e}")
            .context("the endpoint refused");
        let line = error_report(&e);
        assert!(!line.chars().any(|c| (c.is_control() && c != '\n') || c == '\u{202e}'), "{line:?}");
        let plain = anyhow::anyhow!("café 日本語 🇺🇸\n\tdetail").context("outer");
        assert_eq!(error_report(&plain), format!("Error: {plain:?}"));
    }
}
