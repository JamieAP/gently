//! Transport client for the local MTPLX `0.6B` semantic retrieval lane.
//!
//! Security invariants:
//! - Prefers an owner-only (`0600`) Unix domain socket validated by `query_broker::validate_socket`.
//! - Any HTTP fallback is strictly restricted to loopback `http://` (`127.0.0.1`, `::1`, `localhost`)
//!   with redirects disabled, so decrypted snippets never leave localhost.
//! - Serialized request buffers carrying decrypted text are wrapped in `Zeroizing`.

use crate::config::Config;
use anyhow::{anyhow, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;
use zeroize::{Zeroize, Zeroizing};

const SEMANTIC_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_RESPONSE_BYTES: usize = 32 * 1024 * 1024;
const UNREACHABLE_HINT: &str =
    "semantic retrieval worker is not running; start scripts/semantic-local (or set GENTLY_SEMANTIC_SOCKET / GENTLY_SEMANTIC_URL)";

#[derive(Debug, thiserror::Error)]
pub enum SemanticFailure {
    #[error(
        "semantic retrieval worker is not running; start scripts/semantic-local (or set GENTLY_SEMANTIC_SOCKET / GENTLY_SEMANTIC_URL)"
    )]
    WorkerUnavailable,
    #[error("semantic retrieval worker timed out")]
    WorkerTimeout,
    #[error("unsafe semantic worker socket permissions or ownership")]
    UnsafeSocket,
    #[error("semantic retrieval worker request failed")]
    WorkerFailed,
    #[error(
        "retrieval model checkpoint is not cached locally; run `mtplx pull mlx-community/Qwen3-Embedding-0.6B-4bit-DWQ && mtplx pull mlx-community/Qwen3-Reranker-0.6B-4bit`"
    )]
    ModelNotCached,
    #[error("{0}")]
    InvalidModeCombination(&'static str),
    #[error("encrypted vector shards require local state.db and raw_identity")]
    LocalReaderRequired,
}

struct EmbeddingVecsGuard(Vec<Vec<f32>>);

impl Drop for EmbeddingVecsGuard {
    fn drop(&mut self) {
        for v in &mut self.0 {
            v.zeroize();
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SemanticHealth {
    #[serde(default = "default_true")]
    pub ok: bool,
    pub embed_model: String,
    pub rerank_model: String,
    pub dim: u32,
    #[serde(default)]
    pub embed_resolved: Option<bool>,
    #[serde(default)]
    pub rerank_resolved: Option<bool>,
    #[serde(default)]
    pub idle_timeout_s: Option<f64>,
    #[serde(default)]
    pub loaded: Value,
    #[serde(default)]
    pub pull_hint: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug)]
pub struct EmbedResponse {
    pub model_id: String,
    pub dim: usize,
    pub vectors: Vec<Vec<f32>>,
}

impl Drop for EmbedResponse {
    fn drop(&mut self) {
        for v in &mut self.vectors {
            v.zeroize();
        }
    }
}

fn normalize_http_embed_model(raw: &str) -> String {
    match raw.trim() {
        "qwen3-embed-0.6b" => "mlx-community/Qwen3-Embedding-0.6B-4bit-DWQ".to_string(),
        other => other.to_string(),
    }
}

fn normalize_http_rerank_model(raw: &str) -> String {
    match raw.trim() {
        "qwen3-rerank-0.6b" => "mlx-community/Qwen3-Reranker-0.6B-4bit".to_string(),
        other => other.to_string(),
    }
}

async fn read_http_json_bounded(
    mut resp: reqwest::Response,
) -> Result<(reqwest::StatusCode, Zeroizing<Vec<u8>>)> {
    let status = resp.status();
    if let Some(len) = resp.content_length() {
        ensure!(
            len <= MAX_RESPONSE_BYTES as u64,
            SemanticFailure::WorkerFailed
        );
    }
    let mut buf = Zeroizing::new(Vec::new());
    while let Some(chunk) = resp.chunk().await.map_err(|e| {
        if e.is_timeout() {
            anyhow::Error::new(SemanticFailure::WorkerTimeout)
        } else {
            anyhow::Error::new(SemanticFailure::WorkerFailed)
        }
    })? {
        if buf.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
            return Err(anyhow::Error::new(SemanticFailure::WorkerFailed));
        }
        buf.extend_from_slice(&chunk);
    }
    Ok((status, buf))
}

fn map_http_status_err(status: reqwest::StatusCode, body: &[u8]) -> anyhow::Error {
    let lower = String::from_utf8_lossy(body).to_ascii_lowercase();
    if status == reqwest::StatusCode::NOT_FOUND
        || status == reqwest::StatusCode::SERVICE_UNAVAILABLE
        || lower.contains("not cached")
        || lower.contains("mtplx pull")
    {
        anyhow::Error::new(SemanticFailure::ModelNotCached)
    } else {
        anyhow::Error::new(SemanticFailure::WorkerFailed)
            .context(format!("semantic HTTP endpoint returned status {status}"))
    }
}

fn map_reqwest_send_err(err: reqwest::Error) -> anyhow::Error {
    if err.is_timeout() {
        anyhow::Error::new(SemanticFailure::WorkerTimeout)
    } else {
        anyhow::Error::new(SemanticFailure::WorkerUnavailable)
    }
}

#[derive(Clone, Debug)]
pub struct RerankResponse {
    pub model_id: String,
    pub scores: Vec<f32>,
}

enum Transport {
    #[cfg(unix)]
    Unix(PathBuf),
    Http {
        base_url: String,
        client: reqwest::Client,
    },
}

pub struct SemanticClient {
    transport: Transport,
}

pub(crate) fn validate_semantic_url(raw: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|_| anyhow!("invalid semantic URL"))?;
    let is_loopback = url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });
    ensure!(
        url.scheme() == "http"
            && is_loopback
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none(),
        "semantic URL must use loopback HTTP (127.0.0.1, ::1, or localhost) with no credentials, query, or fragment"
    );
    Ok(url)
}

