//! Shared CLI-first fallback policy and raw-endpoint HTTP helpers.

use crate::provider::Limited;
use jiff::civil::DateTime;
use jiff::fmt::rfc2822;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue, RETRY_AFTER};
use reqwest::{Client, Method, StatusCode, redirect};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::fmt;
use std::future::Future;
use std::time::Duration;

pub const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
pub const MAX_BODY_BYTES: usize = 1024 * 1024;

/// Why the CLI could not return a usage reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliFailure {
    /// Missing answer, timeout, error, or unknown request: the raw endpoint may help.
    Retryable(String),
    /// Signed out, API-key account, or login changed: never fall back to the raw endpoint.
    Final(String),
}

impl CliFailure {
    pub fn message(&self) -> &str {
        match self {
            Self::Retryable(msg) | Self::Final(msg) => msg,
        }
    }
}

/// Failure from a provider's raw usage endpoint. Errors never carry tokens, bodies, or accounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawError {
    Limited(Limited, String),
    Other(String),
}

/// Error returned by [`cli_then_raw`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallbackError {
    Cli(String),
    Both {
        cli: String,
        raw: String,
        limited: Option<Limited>,
    },
}

impl FallbackError {
    pub fn limited(&self) -> Option<Limited> {
        match self {
            Self::Cli(_) => None,
            Self::Both { limited, .. } => *limited,
        }
    }
}

impl fmt::Display for FallbackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cli(cli) => f.write_str(cli),
            Self::Both { cli, raw, .. } => write!(f, "{cli}; {raw}"),
        }
    }
}

/// Ask the CLI first. Only a retryable CLI failure tries `raw`, and only when `allow_raw` is true.
pub async fn cli_then_raw<T, C, R, RFut>(
    allow_raw: bool,
    cli: C,
    raw: R,
) -> Result<T, FallbackError>
where
    C: Future<Output = Result<T, CliFailure>>,
    R: FnOnce() -> RFut,
    RFut: Future<Output = Result<T, RawError>>,
{
    let cli_err = match cli.await {
        Ok(value) => return Ok(value),
        Err(CliFailure::Final(err)) => return Err(FallbackError::Cli(err)),
        Err(CliFailure::Retryable(err)) if !allow_raw => return Err(FallbackError::Cli(err)),
        Err(CliFailure::Retryable(err)) => err,
    };
    match raw().await {
        Ok(value) => Ok(value),
        Err(RawError::Limited(limit, err)) => Err(FallbackError::Both {
            cli: cli_err,
            raw: err,
            limited: Some(limit),
        }),
        Err(RawError::Other(err)) => Err(FallbackError::Both {
            cli: cli_err,
            raw: err,
            limited: None,
        }),
    }
}

/// Build an HTTP client with the shared timeout and no redirects.
pub fn http_client() -> Result<Client, RawError> {
    http_client_with_timeout(HTTP_TIMEOUT)
}

fn http_client_with_timeout(timeout: Duration) -> Result<Client, RawError> {
    Client::builder()
        .timeout(timeout)
        .redirect(redirect::Policy::none())
        .build()
        .map_err(|_| RawError::Other("create HTTP client".into()))
}

/// Perform an HTTP GET against a raw usage endpoint. `label` must not contain secrets or accounts.
pub async fn get(url: &str, label: &str, headers: &[(&str, &str)]) -> Result<Vec<u8>, RawError> {
    send(
        &http_client()?,
        Method::GET,
        url,
        label,
        headers,
        None,
        MAX_BODY_BYTES,
    )
    .await
}

/// Perform an HTTP POST with a JSON body against a raw usage endpoint.
pub async fn post_json(
    url: &str,
    label: &str,
    headers: &[(&str, &str)],
    body: &Value,
) -> Result<Vec<u8>, RawError> {
    let bytes = serde_json::to_vec(body)
        .map_err(|_| RawError::Other(format!("POST {label}: encode request")))?;
    send(
        &http_client()?,
        Method::POST,
        url,
        label,
        headers,
        Some(bytes),
        MAX_BODY_BYTES,
    )
    .await
}

/// Decode JSON without quoting the response body in errors.
pub fn parse_json<T: DeserializeOwned>(bytes: &[u8], label: &str) -> Result<T, RawError> {
    serde_json::from_slice(bytes).map_err(|_| RawError::Other(format!("{label}: invalid response")))
}

