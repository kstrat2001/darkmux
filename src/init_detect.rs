//! `darkmux init`'s engine detection and `--add-engine`. darkmux recommends no engine.
//! An add writes only after the operator confirms on a terminal. Why: #3569.

use anyhow::{anyhow, Result};
use darkmux_profiles::engine::add::{self, AddRequest, Planned};
use darkmux_profiles::engine::detect::{Detected, DetectedEngine, DetectedKind, DetectedState};
use std::io::IsTerminal;
use std::path::Path;

/// LM Studio parses here and is then refused by the add, naming why.
pub fn parse_engine(word: &str) -> Result<DetectedKind> {
    serde_json::from_value(serde_json::Value::from(word.trim().to_ascii_lowercase()))
        .ok()
        .filter(|k| *k != DetectedKind::Url)
        .ok_or_else(|| anyhow!("--add-engine: `{word}` is not an engine darkmux adds; it adds `tensorfold` or `flint`"))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AddOutcome {
    Added(Planned),
    NotWritten {
        planned: Planned,
        why: &'static str,
    },
    Refused(String),
}

pub fn detected_lines(d: &Detected) -> Vec<String> {
    if d.detected.is_empty() {
        return vec!["engines darkmux starts servers for: none installed (it looks for Tensorfold and rec's Flint).".to_string()];
    }
    let head = if d.usable {
        "engines darkmux starts servers for:"
    } else {
        "engines darkmux starts servers for: none of these is usable."
    };
    std::iter::once(head.to_string())
        .chain(d.detected.iter().map(engine_line))
        .map(|line| shown(&line))
        .collect()
}

fn engine_line(e: &DetectedEngine) -> String {
    let count = match e.models.len() {
        1 => format!("`{}`", e.models[0].id),
        n => format!("{n} models"),
    };
    match e.state {
        DetectedState::Usable if e.can_add => {
            format!(
                "  {}: usable ({count}), not configured; {} adds it after you confirm",
                e.named(),
                e.add_command()
            )
        }
        DetectedState::Usable => format!("  {}: usable ({count}){}", e.named(), configured_as(e)),
        DetectedState::Unusable => format!(
            "  {}: not usable: {}",
            e.named(),
            e.reason.as_deref().unwrap_or_default()
        ),
        DetectedState::Unknown => format!(
            "  {}: unknown: {}",
            e.named(),
            e.reason.as_deref().unwrap_or_default()
        ),
    }
}

fn configured_as(e: &DetectedEngine) -> String {
    if e.endpoints.is_empty() {
        String::new()
    } else {
        format!(
            ", endpoint {}",
            e.endpoints
                .iter()
                .map(|x| format!("`{x}`"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

pub fn add_line(outcome: &AddOutcome, path: &Path) -> String {
    shown(&add_line_text(outcome, path))
}

/// A control or invisible character an engine supplied is escaped, never acted on.
fn shown(text: &str) -> String {
    darkmux_types::user_files::escape_text(text)
}

/// A direction mark or joiner in a model name would make what is approved differ from what is written. Why: #3569.
fn add_question(summary: &str, path: &Path) -> String {
    darkmux_types::user_files::escape_text_strict(&format!("darkmux init: add {summary} to {}?", path.display()))
}

fn add_line_text(outcome: &AddOutcome, path: &Path) -> String {
    match outcome {
        AddOutcome::Added(p) => format!("add engine: added {} to {}", p.summary(), path.display()),
        AddOutcome::NotWritten { planned, why } => {
            format!(
                "add engine: would add {} to {}; nothing written ({why})",
                planned.summary(),
                path.display()
            )
        }
        AddOutcome::Refused(why) => format!("add engine: not added. {why}"),
    }
}

/// Asks the operator to confirm an add. A trait so tests decide.
pub trait Confirm {
    /// `Some(true)` confirmed, `Some(false)` declined, `None` nobody to ask.
    fn confirm(&mut self, question: &str) -> Option<bool>;
}

pub struct TerminalConfirm;

/// Why: #3962.
pub fn on_a_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// Bytes that are not text are an answer, not a missing terminal. Why: #3962.
pub fn read_answer(input: &mut dyn std::io::BufRead) -> Option<String> {
    let mut line = Vec::new();
    input.read_until(b'\n', &mut line).ok()?;
    Some(String::from_utf8_lossy(&line).into_owned())
}

impl Confirm for TerminalConfirm {
    fn confirm(&mut self, question: &str) -> Option<bool> {
        ask_yes_no(
            on_a_terminal(),
            question,
            &mut std::io::stdin().lock(),
            &mut std::io::stderr(),
        )
    }
}

pub fn ask_yes_no(
    interactive: bool,
    question: &str,
    input: &mut dyn std::io::BufRead,
    out: &mut dyn std::io::Write,
) -> Option<bool> {
    if !interactive {
        return None;
    }
    let _ = write!(out, "{question} [y/N] ");
    let _ = out.flush();
    Some(matches!(
        read_answer(input)?.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

pub fn add_engine(
    req: &AddRequest,
    found: &Detected,
    path: &Path,
    text: &str,
    dry_run: bool,
    confirm: &mut dyn Confirm,
) -> AddOutcome {
    let port_free = darkmux_platform::tcp_port_free;
    let planned = match add::plan(text, path, &found.detected, req, &port_free) {
        Ok(p) => p,
        Err(r) => return AddOutcome::Refused(r.to_string()),
    };
    if dry_run {
        return AddOutcome::NotWritten {
            planned,
            why: "a dry run",
        };
    }
    let question = add_question(&planned.summary(), path);
    match confirm.confirm(&question) {
        None => AddOutcome::NotWritten {
            planned,
            why: "no terminal to confirm on; run it on one",
        },
        Some(false) => AddOutcome::NotWritten {
            planned,
            why: "not confirmed",
        },
        Some(true) => match add::write(path, text, &planned) {
            Ok(()) => AddOutcome::Added(planned),
            Err(r) => AddOutcome::Refused(r.to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use darkmux_profiles::engine::detect::{judge_flint, FlintFacts};
    use darkmux_profiles::engine::flint::Pulled;

    fn flint(endpoints: Vec<String>) -> DetectedEngine {
        let pulled = vec![Pulled {
            revision: "flint-int4".into(),
            max_context: Some(262_144),
        }];
        judge_flint(
            FlintFacts {
                version: Ok("0.1.0".into()),
                runtime: Ok(()),
                pulled: Ok(pulled),
            },
            endpoints,
        )
    }

    struct Says(Option<bool>, Vec<String>);

    impl Confirm for Says {
        fn confirm(&mut self, question: &str) -> Option<bool> {
            self.1.push(question.to_string());
            self.0
        }
    }

    const REGISTRY: &str = "{\n  \"profiles\": {\n    \"worker\": { \"models\": [ { \"id\": \"qwen\", \"n_ctx\": 8192 } ] }\n  }\n}\n";

    #[test]
    fn add_engine_takes_the_engine_words() {
        assert_eq!(parse_engine("flint").unwrap(), DetectedKind::Flint);
        assert_eq!(
            parse_engine(" Tensorfold ").unwrap(),
            DetectedKind::Tensorfold
        );
        assert_eq!(
            parse_engine("lmstudio").unwrap(),
            DetectedKind::Lmstudio,
            "refused later, naming why"
        );
        for bad in ["url", "rec", ""] {
            assert!(
                parse_engine(bad)
                    .unwrap_err()
                    .to_string()
                    .contains("`tensorfold` or `flint`"),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_report_says_when_nothing_is_usable_and_how_to_add_one() {
        assert!(detected_lines(&Detected::of(Vec::new()))[0].contains("none installed"));
        let unusable = judge_flint(
            FlintFacts {
                version: Ok("0.2.0".into()),
                runtime: Ok(()),
                pulled: Ok(Vec::new()),
            },
            Vec::new(),
        );
        let lines = detected_lines(&Detected::of(vec![unusable]));
        assert_eq!(
            lines[0],
            "engines darkmux starts servers for: none of these is usable."
        );
        assert!(
            lines[1].contains("rec's Flint 0.2.0: not usable: rec 0.2.0 is installed"),
            "{lines:?}"
        );
        let lines = detected_lines(&Detected::of(vec![flint(Vec::new())]));
        assert_eq!(lines[0], "engines darkmux starts servers for:");
        assert!(lines[1].contains("rec's Flint 0.1.0: usable (`flint-int4`), not configured; `darkmux init --add-engine flint`"), "{lines:?}");
        let lines = detected_lines(&Detected::of(vec![flint(vec!["fl".into()])]));
        assert!(
            lines[1].ends_with("usable (`flint-int4`), endpoint `fl`"),
            "{lines:?}"
        );
    }

    #[test]
    fn the_add_writes_only_after_a_yes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("profiles.json");
        std::fs::write(&path, REGISTRY).unwrap();
        let found = Detected::of(vec![flint(Vec::new())]);
        let req = AddRequest {
            engine: DetectedKind::Flint,
            model: None,
            n_ctx: None,
        };
        for (answer, dry_run, why) in [
            (None, false, "no terminal"),
            (Some(false), false, "not confirmed"),
            (Some(true), true, "a dry run"),
        ] {
            let mut says = Says(answer, Vec::new());
            match add_engine(&req, &found, &path, REGISTRY, dry_run, &mut says) {
                AddOutcome::NotWritten { why: w, .. } => assert!(w.contains(why), "{w}"),
                other => panic!("{why}: {other:?}"),
            }
            assert_eq!(
                std::fs::read_to_string(&path).unwrap(),
                REGISTRY,
                "{why}: untouched"
            );
            assert_eq!(says.1.is_empty(), dry_run, "a dry run asks nobody");
        }
        let mut yes = Says(Some(true), Vec::new());
        let added = add_engine(&req, &found, &path, REGISTRY, false, &mut yes);
        assert!(
            yes.1[0].contains("add endpoint `flint`") && yes.1[0].ends_with("profiles.json?"),
            "{:?}",
            yes.1
        );
        let AddOutcome::Added(planned) = added else {
            panic!("{added:?}")
        };
        assert_eq!(std::fs::read_to_string(&path).unwrap(), planned.text);
        assert!(add_line(&AddOutcome::Added(planned), &path)
            .starts_with("add engine: added endpoint `flint`"));
    }

    #[test]
    fn a_refused_add_says_why_and_writes_nothing() {
        let found = Detected::of(vec![flint(vec!["fl".into()])]);
        let req = AddRequest {
            engine: DetectedKind::Flint,
            model: None,
            n_ctx: None,
        };
        let mut says = Says(Some(true), Vec::new());
        // The registry being edited, not detection, says it is configured.
        let declares = REGISTRY.replace(
            "\n  }\n}\n",
            "\n  },\n  \"endpoints\": { \"fl\": { \"managed\": \"flint\", \"port\": 8092 } }\n}\n",
        );
        let out = add_engine(
            &req,
            &found,
            Path::new("/nowhere/profiles.json"),
            &declares,
            false,
            &mut says,
        );
        assert!(
            matches!(&out, AddOutcome::Refused(m) if m.contains("configured already")),
            "{out:?}"
        );
        assert!(says.1.is_empty(), "nothing to confirm");
    }

    #[test]
    fn the_prompt_confirms_only_on_yes() {
        let ask = |interactive: bool, line: &str| {
            let mut out = Vec::new();
            ask_yes_no(interactive, "add?", &mut line.as_bytes(), &mut out)
        };
        assert_eq!(ask(true, "y\n"), Some(true));
        assert_eq!(ask(true, "YES\n"), Some(true));
        assert_eq!(ask(true, "\n"), Some(false));
        assert_eq!(ask(true, "n\n"), Some(false));
        assert_eq!(ask(false, "y\n"), None);
    }

    /// Why: #3569.
    #[test]
    fn an_engines_control_characters_are_shown_escaped() {
        use darkmux_profiles::engine::detect::{judge_tensorfold, TensorfoldFacts};
        use darkmux_profiles::engine::tensorfold::Version;
        let tf = judge_tensorfold(
            TensorfoldFacts {
                version: Ok(Version {
                    major: 1,
                    minor: 2,
                    patch: 5,
                }),
                models: Ok(vec!["evil\u{1b}[2J".into()]),
            },
            Vec::new(),
        );
        for line in detected_lines(&Detected::of(vec![tf])) {
            assert!(!line.chars().any(char::is_control), "{line:?}");
        }
        let refused = AddOutcome::Refused("no model `x\u{1b}[2J`".into());
        assert!(!add_line(&refused, Path::new("/p"))
            .chars()
            .any(char::is_control));
    }

    #[test]
    fn the_add_question_shows_direction_marks_as_text() {
        let q = add_question("endpoint `flint` running qwen\u{200f}-7b\u{200f}", Path::new("/p/profiles.json"));
        assert_eq!(q, "darkmux init: add endpoint `flint` running qwen\\u{200f}-7b\\u{200f} to /p/profiles.json?");
        assert_eq!(add_question("x", Path::new("/p")), "darkmux init: add x to /p?");
    }
}
