//! The plain OpenAI-compatible backend: `GET /v1/models` is its catalog, never what it holds, so
//! residency is [`NotReported`] and there is no lifecycle: #316, ENGINES.md section 9.

use super::{Capabilities, CatalogFacts, Engine, Loading, ModelMeta, NotReported, Residency};
use crate::model_ledger::ModelLedger;
use anyhow::{anyhow, Context, Result};
use darkmux_gestalt::ModelHost;
use darkmux_types::url_authority::{redact_url, redact_urls_in};
use darkmux_types::LoadedModel;
use std::time::Duration;

/// The ledger's `lms` probe bound, for the same reason; not measured against a slow server yet.
pub const MODELS_PROBE_BOUND: Duration = Duration::from_secs(5);

/// `base_url` is the endpoint's `/v1` root; `name` is used in every message, so a URL given as one loses its
/// credentials. Why: #3726.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenAiCompatible {
    name: String,
    base_url: String,
}

impl OpenAiCompatible {
    pub fn new(name: impl Into<String>, base_url: impl Into<String>) -> Self {
        Self {
            name: redact_urls_in(&name.into()),
            base_url: base_url.into().trim_end_matches('/').to_string(),
        }
    }

    fn not_reported(&self, question: &'static str) -> anyhow::Error {
        NotReported {
            engine: self.name.clone(),
            question,
        }
        .into()
    }

    fn served_ids(&self) -> Result<Vec<String>> {
        let url = format!("{}/models", self.base_url);
        let shown = redact_url(&url);
        let (url, basic) = darkmux_types::endpoint::basic_auth_apart(&url);
        let agent = ureq::AgentBuilder::new()
            .redirects(0)
            .timeout_connect(MODELS_PROBE_BOUND)
            .build();
        let request = agent.get(&url).timeout(MODELS_PROBE_BOUND);
        let text = basic
            .iter()
            .fold(request, |r, value| r.set("Authorization", value))
            .call()
            .map_err(|e| anyhow!(redact_urls_in(&e.to_string())))
            .with_context(|| format!("{}: GET {shown}", self.name))?
            .into_string()
            .with_context(|| format!("{}: reading GET {shown}", self.name))?;
        let body: serde_json::Value = serde_json::from_str(&text)
            .with_context(|| format!("{}: GET {shown} did not return JSON", self.name))?;
        parse_model_ids(&body).with_context(|| format!("{}: GET {shown}", self.name))
    }
}

/// A missing `data` array or a non-string `id` is an error, not a shorter list.
fn parse_model_ids(body: &serde_json::Value) -> Result<Vec<String>> {
    let data = body
        .get("data")
        .and_then(|d| d.as_array())
        .context("the response has no `data` array")?;
    data.iter()
        .map(|m| {
            m.get("id")
                .and_then(|id| id.as_str())
                .map(str::to_string)
                .context("a `data` entry has no string `id`")
        })
        .collect()
}