async fn send(
    client: &Client,
    method: Method,
    url: &str,
    label: &str,
    headers: &[(&str, &str)],
    body: Option<Vec<u8>>,
    max_bytes: usize,
) -> Result<Vec<u8>, RawError> {
    let mut req = client.request(method.clone(), url);
    if let Some(bytes) = body {
        req = req.header(CONTENT_TYPE, "application/json").body(bytes);
    }
    for (name, value) in headers {
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| RawError::Other(format!("{method} {label}: invalid header")))?;
        let mut value = HeaderValue::from_str(value)
            .map_err(|_| RawError::Other(format!("{method} {label}: invalid header")))?;
        value.set_sensitive(true);
        req = req.header(name, value);
    }
    let mut resp = req
        .send()
        .await
        .map_err(|e| send_error(&method, label, &e))?;
    let status = resp.status();
    if status == StatusCode::TOO_MANY_REQUESTS {
        let limited = parse_limited(resp.headers(), Timestamp::now());
        return Err(RawError::Limited(
            limited,
            format!("{method} {label} returned HTTP {status}"),
        ));
    }
    if !status.is_success() {
        return Err(RawError::Other(format!(
            "{method} {label} returned HTTP {status}"
        )));
    }
    if resp
        .content_length()
        .is_some_and(|len| len > max_bytes as u64)
    {
        return Err(RawError::Other(format!(
            "{method} {label}: response too large"
        )));
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| send_error(&method, label, &e))?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(RawError::Other(format!(
                "{method} {label}: response too large"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn send_error(method: &Method, label: &str, err: &reqwest::Error) -> RawError {
    let why = if err.is_timeout() {
        "timed out"
    } else if err.is_redirect() {
        "redirect refused"
    } else if err.is_connect() {
        "could not connect"
    } else {
        "request failed"
    };
    RawError::Other(format!("{method} {label}: {why}"))
}

/// Parse `Retry-After` and common rate-limit headers from an HTTP 429 response.
pub fn parse_limited(headers: &HeaderMap, now: Timestamp) -> Limited {
    let retry_after =
        header_str(headers, RETRY_AFTER.as_str()).and_then(|raw| parse_retry_after(raw, now));
    let request_limit = first_u32(
        headers,
        &[
            "anthropic-ratelimit-requests-limit",
            "x-ratelimit-limit-requests",
            "x-ratelimit-limit",
            "ratelimit-limit",
        ],
    );
    let requests_remaining = first_u32(
        headers,
        &[
            "anthropic-ratelimit-requests-remaining",
            "x-ratelimit-remaining-requests",
            "x-ratelimit-remaining",
            "ratelimit-remaining",
        ],
    );
    let requests_reset = [
        "anthropic-ratelimit-requests-reset",
        "x-ratelimit-reset-requests",
        "x-ratelimit-reset",
        "ratelimit-reset",
    ]
    .into_iter()
    .find_map(|name| header_str(headers, name).and_then(|raw| parse_reset(raw, now)));
    Limited {
        retry_after,
        request_limit,
        requests_remaining,
        requests_reset,
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get(name)?
        .to_str()
        .ok()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn first_u32(headers: &HeaderMap, names: &[&str]) -> Option<u32> {
    names
        .iter()
        .find_map(|name| header_str(headers, name)?.parse::<u32>().ok())
}

fn parse_retry_after(raw: &str, now: Timestamp) -> Option<SignedDuration> {
    if raw.bytes().all(|b| b.is_ascii_digit()) {
        let secs = raw.parse::<u64>().unwrap_or(u64::MAX).min(i64::MAX as u64);
        return Some(SignedDuration::from_secs(secs as i64));
    }
    let ts = parse_http_date(raw)?;
    Some(ts.duration_since(now).max(SignedDuration::ZERO))
}

fn parse_http_date(raw: &str) -> Option<Timestamp> {
    if let Ok(zoned) = rfc2822::parse(raw) {
        return Some(zoned.timestamp());
    }
    for fmt in ["%A, %d-%b-%y %H:%M:%S GMT", "%a %b %e %H:%M:%S %Y"] {
        if let Ok(dt) = DateTime::strptime(fmt, raw)
            && let Ok(zoned) = dt.to_zoned(TimeZone::UTC)
        {
            return Some(zoned.timestamp());
        }
    }
    None
}

fn parse_reset(raw: &str, now: Timestamp) -> Option<Timestamp> {
    if let Ok(ts) = raw.parse::<Timestamp>() {
        return Some(ts);
    }
    if raw.bytes().all(|b| b.is_ascii_digit()) {
        let value = raw.parse::<i64>().ok()?;
        return if value >= 1_000_000_000 {
            Timestamp::from_second(value).ok()
        } else {
            now.checked_add(SignedDuration::from_secs(value)).ok()
        };
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn serve_once(response: String) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let Ok(Ok((mut stream, _))) =
                tokio::time::timeout(Duration::from_secs(2), listener.accept()).await
            else {
                return String::new();
            };
            let mut req = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let Ok(Ok(n)) =
                    tokio::time::timeout(Duration::from_secs(1), stream.read(&mut buf)).await
                else {
                    break;
                };
                if n == 0 {
                    break;
                }
                req.extend_from_slice(&buf[..n]);
                if let Some(end) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                    let body_start = end + 4;
                    let head = String::from_utf8_lossy(&req[..end]);
                    let len = head
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if req.len() >= body_start + len {
                        break;
                    }
                }
            }
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
            String::from_utf8_lossy(&req).into_owned()
        });
        (format!("http://{addr}"), task)
    }

    #[tokio::test]
    async fn policy_only_calls_raw_for_retryable_cli_failure_when_allowed() {
        let called = Arc::new(AtomicBool::new(false));
        let mark = || {
            let called = Arc::clone(&called);
            async move {
                called.store(true, Ordering::SeqCst);
                Ok(2)
            }
        };

        assert_eq!(cli_then_raw(true, async { Ok(1) }, mark).await, Ok(1));
        assert!(!called.load(Ordering::SeqCst));

        for err in [
            CliFailure::Final("signed out".into()),
            CliFailure::Final("api key".into()),
            CliFailure::Final("login changed".into()),
        ] {
            let res = cli_then_raw::<i32, _, _, _>(true, async { Err(err.clone()) }, mark).await;
            assert_eq!(res, Err(FallbackError::Cli(err.message().into())));
            assert!(!called.load(Ordering::SeqCst));
        }

        let res = cli_then_raw::<i32, _, _, _>(
            false,
            async { Err(CliFailure::Retryable("timeout".into())) },
            mark,
        )
        .await;
        assert_eq!(res, Err(FallbackError::Cli("timeout".into())));
        assert!(!called.load(Ordering::SeqCst));

        let res = cli_then_raw(
            true,
            async { Err(CliFailure::Retryable("missing answer".into())) },
            mark,
        )
        .await;
        assert_eq!(res, Ok(2));
        assert!(called.load(Ordering::SeqCst));

        let res = cli_then_raw::<i32, _, _, _>(
            true,
            async { Err(CliFailure::Retryable("cli failed".into())) },
            || async { Err(RawError::Other("raw failed".into())) },
        )
        .await;
        let err = res.unwrap_err();
        assert_eq!(err.to_string(), "cli failed; raw failed");
        assert_eq!(err.limited(), None);

        let limit = Limited {
            retry_after: Some(SignedDuration::from_secs(90)),
            ..Default::default()
        };
        let res = cli_then_raw::<i32, _, _, _>(
            true,
            async { Err(CliFailure::Retryable("cli timeout".into())) },
            || async {
                Err(RawError::Limited(
                    limit,
                    "GET test returned HTTP 429 Too Many Requests".into(),
                ))
            },
        )
        .await;
        let err = res.unwrap_err();
        assert_eq!(
            err.to_string(),
            "cli timeout; GET test returned HTTP 429 Too Many Requests"
        );
        assert_eq!(err.limited(), Some(limit));
    }

    #[test]
    fn parses_retry_after_and_rate_limit_headers() {
        let now: Timestamp = "2026-12-29T10:00:00Z".parse().unwrap();
        let headers = |pairs: &[(&str, &str)]| {
            let mut map = HeaderMap::new();
            for (k, v) in pairs {
                map.insert(
                    HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    HeaderValue::from_str(v).unwrap(),
                );
            }
            map
        };

        let anthropic = parse_limited(
            &headers(&[
                ("retry-after", "120"),
                ("anthropic-ratelimit-requests-limit", "50"),
                ("anthropic-ratelimit-requests-remaining", "0"),
                ("anthropic-ratelimit-requests-reset", "2026-12-29T10:15:00Z"),
            ]),
            now,
        );
        assert_eq!(
            anthropic,
            Limited {
                retry_after: Some(SignedDuration::from_secs(120)),
                request_limit: Some(50),
                requests_remaining: Some(0),
                requests_reset: Some("2026-12-29T10:15:00Z".parse().unwrap()),
            }
        );

        let generic = parse_limited(
            &headers(&[
                ("retry-after", "Tue, 29 Dec 2026 10:05:30 GMT"),
                ("x-ratelimit-limit-requests", "10"),
                ("x-ratelimit-remaining-requests", "2"),
                ("x-ratelimit-reset", "1798539000"),
            ]),
            now,
        );
        assert_eq!(generic.retry_after, Some(SignedDuration::from_secs(330)));
        assert_eq!(generic.request_limit, Some(10));
        assert_eq!(generic.requests_remaining, Some(2));
        assert_eq!(
            generic.requests_reset,
            Some(Timestamp::from_second(1798539000).unwrap())
        );

        let delta_reset = parse_limited(
            &headers(&[("retry-after", "0"), ("ratelimit-reset", "45")]),
            now,
        );
        assert_eq!(delta_reset.retry_after, Some(SignedDuration::ZERO));
        assert_eq!(
            delta_reset.requests_reset,
            Some(now + SignedDuration::from_secs(45))
        );

        let rfc850 = parse_limited(
            &headers(&[("retry-after", "Tuesday, 29-Dec-26 10:02:00 GMT")]),
            now,
        );
        assert_eq!(rfc850.retry_after, Some(SignedDuration::from_secs(120)));

        let asctime = parse_limited(
            &headers(&[("retry-after", "Tue Dec 29 10:03:00 2026")]),
            now,
        );
        assert_eq!(asctime.retry_after, Some(SignedDuration::from_secs(180)));

        let past = parse_limited(
            &headers(&[("retry-after", "Tue, 29 Dec 2026 09:59:00 GMT")]),
            now,
        );
        assert_eq!(past.retry_after, Some(SignedDuration::ZERO));

        let huge = parse_limited(
            &headers(&[("retry-after", "9999999999999999999999999")]),
            now,
        );
        assert_eq!(huge.retry_after, Some(SignedDuration::from_secs(i64::MAX)));

        let invalid = parse_limited(
            &headers(&[
                ("retry-after", "soon"),
                ("x-ratelimit-limit", "-1"),
                ("x-ratelimit-reset", "later"),
            ]),
            now,
        );
        assert_eq!(invalid, Limited::default());
    }

    #[tokio::test]
    async fn loopback_get_post_and_safe_errors() {
        let secret = "sk-secret-token";
        let account = "alice@example.com";

        let (url, task) = serve_once(
            "HTTP/1.1 200 OK\r\nContent-Length: 9\r\nConnection: close\r\n\r\n{\"ok\":1}\n".into(),
        )
        .await;
        let body = get(
            &url,
            "test usage",
            &[("Authorization", &format!("Bearer {secret}"))],
        )
        .await
        .unwrap();
        let req = task.await.unwrap();
        assert!(req.starts_with("GET / HTTP/1.1"));
        assert!(
            req.to_ascii_lowercase()
                .contains(&format!("authorization: bearer {secret}"))
        );
        assert_eq!(
            parse_json::<Value>(&body, "test usage").unwrap(),
            serde_json::json!({"ok": 1})
        );

        let (url, task) = serve_once(
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".into(),
        )
        .await;
        let bytes = post_json(
            &url,
            "test usage",
            &[("Authorization", &format!("Bearer {secret}"))],
            &serde_json::json!({"hello": "world"}),
        )
        .await
        .unwrap();
        let req = task.await.unwrap();
        assert!(req.starts_with("POST / HTTP/1.1"));
        assert!(
            req.to_ascii_lowercase()
                .contains("content-type: application/json")
        );
        assert!(req.contains("{\"hello\":\"world\"}"));
        assert_eq!(bytes, b"{}");

        let bad_json = parse_json::<Value>(
            format!("{{secret:{secret} account:{account}").as_bytes(),
            "test usage",
        )
        .unwrap_err();
        assert_eq!(
            bad_json,
            RawError::Other("test usage: invalid response".into())
        );

        let bad_header = get(
            "http://127.0.0.1:1",
            "test usage",
            &[("Authorization", &format!("bad\n{secret}"))],
        )
        .await
        .unwrap_err();
        assert_eq!(
            bad_header,
            RawError::Other("GET test usage: invalid header".into())
        );

        let (url, task) = serve_once(format!(
            "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{secret} {account}",
            secret.len() + account.len() + 1
        ))
        .await;
        let err = get(
            &format!("{url}/?token={secret}&account={account}"),
            "test usage",
            &[],
        )
        .await
        .unwrap_err();
        let _ = task.await;
        let RawError::Other(msg) = err else {
            panic!("expected Other, got {err:?}");
        };
        assert_eq!(
            msg,
            "GET test usage returned HTTP 500 Internal Server Error"
        );
        assert!(!msg.contains(secret) && !msg.contains(account));
    }

    #[tokio::test]
    async fn loopback_429_redirects_size_limit_and_timeout() {
        let secret = "secret-body-token";
        let account = "acct-name";
        let (url, task) = serve_once(format!(
            "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 90\r\n\
             anthropic-ratelimit-requests-limit: 12\r\n\
             anthropic-ratelimit-requests-remaining: 0\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{secret} {account}",
            secret.len() + account.len() + 1
        ))
        .await;
        let err = get(&url, "test usage", &[]).await.unwrap_err();
        let _ = task.await;
        let RawError::Limited(limit, msg) = err else {
            panic!("expected Limited, got {err:?}");
        };
        assert_eq!(limit.retry_after, Some(SignedDuration::from_secs(90)));
        assert_eq!(limit.request_limit, Some(12));
        assert_eq!(limit.requests_remaining, Some(0));
        assert_eq!(msg, "GET test usage returned HTTP 429 Too Many Requests");
        assert!(!msg.contains(secret) && !msg.contains(account));

        // Redirects are never followed.
        let target_hit = Arc::new(AtomicBool::new(false));
        let target_hit_clone = Arc::clone(&target_hit);
        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_task = tokio::spawn(async move {
            if let Ok((mut s, _)) =
                tokio::time::timeout(Duration::from_millis(200), target_listener.accept())
                    .await
                    .unwrap_or(Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "none",
                    )))
            {
                target_hit_clone.store(true, Ordering::SeqCst);
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
            }
        });
        let (redir_url, redir_task) = serve_once(format!(
            "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/steal?t={secret}\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        ))
        .await;
        let err = get(&redir_url, "test usage", &[]).await.unwrap_err();
        let _ = redir_task.await;
        let _ = target_task.await;
        assert!(!target_hit.load(Ordering::SeqCst));
        assert_eq!(
            err,
            RawError::Other("GET test usage returned HTTP 302 Found".into())
        );

        // Oversized Content-Length is rejected.
        let (url, task) = serve_once(
            "HTTP/1.1 200 OK\r\nContent-Length: 2048\r\nConnection: close\r\n\r\n".into(),
        )
        .await;
        let err = send(
            &http_client().unwrap(),
            Method::GET,
            &url,
            "test usage",
            &[],
            None,
            64,
        )
        .await
        .unwrap_err();
        let _ = task.await;
        assert_eq!(
            err,
            RawError::Other("GET test usage: response too large".into())
        );

        // Oversized chunked body without Content-Length is rejected.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let task = tokio::spawn(async move {
            let Ok(Ok((mut stream, _))) =
                tokio::time::timeout(Duration::from_secs(2), listener.accept()).await
            else {
                return;
            };
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf).await;
            let _ = stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await;
            for _ in 0..4 {
                hits_clone.fetch_add(1, Ordering::SeqCst);
                if stream
                    .write_all(b"20\r\n0123456789abcdef0123456789abcdef\r\n")
                    .await
                    .is_err()
                {
                    break;
                }
            }
            let _ = stream.write_all(b"0\r\n\r\n").await;
        });
        let err = send(
            &http_client().unwrap(),
            Method::GET,
            &format!("http://{addr}"),
            "test usage",
            &[],
            None,
            64,
        )
        .await
        .unwrap_err();
        let _ = task.await;
        assert_eq!(
            err,
            RawError::Other("GET test usage: response too large".into())
        );

        // Timeout reports a safe message without URL details.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let Ok(Ok((_stream, _))) =
                tokio::time::timeout(Duration::from_secs(2), listener.accept()).await
            else {
                return;
            };
            tokio::time::sleep(Duration::from_millis(400)).await;
        });
        let fast = http_client_with_timeout(Duration::from_millis(100)).unwrap();
        let err = send(
            &fast,
            Method::GET,
            &format!("http://{addr}/?token={secret}"),
            "test usage",
            &[],
            None,
            MAX_BODY_BYTES,
        )
        .await
        .unwrap_err();
        task.abort();
        assert_eq!(err, RawError::Other("GET test usage: timed out".into()));
    }
}