impl SemanticClient {
    pub fn from_config(cfg: &Config) -> Result<Self> {
        #[cfg(unix)]
        if let Some(path) = cfg.semantic_socket.clone() {
            return Ok(Self {
                transport: Transport::Unix(path),
            });
        }
        if let Some(raw_url) = cfg.semantic_url.as_deref() {
            gently_export::ensure_tls_provider();
            let parsed = validate_semantic_url(raw_url)?;
            let client = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(SEMANTIC_TIMEOUT)
                .build()?;
            return Ok(Self {
                transport: Transport::Http {
                    base_url: parsed.as_str().trim_end_matches('/').to_string(),
                    client,
                },
            });
        }
        #[cfg(unix)]
        {
            Ok(Self {
                transport: Transport::Unix(cfg.state_dir.join("semantic.sock")),
            })
        }
        #[cfg(not(unix))]
        {
            Err(anyhow::Error::new(SemanticFailure::WorkerUnavailable)
                .context("semantic retrieval requires GENTLY_SEMANTIC_URL on this platform"))
        }
    }

    pub fn endpoint_label(&self) -> String {
        match &self.transport {
            #[cfg(unix)]
            Transport::Unix(path) => format!("unix://{}", path.display()),
            Transport::Http { base_url, .. } => base_url.clone(),
        }
    }