impl Engine for OpenAiCompatible {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            residency: Residency::NotReported,
            loading: Loading::Unknown,
            unload: false,
            ownership_mark: false,
            catalog: CatalogFacts { size: false, context_limit: false, tool_training: false },
        }
    }

    fn name(&self) -> String {
        self.name.clone()
    }

    fn loaded(&self) -> Result<Vec<LoadedModel>> {
        Err(self.not_reported("which models it has loaded"))
    }

    /// The list carries only an id: size 0 (unknown), no context limit, publisher from an `owner/` prefix.
    fn catalog(&self) -> Result<Vec<ModelMeta>> {
        Ok(self
            .served_ids()?
            .into_iter()
            .map(|id| ModelMeta {
                publisher: id
                    .split_once('/')
                    .map(|(owner, _)| owner.to_string())
                    .unwrap_or_default(),
                display_name: id.clone(),
                model_key: id,
                size_bytes: 0,
                params_string: None,
                architecture: None,
                max_context_length: None,
                trained_for_tool_use: false,
                model_type: "llm".to_string(),
                load_names: Vec::new(),
            })
            .collect())
    }

    fn unload(&self, _identifier: &str) -> Result<()> {
        Err(self.not_reported("a way to unload a model"))
    }

    fn host(&self) -> Option<Box<dyn ModelHost>> {
        None
    }

    fn resident_ids(&self) -> Result<Vec<String>> {
        Err(self.not_reported("which models it has loaded"))
    }

    fn version(&self) -> Option<String> {
        None
    }

    fn ledger(&self) -> ModelLedger {
        crate::model_ledger::gather_residents_not_reported(&format!(
            "{} does not report which models it has loaded",
            self.name
        ))
    }

    fn binary(&self) -> Option<(String, darkmux_types::config_access::Source)> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::is_not_reported;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn serve(
        response: &'static str,
        requests: usize,
    ) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut lines = Vec::new();
            for _ in 0..requests {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap();
                let req = String::from_utf8_lossy(&buf[..n]).into_owned();
                lines.push(req.lines().next().unwrap_or_default().to_string());
                stream.write_all(response.as_bytes()).unwrap();
            }
            lines
        });
        (base, handle)
    }

    fn ok_json(body: &'static str) -> &'static str {
        Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        )
    }

    /// Why: #3726.
    #[test]
    fn no_listing_error_holds_the_urls_credentials() {
        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let (refusing, h1) = serve("HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", 1);
        let (not_json, h2) = serve(ok_json("<html>"), 1);
        let (no_models, h3) = serve(ok_json("{}"), 1);
        for base in [format!("http://{closed}/v1"), refusing, not_json, no_models] {
            let address = base.trim_start_matches("http://").to_string();
            let url = format!("http://kain:s3cret@{address}");
            let err = format!("{:#}", OpenAiCompatible::new(url.clone(), url).catalog().unwrap_err());
            assert!(!err.contains("s3cret") && err.contains(&address), "{err}");
        }
        for h in [h1, h2, h3] {
            h.join().unwrap();
        }
    }

    /// A chat sends `kain:s3cret!pass` for this URL, so the listing must too. Why: #3793.
    #[test]
    fn a_listing_sends_the_urls_password_decoded() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://kain:s3cret%21pass@{}/v1", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            stream.write_all(ok_json(r#"{"data":[{"id":"m"}]}"#).as_bytes()).unwrap();
            String::from_utf8_lossy(&buf[..n]).into_owned()
        });
        assert_eq!(OpenAiCompatible::new("e", base).served_ids().unwrap(), ["m"]);
        let request = server.join().unwrap();
        let sent: Vec<&str> = request.lines().filter(|l| l.to_ascii_lowercase().starts_with("authorization:")).collect();
        assert_eq!(sent, ["Authorization: Basic a2FpbjpzM2NyZXQhcGFzcw=="], "{request}");
    }

    /// The shape `mlx_lm.server` 0.32.1 answers: cached repos plus the started model's path.
    const MLX_MODELS: &str = r#"{"object":"list","data":[{"id":"mlx-community/Qwen3-30B-A3B-4bit","object":"model","created":1},{"id":"/models/glimmer","object":"model","created":1}]}"#;

    #[test]
    fn catalog_is_every_listed_model_with_unknown_facts() {
        let (base, server) = serve(ok_json(MLX_MODELS), 1);
        let engine = OpenAiCompatible::new("mlx", format!("{base}/"));
        let catalog = engine.catalog().unwrap();
        assert_eq!(
            server.join().unwrap(),
            vec!["GET /v1/models HTTP/1.1".to_string()]
        );
        let rows: Vec<_> = catalog
            .iter()
            .map(|m| {
                (
                    m.model_key.as_str(),
                    m.publisher.as_str(),
                    m.size_bytes,
                    m.max_context_length,
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                ("mlx-community/Qwen3-30B-A3B-4bit", "mlx-community", 0, None),
                ("/models/glimmer", "", 0, None),
            ]
        );
    }

    #[test]
    fn residency_and_unload_are_not_reported_never_empty() {
        let engine = OpenAiCompatible::new("mlx", "http://127.0.0.1:9/v1");
        for err in [
            engine.loaded().map(|_| ()).unwrap_err(),
            engine.resident_ids().map(|_| ()).unwrap_err(),
            engine.unload("m").unwrap_err(),
        ] {
            assert!(is_not_reported(&err), "{err:#}");
            assert!(err.to_string().starts_with("mlx does not report"), "{err}");
        }
        assert!(engine.host().is_none());
        assert!(engine.binary().is_none());
        assert!(engine.version().is_none());
    }

    #[test]
    fn its_declaration_matches_what_it_does() {
        let (base, server) = serve(ok_json(MLX_MODELS), 1);
        crate::engine::assert_declaration_holds(&OpenAiCompatible::new("mlx", base), "m");
        server.join().unwrap();
    }

    #[test]
    fn a_body_that_is_not_a_model_list_is_an_error_not_an_empty_catalog() {
        for body in [r#"{"object":"list"}"#, r#"{"data":[{"object":"model"}]}"#] {
            let err = parse_model_ids(&serde_json::from_str(body).unwrap()).unwrap_err();
            assert!(!is_not_reported(&err), "{err:#}");
        }
        assert_eq!(
            parse_model_ids(&serde_json::json!({"data": []})).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn an_error_status_is_an_error_naming_the_engine() {
        let (base, server) = serve(
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            1,
        );
        let err = OpenAiCompatible::new("vllm", base).catalog().unwrap_err();
        server.join().unwrap();
        assert!(
            format!("{err:#}").starts_with("vllm: GET http://127.0.0.1:"),
            "{err:#}"
        );
    }

    /// Why: #3074.
    #[test]
    fn ledger_says_residents_are_unknown_and_why() {
        let ledger = OpenAiCompatible::new("mlx", "http://127.0.0.1:9/v1").ledger();
        assert!(ledger.models.is_empty());
        // Said as information, so the machine page shows no WARN: #316.
        assert!(
            ledger.messages.iter().any(|m| m
                .text
                .starts_with("mlx does not report which models it has loaded")
                && m.severity == crate::model_ledger::Severity::Info),
            "{:?}",
            ledger.messages
        );
        assert_eq!(
            ledger.attribution,
            crate::model_ledger::Attribution::Unavailable
        );
        assert_eq!(
            ledger.attribution_note,
            "mlx does not report which models it has loaded; worker footprint not attributed"
        );
    }
}
