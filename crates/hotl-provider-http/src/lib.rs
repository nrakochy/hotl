use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use hotl_provider::{ArmGuard, ProviderError};

pub const ARM_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Debug)]
pub struct ClientOptions {
    pub connect: Duration,
    pub pool_idle: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            connect: hotl_provider::timeouts::CONNECT,
            pool_idle: Duration::from_secs(90),
        }
    }
}

pub fn http_client(options: &ClientOptions) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(options.connect)
        .tcp_keepalive(Duration::from_secs(30))
        .pool_idle_timeout(options.pool_idle)
        .http2_keep_alive_interval(Duration::from_secs(15))
        .http2_keep_alive_while_idle(true)
        .build()
        .expect("reqwest client with timeouts (TLS backend unavailable?)")
}

pub enum Attempt {
    Ok(reqwest::Response),
    Retry {
        reason: String,
        wait: Duration,
        status: Option<u16>,
        request_id: Option<String>,
    },
    Fail(ProviderError),
}

pub fn classify_send(err: ProviderError, attempt: u32, reason: String) -> Attempt {
    match hotl_provider::retry::classify(&err, attempt) {
        hotl_provider::retry::Decision::Retry { delay } => Attempt::Retry {
            reason,
            wait: hotl_provider::retry::with_jitter(delay),
            status: hotl_provider::retry::status_of(&err),
            request_id: match &err {
                ProviderError::Http { request_id, .. } => request_id.clone(),
                _ => None,
            },
        },
        hotl_provider::retry::Decision::Fatal => Attempt::Fail(err),
    }
}

pub async fn classify_response(resp: reqwest::Response, attempt: u32) -> Attempt {
    if resp.status().is_success() {
        return Attempt::Ok(resp);
    }
    let status = resp.status().as_u16();
    let request_id = hotl_provider::request_id_of(|h| {
        resp.headers()
            .get(h)
            .and_then(|v| v.to_str().ok())
            .map(String::from)
    });
    let retry_after = resp
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| hotl_provider::retry::parse_retry_after(v, hotl_provider::retry::now_unix()));
    let error_type = resp
        .headers()
        .get("x-amzn-errortype")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let body = resp.text().await.unwrap_or_default();
    let message = hotl_provider::api_error::detail(error_type.as_deref(), &body);
    if status == 401 || status == 403 {
        return Attempt::Fail(ProviderError::Auth(message));
    }
    let err = ProviderError::Http {
        status,
        message,
        retry_after,
        request_id,
    };
    classify_send(err, attempt, format!("HTTP {status}"))
}

static NEXT_ARM_TOKEN: AtomicU64 = AtomicU64::new(1);

pub fn spawn_arm(client: reqwest::Client, url: String, armed: Arc<AtomicU64>) -> ArmGuard {
    if armed.load(Ordering::Acquire) != 0 {
        return ArmGuard::noop();
    }
    let token = NEXT_ARM_TOKEN.fetch_add(1, Ordering::Relaxed);
    if armed
        .compare_exchange(0, token, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return ArmGuard::noop();
    }
    let task_flag = armed.clone();
    let handle = tokio::spawn(async move {
        let _ = tokio::time::timeout(ARM_TIMEOUT, client.get(&url).send()).await;
        let _ = task_flag.compare_exchange(token, 0, Ordering::AcqRel, Ordering::Acquire);
    });
    let cancel_flag = armed;
    ArmGuard::new(move || {
        handle.abort();
        let _ = cancel_flag.compare_exchange(token, 0, Ordering::AcqRel, Ordering::Acquire);
    })
}

