//! (#3264) A reply that opens with the model's raw channel markup, unparsed by the engine. darkmux never
//! strips it: it names engines that parse the format and delivers the reply as the model wrote it.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    MuseGlimmer,
    Harmony,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leak {
    pub format: Format,
    pub marker: String,
}

/// Recipients are short names (`self`, `user`, a tool name). Why: #3264.
const RECIPIENT_MAX: usize = 64;

const MESSAGE: &str = "<|message|>";
const CHANNEL: &str = "<|channel|>";
const START: &str = "<|start|>assistant";

/// Only the opening counts: a reply that mentions the markup later is content. Why: #3264.
pub fn leaked(reply: &str) -> Option<Leak> {
    let text = reply.trim_start();
    let text = text.strip_prefix(START).map(str::trim_start).unwrap_or(text);
    if text.starts_with(CHANNEL) {
        return Some(Leak { format: Format::Harmony, marker: CHANNEL.to_string() });
    }
    let recipient = text.strip_prefix("to=")?;
    let end = recipient.find(MESSAGE)?;
    let name = &recipient[..end];
    let is_name = !name.is_empty()
        && end <= RECIPIENT_MAX
        && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'));
    is_name.then(|| Leak { format: Format::MuseGlimmer, marker: format!("to={name}{MESSAGE}") })
}

pub fn warning(leak: &Leak, model: &str) -> String {
    let (family, engines) = match leak.format {
        Format::MuseGlimmer => (
            "Muse Glimmer",
            "llama.cpp's llama-server b10353 or later, or vLLM with its muse_glimmer reasoning parser",
        ),
        Format::Harmony => ("Harmony (gpt-oss)", "llama.cpp's llama-server, or vLLM"),
    };
    format!(
        "darkmux dispatch: the reply from `{model}` opens with raw {family} channel markup (`{}`): the engine \
         serving it did not parse this model's format, so the model's reasoning is in the reply, printed as \
         the model wrote it. Engines that parse it: {engines}. (#3264)",
        leak.marker
    )
}

#[cfg(test)]
#[path = "channel_markup_tests.rs"]
mod tests;