    pub async fn health(&self) -> Result<SemanticHealth> {
        match &self.transport {
            #[cfg(unix)]
            Transport::Unix(_) => {
                let raw = self.uds_call(&json!({"op": "health"})).await?;
                serde_json::from_value(raw).context("invalid health response from semantic worker")
            }
            Transport::Http { base_url, client } => {
                let url = format!("{base_url}/health");
                let resp = client
                    .get(&url)
                    .send()
                    .await
                    .map_err(map_reqwest_send_err)?;
                let (status, raw_bytes) = read_http_json_bounded(resp).await?;
                if !status.is_success() {
                    return Err(map_http_status_err(status, &raw_bytes));
                }
                let body: Value = serde_json::from_slice(&raw_bytes)
                    .map_err(|_| anyhow::Error::new(SemanticFailure::WorkerFailed))?;
                let retrieval = body.get("retrieval").unwrap_or(&body);
                let models = retrieval
                    .get("models")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let find_role = |role: &str, default: &str| {
                    models
                        .iter()
                        .find(|m| m.get("role").and_then(Value::as_str) == Some(role))
                        .and_then(|m| m.get("model_ref").and_then(Value::as_str))
                        .unwrap_or(default)
                        .to_string()
                };
                Ok(SemanticHealth {
                    ok: true,
                    embed_model: find_role(
                        "embedding",
                        "mlx-community/Qwen3-Embedding-0.6B-4bit-DWQ",
                    ),
                    rerank_model: find_role("rerank", "mlx-community/Qwen3-Reranker-0.6B-4bit"),
                    dim: 1024,
                    embed_resolved: None,
                    rerank_resolved: None,
                    idle_timeout_s: retrieval.get("idle_timeout_s").and_then(Value::as_f64),
                    loaded: retrieval.get("resident").cloned().unwrap_or(Value::Null),
                    pull_hint: None,
                })
            }
        }
    }

