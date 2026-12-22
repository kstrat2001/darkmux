//! Known limits: no SSE streaming, no tool calls, one canned reply for every request. Why: #255.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use axum::{
    extract::State,
    http::StatusCode,
    response::Json,
    routing::{get, post},
    Router,
};

/// Recognizable, so a real reply cannot pass for the mock's.
pub const MOCK_LMSTUDIO_DEFAULT_CONTENT: &str =
    "[mock-lmstudio] canned completion — replace via MockLmStudio::with_content() in tests";

const DEFAULT_RESPONSE_DELAY: Duration = Duration::from_millis(0);

/// No clean shutdown: the server thread ends with the process.
pub struct MockLmStudio {
    addr: SocketAddr,
    #[allow(dead_code)] // consumed by Wave-E.2+ scenarios (parallel_dispatch_measured, etc.)
    request_count: Arc<Mutex<usize>>,
    _runtime_handle: JoinHandle<()>,
}

#[derive(Clone)]
struct MockState {
    content: Arc<Mutex<String>>,
    response_delay: Arc<Mutex<Duration>>,
    request_count: Arc<Mutex<usize>>,
}

impl MockLmStudio {
    /// Runs its own tokio runtime on a thread, so callers can stay sync.
    pub fn spawn() -> std::io::Result<Self> {
        Self::spawn_with_content(MOCK_LMSTUDIO_DEFAULT_CONTENT)
    }

    pub fn spawn_with_content(content: &str) -> std::io::Result<Self> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let addr = listener.local_addr()?;
        let std_listener = listener;
        std_listener.set_nonblocking(true)?;

        let state = MockState {
            content: Arc::new(Mutex::new(content.to_string())),
            response_delay: Arc::new(Mutex::new(DEFAULT_RESPONSE_DELAY)),
            request_count: Arc::new(Mutex::new(0)),
        };
        let request_count = state.request_count.clone();

        let app = Router::new()
            .route("/v1/chat/completions", post(handle_completion))
            .route("/v1/models", get(handle_models))
            .with_state(state);

        let handle = std::thread::Builder::new()
            .name("mock-lmstudio".to_string())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("mock-lmstudio tokio runtime");
                rt.block_on(async move {
                    let tokio_listener = tokio::net::TcpListener::from_std(std_listener)
                        .expect("convert std listener");
                    axum::serve(tokio_listener, app)
                        .await
                        .expect("mock-lmstudio serve");
                });
            })?;

        Ok(Self {
            addr,
            request_count,
            _runtime_handle: handle,
        })
    }

    /// Use as `format!("http://{}/v1", mock.addr())`.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    #[allow(dead_code)]
    pub fn request_count(&self) -> usize {
        *self.request_count.lock().expect("request_count lock")
    }
}

async fn handle_completion(
    State(state): State<MockState>,
    Json(_body): Json<serde_json::Value>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    {
        let mut count = state.request_count.lock().unwrap();
        *count += 1;
    }
    let delay = *state.response_delay.lock().unwrap();
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let content = state.content.lock().unwrap().clone();
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Ok(Json(serde_json::json!({
        "id": format!("mock-{now_unix}"),
        "object": "chat.completion",
        "created": now_unix,
        "model": "mock-lmstudio",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": content},
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 0,
            "completion_tokens": content.split_whitespace().count(),
            "total_tokens": content.split_whitespace().count()
        }
    })))
}

async fn handle_models(_state: State<MockState>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "object": "list",
        "data": [{
            "id": "mock-lmstudio",
            "object": "model",
            "created": 0,
            "owned_by": "darkmux-test"
        }]
    }))
}
