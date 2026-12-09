//! OpenAI-compatible proxy (`/v1/chat/completions`).
//!
//! Agents never hold provider keys: every request arrives with a
//! capability-scoped run token and leaves with an upstream account key
//! chosen by the pool. The router scans every outbound request for
//! secret patterns and blocks matches before any provider call (spec §8).

use std::collections::HashSet;
use std::sync::Arc;

use chrono::Utc;
use serde_json::{json, Value};

use factory_domain::{secrets, AgentRole, RunTokenInfo, Size, UsageRecord};

use crate::ledger::Ledger;
use crate::pool::{Pool, TierKey};

#[derive(Debug, thiserror::Error)]
pub enum RouterError {
    #[error("secret pattern detected in outbound request; blocked before provider call")]
    SecretBlocked,
    #[error("no available account for tier")]
    NoAccountAvailable,
    #[error("provider error {status}: {body}")]
    Provider { status: u16, body: String },
    #[error("transport error: {0}")]
    Transport(String),
}

pub struct Router {
    pub pool: Arc<Pool>,
    pub ledger: Arc<Ledger>,
    client: reqwest::Client,
    /// model -> (cost per 1k input tokens, cost per 1k output tokens), USD.
    prices: std::collections::HashMap<String, (f64, f64)>,
}

impl Router {
    pub fn new(pool: Arc<Pool>, ledger: Arc<Ledger>) -> Self {
        Router {
            pool,
            ledger,
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(120))
                .build()
                .unwrap_or_default(),
            prices: std::collections::HashMap::new(),
        }
    }

    pub fn set_price(&mut self, model: impl Into<String>, input_per_1k: f64, output_per_1k: f64) {
        self.prices.insert(model.into(), (input_per_1k, output_per_1k));
    }

    fn cost(&self, model: &str, input: u64, output: u64) -> f64 {
        match self.prices.get(model) {
            Some((pin, pout)) => (input as f64 / 1000.0) * pin + (output as f64 / 1000.0) * pout,
            None => 0.0,
        }
    }

    /// Forward a chat completion request through the tier fallback chain.
    ///
    /// 1. Scan the whole outbound payload for secret patterns; block on hit.
    /// 2. Pick accounts from the (role,size) chain, skipping cooldowns.
    /// 3. On 429/5xx the pool cools the account down and we fall through
    ///    to the next chain entry — agents never see provider errors.
    /// 4. On success, record token usage + cost in the ledger.
    pub async fn chat_completions(
        &self,
        token: &RunTokenInfo,
        size: Size,
        mut body: Value,
    ) -> Result<Value, RouterError> {
        // Secret scan of everything that would leave the host.
        let serialized = serde_json::to_string(&body).unwrap_or_default();
        if secrets::contains_secret(&serialized) {
            return Err(RouterError::SecretBlocked);
        }

        let tier: TierKey = (token.role.clone(), size);
        let mut tried: HashSet<String> = HashSet::new();
        let max_attempts = 4usize;

        for _ in 0..max_attempts {
            let now = Utc::now();
            let (account_id, model) = match self.pool.pick(&tier, &tried, now) {
                Some(v) => v,
                None => return Err(RouterError::NoAccountAvailable),
            };
            tried.insert(account_id.clone());
            let account = match self.pool.get(&account_id) {
                Some(a) => a,
                None => continue,
            };

            body["model"] = json!(model);
            let url = completions_url(&account.endpoint);
            let resp = self
                .client
                .post(&url)
                .bearer_auth(&account.api_key)
                .json(&body)
                .send()
                .await;

            let resp = match resp {
                Ok(r) => r,
                Err(_e) => {
                    self.pool.mark_failure(&account_id, 599, Utc::now());
                    continue;
                }
            };

            let status = resp.status().as_u16();
            let text = resp.text().await.unwrap_or_default();

            if status == 429 || (500..=599).contains(&status) {
                self.pool.mark_failure(&account_id, status, Utc::now());
                continue;
            }
            if !(200..300).contains(&status) {
                // Client errors (400 etc.) are the caller's fault, not the account's.
                return Err(RouterError::Provider { status, body: text });
            }

            self.pool.mark_success(&account_id, Utc::now());
            let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
            let (input_tokens, output_tokens) = parse_usage(&parsed);
            let cost = self.cost(&model, input_tokens, output_tokens);
            self.ledger.record(UsageRecord {
                run_id: token.run_id.clone(),
                ticket_id: token.ticket_id.clone(),
                account_id: account_id.clone(),
                model: model.clone(),
                input_tokens,
                output_tokens,
                cost,
                timestamp: Utc::now(),
            });
            return Ok(parsed);
        }

        Err(RouterError::NoAccountAvailable)
    }
}

