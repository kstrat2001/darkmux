//! (#2344) Dispatch-liveness conformance: each model-bearing site's source contains the presence-beat spawn (structural,
//! not proof it fires). Kinds outside `with_builtins()` are judged by their `SeatClaim`, not swept. Why: #3914.

use super::registry::StepKindRegistry;

/// The call every model-bearing path owes.
const PRESENCE_CALL: &str = "session_presence::spawn_session_emitter(";

/// Where a dispatch site's model work actually lives.
struct Site {
    /// Path relative to this crate's manifest dir.
    file: &'static str,
    /// The function whose body must contain [`PRESENCE_CALL`].
    func: &'static str,
    /// A string that must appear in the extracted body, so a drifted extraction fails loudly.
    anchor: &'static str,
}

/// What a registered step kind owes contract #2.
enum Duty {
    /// Declares no model work — there is nothing to be live about.
    NoModelWork,
    /// Performs model work, in the named function.
    ModelWork(Site),
}

/// The row every registered kind must have. `None` ⇒ no row ⇒ the test
/// panics naming the kind, which is the point.
fn duty_for_kind(kind_id: &str) -> Option<Duty> {
    Some(match kind_id {
        // Delegates to `dispatch_internal::dispatch`; not unit-drivable (a real container), which is why this structural check exists.
        "dispatch.internal" => Duty::ModelWork(Site {
            file: "src/dispatch_internal.rs",
            func: "run_container",
            anchor: "launch_container(opts, execution, &run, remote_auth)",
        }),
        "dispatch.single_shot" => Duty::ModelWork(Site {
            file: "src/step_kinds/builtins.rs",
            func: "run_single_shot",
            anchor: "local_single_shot_reply(",
        }),
        "dispatch.map" => Duty::ModelWork(Site {
            file: "src/step_kinds/builtins.rs",
            func: "run_map",
            anchor: "serializing dispatch.map results",
        }),
        // Runs a shell command / nothing at all. No model, no session.
        "procedural.shell" | "procedural.noop" => Duty::NoModelWork,
        _ => return None,
    })
}

/// Model-bearing dispatch functions reachable without a step kind (CLI verb, fleet queue, radio seats), which a
/// registry walk cannot see (#2344).
const ENTRY_POINTS: &[Site] = &[
    // The radio router + answering seats (`src/radio.rs` via
    // `darkmux_fleet::routing::dispatch_routed_via`).
    Site {
        file: "src/dispatch_internal.rs",
        func: "dispatch_local_single_shot",
        anchor: "cannot serve a tool-bearing role",
    },
    // The direct single-shot arm (a hosted endpoint, or a server darkmux
    // starts) of every `darkmux dispatch` and fleet-queue job.
    Site {
        file: "src/dispatch_internal.rs",
        func: "dispatch_unmanaged",
        anchor: "runtime=direct ({served_by})",
    },
];

pub(super) fn read_src(file: &str) -> String {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
    std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("reading {} for liveness conformance: {e}", path.display()))
}

/// Extract `func`'s body by brace matching from its signature, skipping comments, strings and char literals: a lexer,
/// because free functions and `impl` methods sit at different indents.
pub(super) fn fn_body(src: &str, func: &str) -> String {
    block_from(src, &format!("fn {func}("))
}