#[cfg(any(test, feature = "testing"))]
pub mod test_support {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(Clone, Copy, Debug)]
    pub enum Record {
        Header(&'static str),
        Body,
        Whole,
    }

    pub async fn tcp_double<R>(
        responses: Vec<R>,
        record: Record,
        seen: Arc<Mutex<Vec<String>>>,
    ) -> String
    where
        R: AsRef<[u8]> + Send + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            for resp in responses {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut buf = vec![0u8; 65536];
                let mut req: Vec<u8> = Vec::new();
                let head_end = loop {
                    let n = sock.read(&mut buf).await.unwrap();
                    req.extend_from_slice(&buf[..n]);
                    if let Some(p) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                        break p + 4;
                    }
                };
                let head = String::from_utf8_lossy(&req[..head_end]).to_string();
                let entry = match record {
                    Record::Header(name) => {
                        let prefix = format!("{}:", name.to_ascii_lowercase());
                        head.lines()
                            .find(|l| l.to_ascii_lowercase().starts_with(&prefix))
                            .and_then(|l| l.split_once(':'))
                            .map(|(_, v)| v.trim().to_string())
                            .unwrap_or_default()
                    }
                    Record::Body | Record::Whole => {
                        let len: usize = head
                            .lines()
                            .find(|l| l.to_ascii_lowercase().starts_with("content-length:"))
                            .and_then(|l| l.split_once(':'))
                            .and_then(|(_, v)| v.trim().parse().ok())
                            .unwrap_or(0);
                        while req.len() < head_end + len {
                            let n = sock.read(&mut buf).await.unwrap();
                            if n == 0 {
                                break;
                            }
                            req.extend_from_slice(&buf[..n]);
                        }
                        let from = if matches!(record, Record::Body) {
                            head_end
                        } else {
                            0
                        };
                        String::from_utf8_lossy(&req[from..]).to_string()
                    }
                };
                seen.lock().unwrap().push(entry);
                sock.write_all(resp.as_ref()).await.unwrap();
                sock.shutdown().await.ok();
            }
        });
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Mutex;

    fn client() -> reqwest::Client {
        http_client(&ClientOptions {
            connect: Duration::from_secs(1),
            ..ClientOptions::default()
        })
    }

    #[test]
    fn the_default_options_are_todays_values() {
        let options = ClientOptions::default();
        assert_eq!(options.connect, Duration::from_secs(10));
        assert_eq!(options.pool_idle, Duration::from_secs(90));
    }

    #[test]
    fn the_client_is_built_with_timeouts() {
        let src = include_str!("lib.rs");
        assert!(
            !src.contains(concat!("reqwest::Client", "::new()")),
            "use http_client(); a default reqwest client has no timeout of any kind"
        );
        assert!(src.contains("connect_timeout"));
    }

    #[test]
    fn the_client_enables_http2_keep_alive() {
        let src = include_str!("lib.rs");
        assert!(src.contains("http2_keep_alive_interval"));
        assert!(src.contains("http2_keep_alive_while_idle"));
    }

    #[tokio::test]
    async fn spawn_arm_drop_resets_the_armed_flag_immediately() {
        let armed = Arc::new(AtomicU64::new(0));
        let guard = spawn_arm(client(), "http://192.0.2.1/".into(), armed.clone());
        assert_ne!(
            armed.load(Ordering::Acquire),
            0,
            "arm() must mark the provider as arming"
        );
        drop(guard);
        assert_eq!(
            armed.load(Ordering::Acquire),
            0,
            "drop must reset armed state immediately — not wait for the background \
             task or its internal timeout"
        );
    }

    #[tokio::test]
    async fn spawn_arm_second_call_while_armed_is_a_noop() {
        let armed = Arc::new(AtomicU64::new(0));
        let client = client();
        let g1 = spawn_arm(client.clone(), "http://192.0.2.1/".into(), armed.clone());
        let before = armed.load(Ordering::Acquire);
        let g2 = spawn_arm(client, "http://192.0.2.1/".into(), armed.clone());
        drop(g2);
        assert_eq!(
            armed.load(Ordering::Acquire),
            before,
            "a no-op re-arm's drop must not reset state owned by the still-live first guard"
        );
        drop(g1);
        assert_eq!(armed.load(Ordering::Acquire), 0);
    }

    async fn wait_until_idle(armed: &AtomicU64, step: Duration, message: &str) {
        tokio::time::timeout(ARM_TIMEOUT + Duration::from_secs(3), async {
            while armed.load(Ordering::Acquire) != 0 {
                tokio::time::sleep(step).await;
            }
        })
        .await
        .expect(message);
    }

    #[tokio::test]
    async fn spawn_arm_against_a_refused_target_does_not_leak_its_task() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let armed = Arc::new(AtomicU64::new(0));
        let guard = spawn_arm(client(), format!("http://{addr}/"), armed.clone());
        wait_until_idle(
            &armed,
            Duration::from_millis(5),
            "a refused warm request must not leak its background task",
        )
        .await;
        drop(guard);
    }

    #[tokio::test]
    async fn spawn_arm_against_a_black_holed_target_is_bounded_by_the_arm_timeout() {
        let armed = Arc::new(AtomicU64::new(0));
        let guard = spawn_arm(client(), "http://192.0.2.1/".into(), armed.clone());
        wait_until_idle(
            &armed,
            Duration::from_millis(20),
            "a black-holed target must not hang past the internal arm timeout",
        )
        .await;
        drop(guard);
    }

    #[tokio::test]
    async fn a_late_dropped_stale_guard_does_not_clobber_a_newer_arm() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let armed = Arc::new(AtomicU64::new(0));
        let client = client();
        let g1 = spawn_arm(client.clone(), format!("http://{addr}/"), armed.clone());
        wait_until_idle(
            &armed,
            Duration::from_millis(5),
            "g1's task must finish on its own before we proceed",
        )
        .await;
        let g2 = spawn_arm(client, "http://192.0.2.1/".into(), armed.clone());
        assert_ne!(armed.load(Ordering::Acquire), 0, "g2 must be in flight");
        drop(g1);
        assert_ne!(
            armed.load(Ordering::Acquire),
            0,
            "dropping the stale g1 must not clobber g2's still-in-flight state"
        );
        drop(g2);
        assert_eq!(armed.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn the_test_double_records_a_header_the_body_or_the_whole_request() {
        const OK: &str = "HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok";
        use test_support::{tcp_double, Record};
        let client = client();
        for (record, check) in [
            (
                Record::Header("x-api-key"),
                (|s: &str| s == "secret") as fn(&str) -> bool,
            ),
            (Record::Body, |s: &str| s == "{\"a\":1}"),
            (Record::Whole, |s: &str| {
                s.starts_with("POST /v1/x ") && s.ends_with("{\"a\":1}")
            }),
        ] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let base = tcp_double(vec![OK], record, seen.clone()).await;
            let resp = tokio::time::timeout(
                Duration::from_secs(5),
                client
                    .post(format!("{base}/x"))
                    .header("X-Api-Key", "secret")
                    .body("{\"a\":1}")
                    .send(),
            )
            .await
            .expect("the double answers")
            .unwrap();
            assert_eq!(resp.status(), 200);
            let got = seen.lock().unwrap().clone();
            assert_eq!(got.len(), 1);
            assert!(check(&got[0]), "{record:?} recorded {:?}", got[0]);
        }
    }
}
