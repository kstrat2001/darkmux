//! (#1684) Operator sign-off gate for mission steps: the scheduler asks a caller-supplied [`GateHandler`] about a step
//! whose `gate` is `operator`. Fail-closed: only a handler's explicit approval approves (#1685).

use crate::types::Step;
use std::collections::BTreeMap;

/// The only gate kind this binary recognizes; a step's `gate` is compared against it.
pub const GATE_KIND_OPERATOR: &str = "operator";

/// The result of evaluating an operator sign-off gate for one step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateDecision {
    /// The step may run.
    Approved,
    /// The step must not run; `reason` lands in the step's terminal `output` like any step failure.
    Declined { reason: String },
}

/// Invoked only for a step whose `gate` is `Some(GATE_KIND_OPERATOR)`; ungated and unrecognized kinds never reach it.
pub type GateHandler<'a> = dyn FnMut(&Step, &BTreeMap<String, String>) -> GateDecision + 'a;

/// `None` for an ungated step; else the handler's decision, or a decline when no handler was supplied or the kind is
/// unrecognized (never passed to the handler). Fail-closed: no unattended run completes a gated step.
pub fn resolve_gate(
    step: &Step,
    facts: &BTreeMap<String, String>,
    handler: Option<&mut GateHandler<'_>>,
) -> Option<GateDecision> {
    match step.gate.as_deref() {
        None => None,
        Some(GATE_KIND_OPERATOR) => Some(match handler {
            Some(h) => h(step, facts),
            None => refusal_handler()(step, facts),
        }),
        Some(other) => Some(GateDecision::Declined {
            reason: format!(
                "step `{}` declares unrecognized gate kind \"{other}\" — only \"{GATE_KIND_OPERATOR}\" \
                 is recognized; refusing to run rather than treating an unknown gate as ungated \
                 (fail closed)",
                step.id
            ),
        }),
    }
}

/// The non-interactive default (#1685): always declines, naming the step and how to approve it; never hangs.
pub fn refusal_handler<'a>() -> impl FnMut(&Step, &BTreeMap<String, String>) -> GateDecision + 'a {
    |step: &Step, _facts: &BTreeMap<String, String>| GateDecision::Declined {
        reason: format!(
            "step `{}` requires operator sign-off — run from the editor panel (ACP) or an \
             interactive terminal to approve it",
            step.id
        ),
    }
}

/// The interactive-CLI handler (#1685): a y/N stdin prompt over the step's sorted facts; anything but `y`/`yes` declines,
/// and so does a stop of the run. The caller checks `IsTerminal` itself; tests use [`tty_prompt_handler_with`].
pub fn tty_prompt_handler<'a>() -> impl FnMut(&Step, &BTreeMap<String, String>) -> GateDecision + 'a {
    tty_prompt_handler_with(std::io::BufReader::new(InterruptibleStdin), std::io::stdout())
}

const INTERRUPT_POLL_MS: libc::c_int = 100;

/// The SIGINT handler uses `SA_RESTART`, so a plain terminal `read` resumes after Ctrl-C; this polls in short
/// slices and checks for a stop. Its error is not `ErrorKind::Interrupted`, which `read_line` would retry.
pub struct InterruptibleStdin;

impl std::io::Read for InterruptibleStdin {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if crate::step_stop::is_stopped_lately() {
                return Err(std::io::Error::other("interrupted"));
            }
            let mut fds = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
            // SAFETY: `fds` is one valid pollfd and the count says so.
            let ready = unsafe { libc::poll(&mut fds, 1, INTERRUPT_POLL_MS) };
            match ready {
                0 => continue,
                n if n > 0 => break,
                _ => {
                    let err = std::io::Error::last_os_error();
                    if err.kind() != std::io::ErrorKind::Interrupted {
                        return Err(err);
                    }
                }
            }
        }
        // Readable (a complete line, end of input, or a hangup), so this
        // does not block.
        std::io::stdin().lock().read(buf)
    }
}

/// Whatever was typed: nobody approves a step of a run that was stopped.
fn declined_by_a_stop(step: &Step) -> Option<GateDecision> {
    crate::step_stop::is_stopped().then(|| GateDecision::Declined {
        reason: format!("{}: step `{}` was waiting for sign-off", crate::step_stop::interrupted_by(), step.id),
    })
}

