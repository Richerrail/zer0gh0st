use once_cell::sync::Lazy;
use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::{Response, StatusCode};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Shared HTTP client with connection pooling, keep-alive, and reasonable timeouts.
pub static HTTP_CLIENT: Lazy<reqwest::Client> = Lazy::new(|| {
    reqwest::Client::builder()
        .pool_max_idle_per_host(10)
        .pool_idle_timeout(Duration::from_secs(90))
        .timeout(Duration::from_secs(180))
        .build()
        .expect("failed to build shared reqwest client")
});

/// Client **bloquant**, pour les modules qui tournent hors runtime asynchrone
/// (`zer0 0cg`, `zer0 bintime`). Même politique que `HTTP_CLIENT`, mais sans
/// runtime : `reqwest::blocking` s'interdit d'être appelé depuis un runtime,
/// donc c'est ce client qu'utilise le mode standalone.
pub static BLOCKING_CLIENT: Lazy<reqwest::blocking::Client> = Lazy::new(|| {
    reqwest::blocking::Client::builder()
        .pool_max_idle_per_host(2)
        .pool_idle_timeout(Duration::from_secs(60))
        .timeout(Duration::from_secs(20))
        .user_agent(concat!("zer0gh0st/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("failed to build shared blocking reqwest client")
});

/// Politique de retry pour les appels HTTP idempotents (embeddings, sondes).
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Nombre de tentatives **après** la première requête.
    pub max_retries: u32,
    pub base: Duration,
    pub max: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_retries: 3,
            base: Duration::from_millis(500),
            max: Duration::from_secs(8),
        }
    }
}

fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_MANY_REQUESTS
        || status.is_server_error()
}

fn retry_after_from(headers: &HeaderMap) -> Option<Duration> {
    headers
        .get(RETRY_AFTER)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

fn backoff(attempt: u32, policy: &RetryPolicy) -> Duration {
    let factor = 1u32 << attempt.min(10);
    policy.base.saturating_mul(factor).min(policy.max)
}

fn retry_delay(attempt: u32, policy: &RetryPolicy, headers: Option<&HeaderMap>) -> Duration {
    let base = headers
        .and_then(retry_after_from)
        .unwrap_or_else(|| backoff(attempt, policy))
        .min(policy.max);
    // Jitter borné (0..250 ms) pour éviter des salves synchronisées.
    let jitter = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_millis() % 250)
        .unwrap_or(0);
    (base + Duration::from_millis(jitter as u64)).min(policy.max)
}

/// Envoie une requête en réessayant les erreurs **transitoires** :
/// 408, 429, 5xx, timeouts et erreurs de connexion.
///
/// Les erreurs permanentes (400, 401, 403, 404, 413, 422…) sont renvoyées
/// immédiatement. `Retry-After` est honoré (secondes entières), avec un
/// backoff exponentiel borné en secours.
pub async fn send_with_retry(
    req_builder: impl FnMut() -> reqwest::RequestBuilder,
    max_retries: u32,
) -> Result<Response, reqwest::Error> {
    let policy = RetryPolicy {
        max_retries,
        ..RetryPolicy::default()
    };
    send_with_retry_policy(req_builder, policy).await
}

async fn send_with_retry_policy(
    mut req_builder: impl FnMut() -> reqwest::RequestBuilder,
    policy: RetryPolicy,
) -> Result<Response, reqwest::Error> {
    let mut attempt = 0u32;
    loop {
        let req = req_builder();
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) if attempt < policy.max_retries && (e.is_timeout() || e.is_connect()) => {
                let delay = retry_delay(attempt, &policy, None);
                crate::logging::log_warn(
                    "http_retry",
                    serde_json::json!({
                        "attempt": attempt + 1,
                        "delay_ms": delay.as_millis(),
                        "error": e.to_string(),
                    }),
                );
                tokio::time::sleep(delay).await;
                attempt += 1;
                continue;
            }
            Err(e) => return Err(e),
        };

        if is_retryable_status(resp.status()) && attempt < policy.max_retries {
            let delay = retry_delay(attempt, &policy, Some(resp.headers()));
            crate::logging::log_warn(
                "http_retry",
                serde_json::json!({
                    "attempt": attempt + 1,
                    "status": resp.status().as_u16(),
                    "delay_ms": delay.as_millis(),
                }),
            );
            drop(resp);
            tokio::time::sleep(delay).await;
            attempt += 1;
            continue;
        }

        return Ok(resp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn client_is_shared() {
        let _ = &*HTTP_CLIENT;
    }

    #[test]
    fn retryable_statuses_are_transient_only() {
        assert!(is_retryable_status(StatusCode::TOO_MANY_REQUESTS));
        assert!(is_retryable_status(StatusCode::REQUEST_TIMEOUT));
        assert!(is_retryable_status(StatusCode::INTERNAL_SERVER_ERROR));
        assert!(is_retryable_status(StatusCode::BAD_GATEWAY));
        assert!(is_retryable_status(StatusCode::SERVICE_UNAVAILABLE));
        assert!(!is_retryable_status(StatusCode::BAD_REQUEST));
        assert!(!is_retryable_status(StatusCode::UNAUTHORIZED));
        assert!(!is_retryable_status(StatusCode::FORBIDDEN));
        assert!(!is_retryable_status(StatusCode::NOT_FOUND));
        assert!(!is_retryable_status(StatusCode::PAYLOAD_TOO_LARGE));
    }

    #[test]
    fn retry_after_header_is_parsed() {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, "2".parse().unwrap());
        assert_eq!(retry_after_from(&headers), Some(Duration::from_secs(2)));
        headers.insert(RETRY_AFTER, "not-a-number".parse().unwrap());
        assert_eq!(retry_after_from(&headers), None);
    }

    #[tokio::test]
    async fn retries_transient_errors_until_success() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for i in 0..3 {
                let (mut socket, _) = listener.accept().unwrap();
                let mut buf = [0u8; 1024];
                let _ = socket.read(&mut buf);
                let (status, body) = if i < 2 {
                    ("500 Internal Server Error", "busy")
                } else {
                    ("200 OK", "{\"ok\":true}")
                };
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).unwrap();
            }
        });

        let policy = RetryPolicy {
            max_retries: 2,
            base: Duration::from_millis(5),
            max: Duration::from_millis(20),
        };
        let resp = send_with_retry_policy(|| HTTP_CLIENT.get(format!("http://{addr}/")), policy)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn does_not_retry_permanent_errors() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf);
            let body = "bad request";
            let response = format!(
                "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).unwrap();
        });

        let policy = RetryPolicy {
            max_retries: 3,
            base: Duration::from_millis(5),
            max: Duration::from_millis(20),
        };
        let resp = send_with_retry_policy(|| HTTP_CLIENT.get(format!("http://{addr}/")), policy)
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        server.join().unwrap();
    }
}