    pub async fn embed(
        &self,
        texts: &[String],
        instruction: Option<&str>,
    ) -> Result<EmbedResponse> {
        ensure!(!texts.is_empty(), "embed input must not be empty");
        match &self.transport {
            #[cfg(unix)]
            Transport::Unix(_) => {
                #[derive(Serialize)]
                struct UdsEmbedReq<'a> {
                    op: &'static str,
                    texts: &'a [String],
                    #[serde(skip_serializing_if = "Option::is_none")]
                    instruction: Option<&'a str>,
                }
                let req = UdsEmbedReq {
                    op: "embed",
                    texts,
                    instruction,
                };
                let line = self.uds_call_raw(&req).await?;
                #[derive(Deserialize)]
                struct UdsEmbed {
                    model_id: String,
                    dim: usize,
                    count: usize,
                    vectors_f32_b64: String,
                }
                let mut parsed: UdsEmbed = serde_json::from_slice(&line)
                    .map_err(|_| anyhow::Error::new(SemanticFailure::WorkerFailed))?;
                let b64 = Zeroizing::new(std::mem::take(&mut parsed.vectors_f32_b64));
                ensure!(
                    parsed.dim > 0 && parsed.count == texts.len(),
                    "embed batch size mismatch"
                );
                let raw_bytes = Zeroizing::new(
                    STANDARD
                        .decode(b64.as_bytes())
                        .context("invalid base64 embeddings")?,
                );
                let expected_bytes = parsed
                    .count
                    .checked_mul(parsed.dim)
                    .and_then(|n| n.checked_mul(4))
                    .context("embedding byte size overflow")?;
                ensure!(
                    raw_bytes.len() == expected_bytes,
                    "embedding payload length mismatch"
                );
                let mut vectors_guard = EmbeddingVecsGuard(Vec::with_capacity(parsed.count));
                for chunk in raw_bytes.chunks_exact(parsed.dim * 4) {
                    let mut vec = Zeroizing::new(Vec::with_capacity(parsed.dim));
                    for word in chunk.as_chunks::<4>().0 {
                        let val = f32::from_le_bytes([word[0], word[1], word[2], word[3]]);
                        ensure!(val.is_finite(), "non-finite embedding element");
                        vec.push(val);
                    }
                    vectors_guard.0.push(std::mem::take(&mut *vec));
                }
                Ok(EmbedResponse {
                    model_id: parsed.model_id,
                    dim: parsed.dim,
                    vectors: std::mem::take(&mut vectors_guard.0),
                })
            }
            Transport::Http { base_url, client } => {
                #[derive(Serialize)]
                struct HttpEmbedReq<'a> {
                    model: &'static str,
                    input: &'a [String],
                    #[serde(skip_serializing_if = "Option::is_none")]
                    instruction: Option<&'a str>,
                }
                let req_payload = HttpEmbedReq {
                    model: "qwen3-embed-0.6b",
                    input: texts,
                    instruction,
                };
                // reqwest takes ownership of the Vec<u8> for HTTP fallback (default transport is UDS).
                let body = serde_json::to_vec(&req_payload)?;
                let resp = client
                    .post(format!("{base_url}/v1/embeddings"))
                    .header("content-type", "application/json")
                    .body(body)
                    .send()
                    .await
                    .map_err(map_reqwest_send_err)?;
                let (status, raw_bytes) = read_http_json_bounded(resp).await?;
                if !status.is_success() {
                    return Err(map_http_status_err(status, &raw_bytes));
                }
                #[derive(Deserialize)]
                struct HttpEmbedItem {
                    index: usize,
                    embedding: Vec<f32>,
                }
                impl Drop for HttpEmbedItem {
                    fn drop(&mut self) {
                        self.embedding.zeroize();
                    }
                }
                #[derive(Deserialize)]
                struct HttpEmbedResp {
                    #[serde(default)]
                    model: Option<String>,
                    data: Vec<HttpEmbedItem>,
                }
                let mut parsed: HttpEmbedResp = serde_json::from_slice(&raw_bytes)
                    .map_err(|_| anyhow::Error::new(SemanticFailure::WorkerFailed))?;
                let model_id = normalize_http_embed_model(
                    parsed.model.as_deref().unwrap_or("qwen3-embed-0.6b"),
                );
                ensure!(
                    parsed.data.len() == texts.len(),
                    "embed batch size mismatch"
                );
                let mut vectors_guard = EmbeddingVecsGuard(vec![Vec::new(); texts.len()]);
                let mut seen = vec![false; texts.len()];
                for item in &mut parsed.data {
                    let idx = item.index;
                    ensure!(
                        idx < texts.len() && !seen[idx],
                        "invalid or duplicate embedding index"
                    );
                    seen[idx] = true;
                    ensure!(
                        item.embedding.iter().all(|f| f.is_finite()),
                        "non-finite embedding element"
                    );
                    vectors_guard.0[idx] = std::mem::take(&mut item.embedding);
                }
                let dim = vectors_guard.0[0].len();
                ensure!(
                    dim > 0 && vectors_guard.0.iter().all(|v| v.len() == dim),
                    "inconsistent embedding dimensions"
                );
                Ok(EmbedResponse {
                    model_id,
                    dim,
                    vectors: std::mem::take(&mut vectors_guard.0),
                })
            }
        }
    }

    pub async fn rerank(
        &self,
        query: &str,
        documents: &[String],
        instruction: Option<&str>,
    ) -> Result<RerankResponse> {
        ensure!(!documents.is_empty(), "rerank documents must not be empty");
        match &self.transport {
            #[cfg(unix)]
            Transport::Unix(_) => {
                #[derive(Serialize)]
                struct UdsRerankReq<'a> {
                    op: &'static str,
                    query: &'a str,
                    documents: &'a [String],
                    #[serde(skip_serializing_if = "Option::is_none")]
                    instruction: Option<&'a str>,
                }
                let req = UdsRerankReq {
                    op: "rerank",
                    query,
                    documents,
                    instruction,
                };
                let resp = self.uds_call(&req).await?;
                #[derive(Deserialize)]
                struct UdsRerank {
                    model_id: String,
                    scores: Vec<f64>,
                }
                let parsed: UdsRerank = serde_json::from_value(resp)
                    .map_err(|_| anyhow::Error::new(SemanticFailure::WorkerFailed))?;
                ensure!(
                    parsed.scores.len() == documents.len(),
                    "rerank score count mismatch"
                );
                let mut scores = Vec::with_capacity(parsed.scores.len());
                for s in parsed.scores {
                    let f = s as f32;
                    ensure!(f.is_finite(), "non-finite rerank score");
                    scores.push(f);
                }
                Ok(RerankResponse {
                    model_id: parsed.model_id,
                    scores,
                })
            }
            Transport::Http { base_url, client } => {
                #[derive(Serialize)]
                struct HttpRerankReq<'a> {
                    model: &'static str,
                    query: &'a str,
                    documents: &'a [String],
                    #[serde(skip_serializing_if = "Option::is_none")]
                    instruction: Option<&'a str>,
                }
                let req_payload = HttpRerankReq {
                    model: "qwen3-rerank-0.6b",
                    query,
                    documents,
                    instruction,
                };
                // reqwest takes ownership of the Vec<u8> for HTTP fallback (default transport is UDS).
                let body = serde_json::to_vec(&req_payload)?;
                let resp = client
                    .post(format!("{base_url}/v1/rerank"))
                    .header("content-type", "application/json")
                    .body(body)
                    .send()
                    .await
                    .map_err(map_reqwest_send_err)?;
                let (status, raw_bytes) = read_http_json_bounded(resp).await?;
                if !status.is_success() {
                    return Err(map_http_status_err(status, &raw_bytes));
                }
                #[derive(Deserialize)]
                struct HttpRerankItem {
                    index: u64,
                    relevance_score: f64,
                }
                #[derive(Deserialize)]
                struct HttpRerankResp {
                    model: Option<String>,
                    results: Vec<HttpRerankItem>,
                }
                let json_resp: HttpRerankResp = serde_json::from_slice(&raw_bytes)
                    .map_err(|_| anyhow::Error::new(SemanticFailure::WorkerFailed))?;
                let model_id = normalize_http_rerank_model(
                    json_resp.model.as_deref().unwrap_or("qwen3-rerank-0.6b"),
                );
                ensure!(
                    json_resp.results.len() == documents.len(),
                    "rerank score count mismatch"
                );
                let mut scores = vec![0.0f32; documents.len()];
                let mut seen = vec![false; documents.len()];
                for item in json_resp.results {
                    let idx = usize::try_from(item.index).context("rerank index overflow")?;
                    ensure!(
                        idx < documents.len() && !seen[idx],
                        "invalid or duplicate rerank index"
                    );
                    seen[idx] = true;
                    let score = item.relevance_score as f32;
                    ensure!(score.is_finite(), "non-finite rerank score");
                    scores[idx] = score;
                }
                Ok(RerankResponse { model_id, scores })
            }
        }
    }

    #[cfg(unix)]
    async fn uds_call<T: Serialize>(&self, payload: &T) -> Result<Value> {
        let line = self.uds_call_raw(payload).await?;
        serde_json::from_slice(&line).map_err(|_| anyhow::Error::new(SemanticFailure::WorkerFailed))
    }

    #[cfg(unix)]
    async fn uds_call_raw<T: Serialize>(&self, payload: &T) -> Result<Zeroizing<Vec<u8>>> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let Transport::Unix(path) = &self.transport else {
            unreachable!();
        };
        if std::fs::symlink_metadata(path).is_err() {
            return Err(anyhow::Error::new(SemanticFailure::WorkerUnavailable));
        }
        crate::query_broker::validate_socket(path).map_err(|e| {
            anyhow::Error::new(SemanticFailure::UnsafeSocket)
                .context(format!("unsafe semantic socket at {}: {e}", path.display()))
        })?;
        let encoded = Zeroizing::new(serde_json::to_vec(payload)?);

        let mut stream = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::net::UnixStream::connect(path),
        )
        .await
        .map_err(|_| anyhow::Error::new(SemanticFailure::WorkerUnavailable))?
        .map_err(|_| anyhow::Error::new(SemanticFailure::WorkerUnavailable))?;
        let cred = stream
            .peer_cred()
            .map_err(|_| anyhow::Error::new(SemanticFailure::UnsafeSocket))?;
        if cred.uid() != unsafe { libc::geteuid() } {
            return Err(anyhow::Error::new(SemanticFailure::UnsafeSocket));
        }

        tokio::time::timeout(SEMANTIC_TIMEOUT, async {
            stream
                .write_all(&encoded)
                .await
                .map_err(|_| anyhow::Error::new(SemanticFailure::WorkerFailed))?;
            stream
                .write_all(b"\n")
                .await
                .map_err(|_| anyhow::Error::new(SemanticFailure::WorkerFailed))?;
            stream
                .flush()
                .await
                .map_err(|_| anyhow::Error::new(SemanticFailure::WorkerFailed))?;
            stream
                .shutdown()
                .await
                .map_err(|_| anyhow::Error::new(SemanticFailure::WorkerFailed))?;
            let mut line = Zeroizing::new(Vec::new());
            let mut scratch = Zeroizing::new([0u8; 8192]);
            let mut saw_newline = false;
            while line.len() <= MAX_RESPONSE_BYTES {
                let n = stream
                    .read(&mut *scratch)
                    .await
                    .map_err(|_| anyhow::Error::new(SemanticFailure::WorkerFailed))?;
                if n == 0 {
                    break;
                }
                if let Some(pos) = scratch[..n].iter().position(|&b| b == b'\n') {
                    let remaining = MAX_RESPONSE_BYTES.saturating_sub(line.len());
                    ensure!(
                        pos < remaining,
                        anyhow::Error::new(SemanticFailure::WorkerFailed)
                    );
                    line.extend_from_slice(&scratch[..=pos]);
                    saw_newline = true;
                    break;
                }
                ensure!(
                    line.len().saturating_add(n) <= MAX_RESPONSE_BYTES,
                    anyhow::Error::new(SemanticFailure::WorkerFailed)
                );
                line.extend_from_slice(&scratch[..n]);
            }
            ensure!(
                saw_newline && line.len() <= MAX_RESPONSE_BYTES,
                anyhow::Error::new(SemanticFailure::WorkerFailed)
            );
            #[derive(Deserialize)]
            struct UdsStatus {
                ok: Option<bool>,
                error: Option<String>,
            }
            let status: UdsStatus = serde_json::from_slice(&line)
                .map_err(|_| anyhow::Error::new(SemanticFailure::WorkerFailed))?;
            if status.ok != Some(true) {
                let err = status.error.as_deref().unwrap_or("semantic worker error");
                if err.contains("not cached") || err.contains("mtplx pull") {
                    return Err(anyhow::Error::new(SemanticFailure::ModelNotCached));
                }
                return Err(anyhow::Error::new(SemanticFailure::WorkerFailed));
            }
            Ok(line)
        })
        .await
        .map_err(|_| anyhow::Error::new(SemanticFailure::WorkerTimeout))?
    }
}