/// The injectable core of [`tty_prompt_handler`], so a test drives the prompt without a tty.
pub fn tty_prompt_handler_with<'a, R, W>(
    mut reader: R,
    mut writer: W,
) -> impl FnMut(&Step, &BTreeMap<String, String>) -> GateDecision + 'a
where
    R: std::io::BufRead + 'a,
    W: std::io::Write + 'a,
{
    move |step: &Step, facts: &BTreeMap<String, String>| {
        if let Some(declined) = declined_by_a_stop(step) {
            return declined;
        }
        // A fact is model-written output the operator approves as read: the strict escape shows every escape sequence,
        // direction mark and joiner as text.
        let strict = darkmux_types::user_files::escape_text_strict;
        let _ = writeln!(writer, "── operator sign-off required — step `{}` ──", strict(&step.id));
        if facts.is_empty() {
            let _ = writeln!(writer, "  (no upstream facts)");
        } else {
            for (k, v) in facts {
                let _ = writeln!(writer, "  {}: {}", strict(k), strict(v));
            }
        }
        let _ = write!(writer, "Approve? [y/N] ");
        let _ = writer.flush();
        let mut line = String::new();
        let approved = match reader.read_line(&mut line) {
            Ok(0) => false, // EOF — decline, never hang
            Ok(_) => matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
            Err(_) => false,
        };
        if let Some(declined) = declined_by_a_stop(step) {
            let _ = writeln!(writer);
            return declined;
        }
        if approved {
            GateDecision::Approved
        } else {
            GateDecision::Declined {
                reason: format!("step `{}` — operator declined sign-off at the CLI prompt", step.id),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::NodeStatus;

    fn gated_step(gate: Option<&str>) -> Step {
        Step {
            id: "s1".to_string(),
            task_id: "t1".to_string(),
            kind: "procedural.noop".to_string(),
            gate: gate.map(str::to_string),
            status: NodeStatus::Planned,
            config: serde_json::Value::Null,
            started_ts: None,
            completed_ts: None,
            output: None,
            stop_reason: None,
        }
    }

    #[test]
    fn ungated_step_never_invokes_the_handler() {
        let step = gated_step(None);
        let mut calls = 0;
        let mut handler = |_s: &Step, _f: &BTreeMap<String, String>| {
            calls += 1;
            GateDecision::Approved
        };
        let decision = resolve_gate(&step, &BTreeMap::new(), Some(&mut handler));
        assert!(decision.is_none(), "an ungated step must not produce a gate decision at all");
        assert_eq!(calls, 0, "the handler must never be invoked for an ungated step");
    }

    #[test]
    fn recognized_gate_invokes_the_handler_and_returns_its_decision() {
        let step = gated_step(Some(GATE_KIND_OPERATOR));
        let mut handler = |_s: &Step, _f: &BTreeMap<String, String>| GateDecision::Approved;
        let decision = resolve_gate(&step, &BTreeMap::new(), Some(&mut handler));
        assert_eq!(decision, Some(GateDecision::Approved));
    }

    #[test]
    fn recognized_gate_can_be_declined_by_the_handler() {
        let step = gated_step(Some(GATE_KIND_OPERATOR));
        let mut handler = |_s: &Step, _f: &BTreeMap<String, String>| GateDecision::Declined {
            reason: "no thanks".to_string(),
        };
        let decision = resolve_gate(&step, &BTreeMap::new(), Some(&mut handler));
        assert_eq!(decision, Some(GateDecision::Declined { reason: "no thanks".to_string() }));
    }

    #[test]
    fn recognized_gate_with_no_handler_fails_closed_via_the_refusal_default() {
        let step = gated_step(Some(GATE_KIND_OPERATOR));
        let decision = resolve_gate(&step, &BTreeMap::new(), None);
        match decision {
            Some(GateDecision::Declined { reason }) => {
                assert!(reason.contains("operator sign-off"), "{reason}");
            }
            other => panic!("expected a fail-closed Declined default, got {other:?}"),
        }
    }

    #[test]
    fn unrecognized_gate_value_fails_closed_without_invoking_the_handler() {
        let step = gated_step(Some("some-future-kind"));
        let mut calls = 0;
        let mut handler = |_s: &Step, _f: &BTreeMap<String, String>| {
            calls += 1;
            GateDecision::Approved
        };
        let decision = resolve_gate(&step, &BTreeMap::new(), Some(&mut handler));
        assert_eq!(calls, 0, "an unrecognized gate kind must never reach the handler");
        match decision {
            Some(GateDecision::Declined { reason }) => {
                assert!(reason.contains("some-future-kind"), "{reason}");
                assert!(reason.contains("fail closed"), "{reason}");
            }
            other => panic!("expected a fail-closed Declined default, got {other:?}"),
        }
    }

    #[test]
    fn gate_handler_receives_the_composed_facts_map_verbatim() {
        let step = gated_step(Some(GATE_KIND_OPERATOR));
        let mut facts = BTreeMap::new();
        facts.insert("gather".to_string(), "42 open PRs".to_string());
        let mut received: Option<BTreeMap<String, String>> = None;
        let mut handler = |_s: &Step, f: &BTreeMap<String, String>| {
            received = Some(f.clone());
            GateDecision::Approved
        };
        resolve_gate(&step, &facts, Some(&mut handler));
        assert_eq!(received, Some(facts));
    }

    #[test]
    fn tty_prompt_handler_approves_on_y() {
        let step = gated_step(Some(GATE_KIND_OPERATOR));
        let reader = std::io::Cursor::new(b"y\n".to_vec());
        let mut writer = Vec::new();
        let mut handler = tty_prompt_handler_with(reader, &mut writer);
        let decision = handler(&step, &BTreeMap::new());
        assert_eq!(decision, GateDecision::Approved);
    }

    #[test]
    fn tty_prompt_handler_approves_on_yes_case_insensitive() {
        let step = gated_step(Some(GATE_KIND_OPERATOR));
        let reader = std::io::Cursor::new(b"YES\n".to_vec());
        let mut writer = Vec::new();
        let mut handler = tty_prompt_handler_with(reader, &mut writer);
        assert_eq!(handler(&step, &BTreeMap::new()), GateDecision::Approved);
    }

    #[test]
    fn tty_prompt_handler_declines_on_n() {
        let step = gated_step(Some(GATE_KIND_OPERATOR));
        let reader = std::io::Cursor::new(b"n\n".to_vec());
        let mut writer = Vec::new();
        let mut handler = tty_prompt_handler_with(reader, &mut writer);
        match handler(&step, &BTreeMap::new()) {
            GateDecision::Declined { reason } => assert!(reason.contains("declined")),
            other => panic!("expected Declined, got {other:?}"),
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_stopped_run_is_not_asked_and_an_answer_it_overtook_approves_nothing() {
        // It raises the process-wide interrupt flag. Why: #3100.
        darkmux_types::run_in_own_process!();
        struct SignalThenYes(bool);
        impl std::io::Read for SignalThenYes {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                darkmux_types::interrupt::simulate_sigint_for_test();
                let yes = if std::mem::replace(&mut self.0, true) { &b""[..] } else { b"y\n" };
                buf[..yes.len()].copy_from_slice(yes);
                Ok(yes.len())
            }
        }
        let step = gated_step(Some(GATE_KIND_OPERATOR));
        for asks in [true, false] {
            let mut writer = Vec::new();
            let decision = tty_prompt_handler_with(std::io::BufReader::new(SignalThenYes(false)), &mut writer)(&step, &BTreeMap::new());
            assert_eq!(
                decision,
                GateDecision::Declined { reason: "interrupted by an operator signal: step `s1` was waiting for sign-off".to_string() }
            );
            assert_eq!(!writer.is_empty(), asks, "a second gated step prints no prompt nobody will answer");
        }
    }

    #[test]
    fn tty_prompt_handler_declines_on_empty_input_eof() {
        // No trailing newline at all — read_line returns Ok(0) at EOF.
        let step = gated_step(Some(GATE_KIND_OPERATOR));
        let reader = std::io::Cursor::new(Vec::new());
        let mut writer = Vec::new();
        let mut handler = tty_prompt_handler_with(reader, &mut writer);
        assert!(matches!(handler(&step, &BTreeMap::new()), GateDecision::Declined { .. }));
    }

    /// Between two RLMs `5 / 500` would display as `500 / 5`.
    #[test]
    fn tty_prompt_handler_shows_direction_marks_in_a_fact_as_text() {
        let step = gated_step(Some(GATE_KIND_OPERATOR));
        let mut facts = BTreeMap::new();
        facts.insert("budget".to_string(), "\u{200f}5 / 500\u{200f}".to_string());
        facts.insert("ids".to_string(), "\u{61c}17, 42\u{61c}\x1b[2J".to_string());
        let mut writer = Vec::new();
        {
            let mut handler = tty_prompt_handler_with(std::io::Cursor::new(b"n\n".to_vec()), &mut writer);
            handler(&step, &facts);
        }
        let out = String::from_utf8(writer).unwrap();
        assert!(out.contains("  budget: \\u{200f}5 / 500\\u{200f}\n"), "{out}");
        assert!(out.contains("  ids: \\u{61c}17, 42\\u{61c}\\u{1b}[2J\n"), "{out}");
    }

    #[test]
    fn tty_prompt_handler_renders_the_facts_in_its_prompt() {
        let step = gated_step(Some(GATE_KIND_OPERATOR));
        let mut facts = BTreeMap::new();
        facts.insert("gather".to_string(), "CI green, 0 unresolved".to_string());
        let reader = std::io::Cursor::new(b"n\n".to_vec());
        let mut writer = Vec::new();
        {
            let mut handler = tty_prompt_handler_with(reader, &mut writer);
            handler(&step, &facts);
        }
        let rendered = String::from_utf8(writer).unwrap();
        assert!(rendered.contains("s1"), "{rendered}");
        assert!(rendered.contains("CI green, 0 unresolved"), "{rendered}");
    }
}
