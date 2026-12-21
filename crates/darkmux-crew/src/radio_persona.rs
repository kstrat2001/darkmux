//! The radio answering seat's persona and token budget, built in one place so the sender and a fleet peer
//! agree. A sender never pushes a system prompt: the role is the receiver's unit of trust. Why: #3914.

use crate::loader::{role_prompt, RADIO_HOST_ROLE_ID};
use anyhow::{anyhow, Result};
use darkmux_flow::payload::RadioSurface;

/// A thinking model spent the single-shot default of 4096 reasoning and returned no text; 16,384 is the
/// same path's reasoning-effort figure. Why: #2044.
pub const RADIO_ANSWER_TOKEN_CAP: u32 = 16_384;

/// `runtime.max_tokens_per_call` when set, else [`RADIO_ANSWER_TOKEN_CAP`]: radio honors the knob rather
/// than growing its own.
pub fn answer_token_cap() -> u32 {
    darkmux_types::config_access::max_tokens_per_call().unwrap_or(RADIO_ANSWER_TOKEN_CAP)
}

/// The smaller of what the sender asked and this machine's [`answer_token_cap`]: a sender can lower the
/// budget, never raise it.
pub fn peer_token_cap(requested: u32) -> u32 {
    requested.min(answer_token_cap())
}

/// The `{{surface_instructions}}` substitution for rule 2 of `templates/builtin/roles/radio-host.md`.
fn surface_instructions(surface: RadioSurface) -> String {
    match surface {
        RadioSurface::Cli | RadioSurface::Unknown => "on the command line, a catalog command is `darkmux mission launch \
             <id>` — never a bare `/id` and never the id on its own, since there is no shell \
             here that runs `/anything` and no such subcommand either; any other darkmux verb \
             is the full line from the command index (e.g. `darkmux machine status`)."
            .to_string(),
        RadioSurface::Panel => "in this panel, a catalog command runs as `/mission launch <id>` \
             (e.g. `/mission launch pr-list`), never as `/<id>` or the id on its own; any other \
             darkmux verb is a command the user types in a separate darkmux CLI shell, cited as \
             the full line from the command index (e.g. `darkmux machine status`)."
            .to_string(),
    }
}

/// Pure so the substitution is assertable on the finished text: a template golden cannot catch a raw
/// `{{surface_instructions}}` shipping (#1861).
pub fn substitute_persona(persona: &str, humor: u8, surface: RadioSurface) -> String {
    persona
        .replace("{{humor}}", &humor.to_string())
        .replace("{{surface_instructions}}", &surface_instructions(surface))
}

/// The `radio-host` template (an operator-tier override wins, per [`role_prompt`]) with `humor` and `surface` substituted.
pub fn answering_system_prompt(humor: u8, surface: RadioSurface) -> Result<String> {
    let persona = role_prompt(RADIO_HOST_ROLE_ID).ok_or_else(|| {
        anyhow!("radio-host role has no readable .md persona template — cannot dispatch the answering seat")
    })?;
    Ok(substitute_persona(&persona, humor, surface))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct EnvGuard {
        key: &'static str,
        prev: Option<String>,
    }

    impl EnvGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let prev = std::env::var(key).ok();
            // SAFETY: caller's test is #[serial_test::serial].
            unsafe { std::env::set_var(key, value) };
            Self { key, prev }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            // SAFETY: caller's test is #[serial_test::serial].
            unsafe {
                match &self.prev {
                    Some(v) => std::env::set_var(self.key, v),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    #[test]
    fn substitute_persona_fills_every_placeholder_per_surface() {
        // Only this pins the finished text; the golden in `src/radio_answer.rs` pins the template.
        const SHIPPED_TEMPLATE: &str =
            include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/../../templates/builtin/roles/radio-host.md"));
        assert!(SHIPPED_TEMPLATE.contains("{{surface_instructions}}"), "the template must still carry the placeholder");
        for (surface, needle) in
            // (#2050) The CLI needle is the bare-id clause: the seat wrote a bare id despite the canonical form.
            [(RadioSurface::Cli, "never the id on its own"), (RadioSurface::Panel, "/mission launch <id>")]
        {
            let prompt = substitute_persona(SHIPPED_TEMPLATE, 40, surface);
            assert!(!prompt.contains("{{"), "no placeholder may reach the model ({surface:?}): {prompt}");
            assert!(prompt.contains(needle), "the {surface:?} instruction must be substituted in: {prompt}");
            assert!(prompt.contains("40"), "the humor value must still substitute: {prompt}");
        }
        assert_ne!(
            substitute_persona(SHIPPED_TEMPLATE, 40, RadioSurface::Cli),
            substitute_persona(SHIPPED_TEMPLATE, 40, RadioSurface::Panel),
            "the two surfaces must not produce the same system prompt"
        );
    }

    #[test]
    #[serial_test::serial]
    fn answer_token_cap_honors_the_config_knob_and_defaults_above_4096() {
        let _g = EnvGuard::set("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL", "12000");
        assert_eq!(answer_token_cap(), 12000);
        drop(_g);
        let _g = EnvGuard::set("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL", "");
        assert!(answer_token_cap() > 4096, "{}", answer_token_cap());
        assert_eq!(answer_token_cap(), RADIO_ANSWER_TOKEN_CAP);
    }

    #[test]
    #[serial_test::serial]
    fn a_peer_runs_under_the_smaller_of_the_requested_and_its_own_cap() {
        let _g = EnvGuard::set("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL", "12000");
        assert_eq!(peer_token_cap(50_000), 12_000, "the receiver's knob bounds a larger ask");
        assert_eq!(peer_token_cap(3_000), 3_000, "a smaller ask is honored");
        drop(_g);
        let _g = EnvGuard::set("DARKMUX_RUNTIME_MAX_TOKENS_PER_CALL", "");
        assert_eq!(peer_token_cap(50_000), RADIO_ANSWER_TOKEN_CAP, "unset, the radio default bounds it");
    }
}