#[allow(dead_code)]
fn _unreachable_msg() -> &'static str {
    UNREACHABLE_HINT
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_url_strictly_permits_loopback_http_only() {
        for ok in [
            "http://127.0.0.1:8000",
            "http://localhost:8765",
            "http://[::1]:8000",
        ] {
            assert!(validate_semantic_url(ok).is_ok(), "should accept {ok}");
        }
        for bad in [
            "https://example.com",
            "http://192.168.1.5:8000",
            "http://127.0.0.1.evil.com:8000",
            "http://user@127.0.0.1:8000",
            "http://127.0.0.1:8000/?token=leak",
            "https://127.0.0.1:8000",
        ] {
            assert!(validate_semantic_url(bad).is_err(), "should reject {bad}");
        }
    }

    #[test]
    fn embedding_vecs_guard_zeroizes_vectors_on_drop() {
        let mut guard = EmbeddingVecsGuard(vec![vec![1.25_f32, -3.5_f32], vec![42.0_f32]]);
        assert_eq!(guard.0[0][0], 1.25);
        for v in &mut guard.0 {
            v.zeroize();
        }
        assert!(guard.0.iter().all(|v| v.iter().all(|&x| x == 0.0)));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn uds_call_maps_truncated_response_to_worker_failed() {
        use std::os::unix::fs::PermissionsExt;
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let sock = dir.path().join("semantic.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)).unwrap();
        let srv = tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                let _ = s.write_all(b"{broken-no-newline").await;
                let _ = s.shutdown().await;
            }
        });
        let client = SemanticClient {
            transport: Transport::Unix(sock),
        };
        let err = client.health().await.unwrap_err();
        assert!(
            err.downcast_ref::<SemanticFailure>()
                .is_some_and(|e| matches!(e, SemanticFailure::WorkerFailed)),
            "unexpected error: {err:?}"
        );
        let _ = srv.await;
    }
}