/// The brace-balanced block after the first `decl` in `src`; `usage_conformance` reaches it too.
pub(super) fn block_from(src: &str, decl: &str) -> String {
    let func = decl;
    let start = src
        .find(decl)
        .unwrap_or_else(|| panic!("no `{decl}` in source — did the function get renamed?"));
    let cs: Vec<char> = src[start..].chars().collect();
    let mut i = 0usize;
    let mut depth = 0i32;
    let mut body_start: Option<usize> = None;
    while i < cs.len() {
        let c = cs[i];
        let next = cs.get(i + 1).copied();
        match c {
            '/' if next == Some('/') => {
                while i < cs.len() && cs[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '/' if next == Some('*') => {
                i += 2;
                while i + 1 < cs.len() && !(cs[i] == '*' && cs[i + 1] == '/') {
                    i += 1;
                }
                i += 2;
                continue;
            }
            // A raw string is skipped whole: nothing inside escapes, and a `{` in a JSON fixture would end the scan.
            'r' if next == Some('"') || next == Some('#') => {
                let mut hashes = 0usize;
                let mut j = i + 1;
                while cs.get(j) == Some(&'#') {
                    hashes += 1;
                    j += 1;
                }
                if cs.get(j) != Some(&'"') {
                    i += 1; // an identifier that merely starts with `r`
                    continue;
                }
                j += 1;
                loop {
                    if j >= cs.len() {
                        break;
                    }
                    if cs[j] == '"' && (1..=hashes).all(|k| cs.get(j + k) == Some(&'#')) {
                        j += 1 + hashes;
                        break;
                    }
                    j += 1;
                }
                i = j;
                continue;
            }
            '"' => {
                i += 1;
                while i < cs.len() && cs[i] != '"' {
                    if cs[i] == '\\' {
                        i += 1;
                    }
                    i += 1;
                }
                i += 1;
                continue;
            }
            '\'' => {
                // A char literal is `'x'` or `'\x'`; anything else starting
                // with `'` is a lifetime, which carries no braces.
                let is_char_lit = match next {
                    Some('\\') => true,
                    Some(_) => cs.get(i + 2) == Some(&'\''),
                    None => false,
                };
                if is_char_lit {
                    i += 1;
                    while i < cs.len() && cs[i] != '\'' {
                        if cs[i] == '\\' {
                            i += 1;
                        }
                        i += 1;
                    }
                }
                i += 1;
                continue;
            }
            '{' => {
                depth += 1;
                if body_start.is_none() {
                    body_start = Some(i);
                }
            }
            '}' => {
                depth -= 1;
                if let (0, Some(b)) = (depth, body_start) {
                    return cs[b..=i].iter().collect();
                }
            }
            _ => {}
        }
        i += 1;
    }
    panic!("unbalanced braces scanning `{func}` — the extractor needs fixing, not the assertion");
}

/// Assert one site spawns a beat, with the anchor guarding the extraction.
fn assert_site_spawns_a_beat(site: &Site, what: &str) {
    let src = read_src(site.file);
    let body = fn_body(&src, site.func);
    assert!(
        body.contains(site.anchor),
        "extraction drift: `{}` in {} does not contain its anchor {:?}. Fix the anchor (or \
         the extractor) before trusting anything else this test says.",
        site.func,
        site.file,
        site.anchor,
    );
    assert!(
        body.contains(PRESENCE_CALL),
        "{what} performs model work but `{}` in {} never calls `{PRESENCE_CALL}`.\n\n\
         Contract #2 (dispatch liveness, CLAUDE.md) binds every production path that \
         performs model work: emit the dispatch.start/complete bookends AND refresh a \
         session-presence beat while the work is in flight, keyed on the SAME session_id \
         the path's own records use. Without the beat the live fleet view cannot show this \
         work as running — it sees a start, then nothing, for however long the model takes.\n\n\
         Spawn `darkmux_flow::session_presence::spawn_session_emitter(...)` before the first \
         model call and `stop()` it before the terminal record; `SessionEmitter::drop` is \
         the backstop for a `?`/panic in between.",
        site.func,
        site.file,
    );
}

#[test]
fn every_registered_step_kind_that_dispatches_spawns_a_session_presence_beat() {
    let registry = StepKindRegistry::with_builtins();
    for id in registry.ids() {
        let duty = duty_for_kind(&id).unwrap_or_else(|| {
            panic!(
                "step kind `{id}` is registered but has no row in `duty_for_kind`. Add one: \
                 `Duty::NoModelWork` if it never calls a model, or `Duty::ModelWork(Site {{ \
                 .. }})` naming the function that performs the model work — which must spawn \
                 a session-presence beat (contract #2, dispatch liveness). Do not add the row \
                 without reading the kind's `run`/`run_streaming`: the whole reason this test \
                 exists is that the gap moved twice while every suite stayed green.",
            )
        });
        match duty {
            Duty::NoModelWork => {}
            Duty::ModelWork(site) => {
                assert_site_spawns_a_beat(&site, &format!("step kind `{id}`"))
            }
        }
    }
}

#[test]
fn every_dispatch_entry_point_spawns_a_session_presence_beat() {
    for site in ENTRY_POINTS {
        assert_site_spawns_a_beat(site, &format!("dispatch entry point `{}`", site.func));
    }
}

#[test]
fn the_extractor_discriminates_between_neighboring_functions() {
    // Negative control: an extractor that ran off the end of a function would report every site conformant.
    let src = read_src("src/dispatch_internal.rs");
    let remote = fn_body(&src, "dispatch_unmanaged");
    assert!(
        remote.contains("runtime=direct ({served_by})"),
        "sanity: the extracted body is `dispatch_unmanaged`'s own"
    );
    assert!(
        !remote.contains("cannot serve a tool-bearing role"),
        "`dispatch_unmanaged`'s body ran on into its neighbor `dispatch_local_single_shot`: \
         the extractor is over-reaching, so every other assertion here is unearned"
    );

    // And the other direction: a genuinely model-free function must NOT
    // report a beat, or a `true` here means nothing.
    let pure = fn_body(&read_src("src/budget.rs"), "conservative_hosted_spend");
    assert!(
        !pure.contains(PRESENCE_CALL),
        "a pure helper reported a presence beat — the extractor is over-reaching"
    );
}