fn completions_url(endpoint: &str) -> String {
    let base = endpoint.trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{base}/chat/completions")
    } else if base.ends_with("/chat/completions") {
        base.to_string()
    } else {
        format!("{base}/v1/chat/completions")
    }
}

fn parse_usage(body: &Value) -> (u64, u64) {
    let usage = body.get("usage");
    let get = |keys: &[&str]| -> u64 {
        usage
            .and_then(|u| keys.iter().find_map(|k| u.get(*k)).and_then(|v| v.as_u64()))
            .unwrap_or(0)
    };
    (
        get(&["prompt_tokens", "input_tokens"]),
        get(&["completion_tokens", "output_tokens"]),
    )
}

/// Role the router uses for a run token. PM is host-side (no container),
/// but still routes through the pool for consistency.
pub fn role_of(token: &RunTokenInfo) -> AgentRole {
    token.role.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pool::PoolAccount;
    use factory_domain::AgentRole;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Minimal mock OpenAI-compatible server on an ephemeral port.
    /// Returns (base_url, request_count, received_bodies).
    fn start_mock(status: u16, response_body: String) -> (String, Arc<AtomicUsize>, Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let bodies = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let (c2, b2) = (count.clone(), bodies.clone());
        std::thread::spawn(move || loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let c3 = c2.clone();
                    let b3 = b2.clone();
                    let body_resp = response_body.clone();
                    std::thread::spawn(move || {
                        let mut buf = vec![0u8; 65536];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]).to_string();
                        b3.lock().unwrap().push(req);
                        c3.fetch_add(1, Ordering::SeqCst);
                        let status_text = if status == 200 { "OK" } else { "Error" };
                        let resp = format!(
                            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            status,
                            status_text,
                            body_resp.len(),
                            body_resp
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    });
                }
                Err(_) => break,
            }
        });
        (format!("http://{}", addr), count, bodies)
    }

    fn token() -> RunTokenInfo {
        RunTokenInfo {
            run_id: "run-1".into(),
            role: AgentRole::Dev,
            ticket_id: "t-1".into(),
            capabilities: vec!["run:progress".into()],
        }
    }

    fn chat_body(content: &str) -> Value {
        json!({
            "messages": [{"role": "user", "content": content}],
            "max_tokens": 16
        })
    }

    #[tokio::test]
    async fn secret_blocked_before_provider_call() {
        let (url, count, _bodies) = start_mock(200, "{}".into());
        let pool = Arc::new(Pool::new());
        pool.add_account(PoolAccount::new("a1", "mock", &url, "k"));
        pool.set_chain((AgentRole::Dev, Size::M), vec![("a1".into(), "m1".into())]);
        let router = Router::new(pool, Arc::new(Ledger::new()));

        let err = router
            .chat_completions(&token(), Size::M, chat_body("api_key = \"sk-1234567890abcdefghijklmnopqrst\""))
            .await
            .unwrap_err();
        assert!(matches!(err, RouterError::SecretBlocked));
        // Give any (buggy) request a moment to land, then prove none did.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert_eq!(count.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn falls_back_to_next_account_on_500() {
        let ok_body = json!({
            "choices": [{"message": {"role": "assistant", "content": "hi"}}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 7}
        })
        .to_string();
        let (bad_url, _c1, _b1) = start_mock(500, "boom".into());
        let (good_url, good_count, _b2) = start_mock(200, ok_body);
        let pool = Arc::new(Pool::new());
        pool.add_account(PoolAccount::new("bad", "bad", &bad_url, "k1"));
        pool.add_account(PoolAccount::new("good", "good", &good_url, "k2"));
        pool.set_chain(
            (AgentRole::Dev, Size::M),
            vec![("bad".into(), "m-bad".into()), ("good".into(), "m-good".into())],
        );
        let ledger = Arc::new(Ledger::new());
        let router = Router::new(pool, ledger.clone());

        let resp = router.chat_completions(&token(), Size::M, chat_body("hello")).await.unwrap();
        assert_eq!(resp["choices"][0]["message"]["content"], "hi");
        assert_eq!(good_count.load(Ordering::SeqCst), 1);
        let recs = ledger.for_run("run-1");
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].account_id, "good");
        assert_eq!(recs[0].input_tokens, 11);
        assert_eq!(recs[0].output_tokens, 7);
    }
}
