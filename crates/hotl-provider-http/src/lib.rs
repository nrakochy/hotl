#![forbid(unsafe_code)]
#![deny(clippy::print_stderr, clippy::print_stdout)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use futures_util::stream::BoxStream;
use futures_util::StreamExt;
use hotl_provider::key::{AuthAction, AuthRetry, KeySource};
use hotl_provider::{ArmGuard, ProviderError, SamplingRequest, SseAssembler, StreamEvent};

pub const ARM_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timeouts {
    pub connect: Duration,
    pub headers: Duration,
    pub stream_idle: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: hotl_provider::timeouts::CONNECT,
            headers: hotl_provider::timeouts::HEADERS,
            stream_idle: hotl_provider::timeouts::STREAM_IDLE,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyUse {
    Required { missing: &'static str },
    Optional,
    Never,
}

pub trait Dialect: Send + Sync + 'static {
    type Assembler: SseAssembler + Send + 'static;
    type Caps: Clone + Send + 'static;
    fn url(&self) -> &str;
    fn key_use(&self) -> KeyUse;
    fn key_hint(&self) -> &'static str;
    fn authorize(&self, rb: reqwest::RequestBuilder, key: Option<&str>) -> reqwest::RequestBuilder;
    fn caps(&self, req: &SamplingRequest) -> Self::Caps;
    fn render(&self, req: &SamplingRequest, caps: &Self::Caps) -> bytes::Bytes;
    fn on_reject(
        &self,
        err: &ProviderError,
        req: &SamplingRequest,
        caps: &mut Self::Caps,
    ) -> Option<String>;
    fn decorate(&self, err: ProviderError) -> ProviderError {
        err
    }
    fn assembler(&self, request_id: Option<&str>) -> Self::Assembler;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttemptEvent {
    pub host: String,
    pub attempt: u32,
    pub elapsed: Duration,
    pub outcome: &'static str,
    pub status: Option<u16>,
    pub wait: Option<Duration>,
    pub request_id: Option<String>,
    pub reason: Option<String>,
}

pub trait AttemptObserver: Send + Sync {
    fn record(&self, event: &AttemptEvent);
}

pub struct DebugLog;

impl AttemptObserver for DebugLog {
    fn record(&self, event: &AttemptEvent) {
        use hotl_types::debug_log::{record, Fields, Kind};
        let host = &event.host;
        let attempt = event.attempt;
        if let Some(wait) = event.wait {
            let reason = event.reason.as_deref().unwrap_or("no reason given");
            record(Kind::Retry, "provider.retry", || Fields {
                ms: Some(wait.as_millis() as u64),
                detail: Some(format!(
                    "{host}, after attempt {attempt}, waiting {} ms: {reason}",
                    wait.as_millis()
                )),
                ..Default::default()
            });
            return;
        }
        let status = event
            .status
            .map_or_else(|| "no HTTP status".to_string(), |s| format!("HTTP {s}"));
        record(Kind::Wait, "provider.request", || Fields {
            ms: Some(event.elapsed.as_millis() as u64),
            ok: Some(event.outcome == "ok"),
            detail: Some(format!(
                "{host}, attempt {attempt}, {}, {status}",
                event.outcome
            )),
            ..Default::default()
        });
    }
}

pub struct HttpTransport {
    client: OnceLock<reqwest::Client>,
    key_source: Arc<dyn KeySource>,
    timeouts: Timeouts,
    armed: Arc<AtomicU64>,
    observer: Arc<dyn AttemptObserver>,
}

impl HttpTransport {
    pub fn new(key_source: Arc<dyn KeySource>) -> Self {
        Self {
            client: OnceLock::new(),
            key_source,
            timeouts: Timeouts::default(),
            armed: Arc::new(AtomicU64::new(0)),
            observer: Arc::new(DebugLog),
        }
    }

    pub fn with_timeouts(
        mut self,
        connect: Duration,
        headers: Duration,
        stream_idle: Duration,
    ) -> Self {
        self.timeouts = Timeouts {
            connect,
            headers,
            stream_idle,
        };
        self.client = OnceLock::new();
        self
    }

    pub fn with_observer(mut self, observer: Arc<dyn AttemptObserver>) -> Self {
        self.observer = observer;
        self
    }

    fn client(&self) -> &reqwest::Client {
        self.client.get_or_init(|| {
            http_client(&ClientOptions {
                connect: self.timeouts.connect,
                ..ClientOptions::default()
            })
        })
    }

    pub fn arm(&self, url: &str) -> ArmGuard {
        if tokio::runtime::Handle::try_current().is_err() {
            return ArmGuard::noop();
        }
        spawn_arm(self.client().clone(), url.to_string(), self.armed.clone())
    }

    pub fn stream<D: Dialect>(
        &self,
        dialect: Arc<D>,
        req: SamplingRequest,
    ) -> BoxStream<'static, Result<StreamEvent, ProviderError>> {
        let mut caps = dialect.caps(&req);
        let mut body = dialect.render(&req, &caps);
        let client = self.client().clone();
        let source = self.key_source.clone();
        let observer = self.observer.clone();
        let timeouts = self.timeouts;
        let url = dialect.url().to_string();
        let host = host_of(&url);

        Box::pin(async_stream::stream! {
            let mut attempts_used: u32 = 0;
            let mut header_timeouts: u32 = 0;
            let mut auth_retry = AuthRetry::default();
            let record = |attempt: u32, started: Instant, outcome: &'static str, status: Option<u16>, wait: Option<Duration>, request_id: Option<String>, reason: Option<String>| {
                observer.record(&AttemptEvent {
                    host: host.clone(),
                    attempt,
                    elapsed: started.elapsed(),
                    outcome,
                    status,
                    wait,
                    request_id,
                    reason,
                });
            };
            let response = loop {
                let attempt = attempts_used + 1;
                let key = match dialect.key_use() {
                    KeyUse::Never => None,
                    KeyUse::Optional => match source.get().await {
                        Ok(k) => usable_key(k),
                        Err(e) => {
                            yield Err(ProviderError::Auth { status: None, message: e.0, request_id: None });
                            return;
                        }
                    },
                    KeyUse::Required { missing } => match source.get().await.map(usable_key) {
                        Ok(Some(k)) => Some(k),
                        Ok(None) => {
                            yield Err(ProviderError::Auth { status: None, message: missing.into(), request_id: None });
                            return;
                        }
                        Err(e) => {
                            yield Err(ProviderError::Auth { status: None, message: e.0, request_id: None });
                            return;
                        }
                    },
                };
                if key.as_deref().is_some_and(|k| reqwest::header::HeaderValue::from_str(k).is_err()) {
                    yield Err(unsendable_key(dialect.key_hint()));
                    return;
                }
                let started = Instant::now();
                let request = dialect.authorize(
                    client
                        .post(&url)
                        .header("content-type", "application/json")
                        .body(body.clone()),
                    key.as_deref(),
                );
                let mut counts_toward_budget = true;
                let outcome = match tokio::time::timeout(timeouts.headers, send(request, attempt, &host, timeouts.connect)).await {
                    Ok(a) => a,
                    Err(_) if header_timeouts < hotl_provider::retry::HEADER_TIMEOUT_RESENDS => {
                        header_timeouts += 1;
                        counts_toward_budget = false;
                        Attempt::Retry {
                            reason: "response header timeout".into(),
                            wait: hotl_provider::retry::sleep_for(
                                hotl_provider::retry::base_delay(attempt),
                                Duration::ZERO,
                            ),
                            status: None,
                            request_id: None,
                        }
                    }
                    Err(_) => Attempt::Fail(ProviderError::Transport(format!(
                        "{host} accepted the request but sent nothing for {}s, twice — giving up. If this provider thinks longer than that before it starts replying, raise [provider] headers_secs",
                        timeouts.headers.as_secs()
                    ))),
                };
                match outcome {
                    Attempt::Ok(resp) => {
                        let request_id = request_id_of_response(&resp);
                        record(attempt, started, "ok", Some(resp.status().as_u16()), None, request_id, None);
                        break resp;
                    }
                    Attempt::Retry { reason, wait, status, request_id } => {
                        record(attempt, started, "retry", status, None, request_id.clone(), Some(reason.clone()));
                        record(attempt, started, "wait", status, Some(wait), request_id.clone(), Some(reason.clone()));
                        if counts_toward_budget {
                            attempts_used = attempt;
                        }
                        yield Ok(StreamEvent::Retrying {
                            attempt,
                            max: hotl_provider::retry::MAX_ATTEMPTS,
                            reason,
                            delay_ms: wait.as_millis() as u64,
                            status,
                            request_id,
                        });
                        tokio::time::sleep(wait).await;
                    }
                    Attempt::Fail(ProviderError::Auth { status: auth_status, message: msg, request_id: auth_id }) => {
                        let refused = ProviderError::Auth { status: auth_status, message: msg, request_id: auth_id.clone() };
                        record(attempt, started, "auth failed", auth_status, None, auth_id, Some(refused.to_string()));
                        if dialect.key_use() == KeyUse::Never {
                            yield Err(refused);
                            return;
                        }
                        match refresh_once(&source, &mut auth_retry, refused).await {
                            Ok(reason) => yield Ok(StreamEvent::Retrying {
                                attempt,
                                max: hotl_provider::retry::MAX_ATTEMPTS,
                                reason,
                                delay_ms: 0,
                                status: None,
                                request_id: None,
                            }),
                            Err(e) => {
                                yield Err(with_key_hint(e, dialect.key_hint()));
                                return;
                            }
                        }
                    }
                    Attempt::Fail(e) => {
                        let status = hotl_provider::retry::status_of(&e);
                        let request_id = request_id_of_error(&e);
                        match dialect.on_reject(&e, &req, &mut caps) {
                            Some(reason) => {
                                record(attempt, started, "probe", status, None, request_id.clone(), Some(reason.clone()));
                                body = dialect.render(&req, &caps);
                                yield Ok(StreamEvent::Retrying {
                                    attempt,
                                    max: hotl_provider::retry::MAX_ATTEMPTS,
                                    reason,
                                    delay_ms: 0,
                                    status,
                                    request_id,
                                });
                            }
                            None => {
                                record(attempt, started, "failed", status, None, request_id, Some(e.to_string()));
                                yield Err(dialect.decorate(e));
                                return;
                            }
                        }
                    }
                }
            };
            let request_id = request_id_of_response(&response);
            yield Ok(StreamEvent::Started {
                request_id: request_id.clone(),
            });
            let inner = hotl_provider::drive_sse(
                response
                    .bytes_stream()
                    .map(move |chunk| chunk.map_err(|e| dropped_mid_reply(e, &host))),
                dialect.assembler(request_id.as_deref()),
                timeouts.stream_idle,
            );
            futures_util::pin_mut!(inner);
            while let Some(ev) = inner.next().await {
                yield ev;
            }
        })
    }
}

pub fn network_cause(err: &(dyn std::error::Error + 'static)) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut next = Some(err);
    while let Some(e) = next {
        let text = e.to_string();
        if !text.is_empty() && !parts.iter().any(|p| p.contains(&text)) {
            parts.push(text);
        }
        next = e.source();
    }
    parts.join(": ")
}

fn could_not_reach(host: &str, cause: &str) -> String {
    format!("could not reach {host}: {cause} — check your network, VPN or proxy, or [provider] base_url")
}

fn no_connection_within(connect: Duration) -> String {
    format!("no connection within {}s", connect.as_secs())
}

fn send_failure(e: reqwest::Error, host: &str, connect: Duration) -> (String, ProviderError) {
    let e = e.without_url();
    let cause = if e.is_connect() && e.is_timeout() {
        no_connection_within(connect)
    } else {
        network_cause(&e)
    };
    (
        format!("could not reach {host}: {cause}"),
        ProviderError::Transport(could_not_reach(host, &cause)),
    )
}

fn dropped_mid_reply(e: reqwest::Error, host: &str) -> String {
    format!(
        "the connection to {host} dropped mid-reply: {}",
        network_cause(&e.without_url())
    )
}

fn with_key_hint(err: ProviderError, hint: &str) -> ProviderError {
    match err {
        ProviderError::Auth {
            status: Some(401),
            message,
            request_id,
        } => ProviderError::Auth {
            status: Some(401),
            message: format!("{message} — check {hint}"),
            request_id,
        },
        other => other,
    }
}

fn usable_key(key: Option<String>) -> Option<String> {
    key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty())
}

fn unsendable_key(hint: &str) -> ProviderError {
    ProviderError::Auth {
        status: None,
        message: format!(
            "the key has a line break or another character that cannot go in an HTTP header — check {hint}"
        ),
        request_id: None,
    }
}

pub fn host_of(url: &str) -> String {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return String::new();
    };
    match (parsed.host_str(), parsed.port()) {
        (Some(host), Some(port)) => format!("{host}:{port}"),
        (Some(host), None) => host.to_string(),
        _ => String::new(),
    }
}

fn request_id_of_response(resp: &reqwest::Response) -> Option<String> {
    hotl_provider::request_id_of(|h| {
        resp.headers()
            .get(h)
            .and_then(|v| v.to_str().ok())
            .map(String::from)
    })
}

fn request_id_of_error(err: &ProviderError) -> Option<String> {
    match err {
        ProviderError::Http { request_id, .. } => request_id.clone(),
        _ => None,
    }
}

async fn send(
    request: reqwest::RequestBuilder,
    attempt: u32,
    host: &str,
    connect: Duration,
) -> Attempt {
    match request.send().await {
        Ok(resp) => classify_response(resp, attempt).await,
        Err(e) => {
            if let Some(cause) = untrusted_certificate(&e) {
                return Attempt::Fail(ProviderError::Transport(certificate_not_trusted(
                    host, &cause,
                )));
            }
            let (reason, err) = send_failure(e, host, connect);
            classify_send(err, attempt, reason)
        }
    }
}

fn untrusted_certificate(err: &(dyn std::error::Error + 'static)) -> Option<String> {
    let mut next = Some(err);
    while let Some(mut e) = next {
        while let Some(inner) = e
            .downcast_ref::<std::io::Error>()
            .and_then(|io| io.get_ref())
        {
            e = inner;
        }
        if let Some(tls @ rustls::Error::InvalidCertificate(_)) = e.downcast_ref::<rustls::Error>()
        {
            return Some(tls.to_string());
        }
        next = e.source();
    }
    None
}

fn certificate_not_trusted(host: &str, cause: &str) -> String {
    format!(
        "could not reach {host}: the server's certificate is not trusted ({cause}) — if a company proxy re-signs HTTPS, set HOTL_CA_FILE to its root certificate"
    )
}

static TRUSTED_ROOTS: OnceLock<Vec<reqwest::Certificate>> = OnceLock::new();

pub fn read_ca_file(path: &std::path::Path) -> Result<Vec<reqwest::Certificate>, String> {
    let shown = path.display();
    let bytes = std::fs::read(path)
        .map_err(|e| format!("cannot read the root certificate file {shown}: {e}"))?;
    let roots = reqwest::Certificate::from_pem_bundle(&bytes).map_err(|e| {
        format!(
            "{shown} is not a PEM certificate file: {}",
            network_cause(&e)
        )
    })?;
    if roots.is_empty() {
        return Err(format!(
            "{shown} holds no certificate; it needs one or more -----BEGIN CERTIFICATE----- blocks"
        ));
    }
    Ok(roots)
}

pub fn trust_ca_file(path: &std::path::Path) -> Result<(), String> {
    if TRUSTED_ROOTS.get().is_some() {
        return Ok(());
    }
    let roots = read_ca_file(path)?;
    let _ = TRUSTED_ROOTS.set(roots);
    Ok(())
}

async fn refresh_once(
    source: &Arc<dyn KeySource>,
    auth_retry: &mut AuthRetry,
    err: ProviderError,
) -> Result<String, ProviderError> {
    match auth_retry.on_auth_error(source.refreshable()) {
        AuthAction::RefreshAndRetry => match source.refresh().await {
            Ok(()) => Ok("auth failed — re-running api_key_helper".into()),
            Err(ke) => Err(match err {
                ProviderError::Auth {
                    status,
                    message,
                    request_id,
                } => ProviderError::Auth {
                    status,
                    message: format!("{message} (key refresh also failed: {ke})"),
                    request_id,
                },
                other => other,
            }),
        },
        AuthAction::Surface => Err(err),
    }
}

#[derive(Clone, Debug)]
pub struct ClientOptions {
    pub connect: Duration,
    pub pool_idle: Duration,
    pub roots: Vec<reqwest::Certificate>,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            connect: hotl_provider::timeouts::CONNECT,
            pool_idle: Duration::from_secs(600),
            roots: TRUSTED_ROOTS.get().cloned().unwrap_or_default(),
        }
    }
}

pub fn http_client(options: &ClientOptions) -> reqwest::Client {
    options
        .roots
        .iter()
        .cloned()
        .fold(reqwest::Client::builder(), |builder, root| {
            builder.add_root_certificate(root)
        })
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
        hotl_provider::retry::Decision::Retry { delay, floor } => Attempt::Retry {
            reason,
            wait: hotl_provider::retry::sleep_for(delay, floor),
            status: hotl_provider::retry::status_of(&err),
            request_id: match &err {
                ProviderError::Http { request_id, .. } => request_id.clone(),
                _ => None,
            },
        },
        hotl_provider::retry::Decision::Fatal
            if attempt >= hotl_provider::retry::MAX_ATTEMPTS
                && matches!(
                    hotl_provider::retry::classify(&err, 1),
                    hotl_provider::retry::Decision::Retry { .. }
                ) =>
        {
            Attempt::Fail(hotl_provider::retry::gave_up(err, attempt))
        }
        hotl_provider::retry::Decision::Fatal => Attempt::Fail(asked_to_wait_too_long(err)),
    }
}

fn asked_to_wait_too_long(err: ProviderError) -> ProviderError {
    let cap = hotl_provider::retry::RETRY_AFTER_CAP.as_secs();
    match err {
        ProviderError::Http {
            status,
            message,
            retry_after: Some(secs),
            request_id,
        } if (status == 429 || status >= 500) && secs > cap => {
            let shown = ProviderError::Http {
                status,
                message,
                retry_after: None,
                request_id,
            };
            ProviderError::Transport(format!(
                "{shown} — it asked hotl to wait {secs}s, longer than hotl waits on its own ({cap}s). Send again after that, or switch model with /model"
            ))
        }
        other => other,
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
        return Attempt::Fail(ProviderError::Auth {
            status: Some(status),
            message,
            request_id,
        });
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
        let _ = tokio::time::timeout(ARM_TIMEOUT, async {
            if let Ok(resp) = client.get(&url).send().await {
                let _ = resp.bytes().await;
            }
        })
        .await;
        let _ = task_flag.compare_exchange(token, 0, Ordering::AcqRel, Ordering::Acquire);
    });
    let cancel_flag = armed;
    ArmGuard::new(move || {
        handle.abort();
        let _ = cancel_flag.compare_exchange(token, 0, Ordering::AcqRel, Ordering::Acquire);
    })
}

#[cfg(any(test, feature = "testing"))]
#[allow(clippy::unwrap_used)]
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
        assert_eq!(options.pool_idle, Duration::from_secs(600));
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

    async fn silent_target() -> (tokio::net::TcpListener, String) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        (listener, url)
    }

    #[tokio::test]
    async fn spawn_arm_drop_resets_the_armed_flag_immediately() {
        let (_silent, url) = silent_target().await;
        let armed = Arc::new(AtomicU64::new(0));
        let guard = spawn_arm(client(), url, armed.clone());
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
        let (_silent, url) = silent_target().await;
        let armed = Arc::new(AtomicU64::new(0));
        let client = client();
        let g1 = spawn_arm(client.clone(), url.clone(), armed.clone());
        let before = armed.load(Ordering::Acquire);
        let g2 = spawn_arm(client, url, armed.clone());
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
        let (_silent, url) = silent_target().await;
        let armed = Arc::new(AtomicU64::new(0));
        let guard = spawn_arm(client(), url, armed.clone());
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
        let (_silent, url) = silent_target().await;
        let g2 = spawn_arm(client, url, armed.clone());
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

    async fn keep_alive_double(accepted: Arc<std::sync::atomic::AtomicUsize>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    return;
                };
                accepted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    let mut req: Vec<u8> = Vec::new();
                    loop {
                        let head_end = loop {
                            if let Some(p) = req.windows(4).position(|w| w == b"\r\n\r\n") {
                                break p + 4;
                            }
                            match sock.read(&mut buf).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => req.extend_from_slice(&buf[..n]),
                            }
                        };
                        let head = String::from_utf8_lossy(&req[..head_end]).to_ascii_lowercase();
                        let len: usize = head
                            .lines()
                            .find(|l| l.starts_with("content-length:"))
                            .and_then(|l| l.split_once(':'))
                            .and_then(|(_, v)| v.trim().parse().ok())
                            .unwrap_or(0);
                        while req.len() < head_end + len {
                            match sock.read(&mut buf).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => req.extend_from_slice(&buf[..n]),
                            }
                        }
                        req.drain(..head_end + len);
                        let (reply, late_body) = if head.starts_with("get ") {
                            (
                                "HTTP/1.1 404 Not Found\r\ncontent-length: 9\r\n\r\n",
                                "not found",
                            )
                        } else {
                            ("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok", "")
                        };
                        if sock.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                        if !late_body.is_empty() {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            if sock.write_all(late_body.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                    }
                });
            }
        });
        base
    }

    async fn post_ok(client: &reqwest::Client, base: &str) {
        let resp = tokio::time::timeout(
            Duration::from_secs(5),
            client.post(format!("{base}/messages")).body("{}").send(),
        )
        .await
        .expect("the double answers")
        .unwrap();
        assert_eq!(resp.status(), 200);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), resp.text())
                .await
                .expect("the body arrives")
                .unwrap(),
            "ok"
        );
    }

    async fn connections_for_two_requests(pool_idle: Duration, gap: Duration) -> usize {
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let base = keep_alive_double(accepted.clone()).await;
        let client = http_client(&ClientOptions {
            connect: Duration::from_secs(1),
            pool_idle,
            ..ClientOptions::default()
        });
        post_ok(&client, &base).await;
        tokio::time::sleep(gap).await;
        post_ok(&client, &base).await;
        accepted.load(Ordering::SeqCst)
    }

    #[tokio::test]
    async fn an_idle_connection_outlives_ninety_seconds_of_quiet() {
        let gap = Duration::from_millis(400);
        assert_eq!(
            connections_for_two_requests(Duration::from_millis(200), gap).await,
            2,
            "a pool idle limit shorter than the quiet drops the connection"
        );
        assert_eq!(
            connections_for_two_requests(Duration::from_secs(5), gap).await,
            1,
            "a pool idle limit longer than the quiet keeps the connection"
        );
    }

    #[test]
    fn the_default_pool_idle_is_ten_minutes() {
        assert_eq!(ClientOptions::default().pool_idle, Duration::from_secs(600));
    }

    #[tokio::test]
    async fn the_warm_up_connection_serves_the_first_request() {
        let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let base = keep_alive_double(accepted.clone()).await;
        let client = client();
        let armed = Arc::new(AtomicU64::new(0));
        let guard = spawn_arm(client.clone(), format!("{base}/messages"), armed.clone());
        wait_until_idle(
            &armed,
            Duration::from_millis(5),
            "the warm request finishes on its own",
        )
        .await;
        drop(guard);
        post_ok(&client, &base).await;
        assert_eq!(
            accepted.load(Ordering::SeqCst),
            1,
            "the sample must reuse the connection the warm-up opened"
        );
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;

    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    use futures_util::future::BoxFuture;
    use hotl_provider::key::KeyError;
    use hotl_types::StopReason;
    use test_support::{tcp_double, Record};

    const SSE_OK: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nx-request-id: req-ok\r\nconnection: close\r\n\r\ndata: done\n\n";
    const AUTH_401: &str =
        "HTTP/1.1 401 Unauthorized\r\ncontent-length: 3\r\nconnection: close\r\n\r\nno!";
    const RETRY_429: &str = "HTTP/1.1 429 Too Many Requests\r\nretry-after: 0\r\ncontent-length: 5\r\nconnection: close\r\n\r\nslow!";
    const RETRY_500: &str =
        "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 4\r\nconnection: close\r\n\r\nboom";
    const PROBE_400: &str = "HTTP/1.1 400 Bad Request\r\nx-request-id: req-400\r\ncontent-length: 14\r\nconnection: close\r\n\r\nno probe field";
    const LIMIT: Duration = Duration::from_secs(10);

    struct TestDialect {
        url: String,
        key_use: KeyUse,
    }

    #[derive(Default)]
    struct Done(bool);

    impl SseAssembler for Done {
        fn handle(&mut self, data: &str) -> Result<Vec<StreamEvent>, ProviderError> {
            self.0 |= data == "done";
            Ok(vec![])
        }
        fn finish(self) -> Result<StreamEvent, ProviderError> {
            if !self.0 {
                return Err(ProviderError::Parse("no done".into()));
            }
            Ok(StreamEvent::Completed {
                stop: StopReason::EndTurn,
                usage: Default::default(),
                blocks: vec![],
            })
        }
    }

    impl Dialect for TestDialect {
        type Assembler = Done;
        type Caps = bool;
        fn url(&self) -> &str {
            &self.url
        }
        fn key_use(&self) -> KeyUse {
            self.key_use
        }
        fn key_hint(&self) -> &'static str {
            "TEST_KEY"
        }
        fn authorize(
            &self,
            rb: reqwest::RequestBuilder,
            key: Option<&str>,
        ) -> reqwest::RequestBuilder {
            match key {
                Some(k) => rb.bearer_auth(k),
                None => rb,
            }
        }
        fn caps(&self, _req: &SamplingRequest) -> bool {
            true
        }
        fn render(&self, _req: &SamplingRequest, caps: &bool) -> bytes::Bytes {
            if *caps {
                bytes::Bytes::from_static(b"{\"probe\":true}")
            } else {
                bytes::Bytes::from_static(b"{}")
            }
        }
        fn on_reject(
            &self,
            err: &ProviderError,
            _req: &SamplingRequest,
            caps: &mut bool,
        ) -> Option<String> {
            let probe_case = matches!(err, ProviderError::Http { status: 400, message, .. } if message.contains("probe"));
            if !*caps || !probe_case {
                return None;
            }
            *caps = false;
            Some("endpoint rejects the probe field".into())
        }
        fn assembler(&self, _request_id: Option<&str>) -> Done {
            Done::default()
        }
    }

    struct FlippingKey {
        refreshed: Mutex<bool>,
        gets: AtomicUsize,
    }

    impl FlippingKey {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                refreshed: Mutex::new(false),
                gets: AtomicUsize::new(0),
            })
        }
    }

    impl KeySource for FlippingKey {
        fn get(&self) -> BoxFuture<'_, Result<Option<String>, KeyError>> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            let key = if *self.refreshed.lock().unwrap() {
                "key-2"
            } else {
                "key-1"
            };
            Box::pin(async move { Ok(Some(key.to_string())) })
        }
        fn refresh(&self) -> BoxFuture<'_, Result<(), KeyError>> {
            *self.refreshed.lock().unwrap() = true;
            Box::pin(async { Ok(()) })
        }
        fn refreshable(&self) -> bool {
            true
        }
    }

    #[derive(Default)]
    struct Recorder(Mutex<Vec<AttemptEvent>>);

    impl AttemptObserver for Recorder {
        fn record(&self, event: &AttemptEvent) {
            self.0.lock().unwrap().push(event.clone());
        }
    }

    fn request() -> SamplingRequest {
        SamplingRequest {
            model: "test-model".into(),
            max_tokens: 16,
            system: "".into(),
            items: Arc::new(Vec::new()),
            ephemeral_tail: Arc::new(Vec::new()),
            tools: Arc::from(Vec::<hotl_provider::ToolDef>::new()),
            thinking: false,
            effort: None,
            cache: hotl_provider::CachePolicy::Off,
            turn_context: None,
            cache_key: None,
            output_format: None,
        }
    }

    fn dialect(url: String, key_use: KeyUse) -> Arc<TestDialect> {
        Arc::new(TestDialect { url, key_use })
    }

    async fn collect(
        transport: &HttpTransport,
        dialect: Arc<TestDialect>,
    ) -> Vec<Result<StreamEvent, ProviderError>> {
        tokio::time::timeout(
            LIMIT,
            transport.stream(dialect, request()).collect::<Vec<_>>(),
        )
        .await
        .expect("the stream ends in time")
    }

    type Retry = (u32, String, u64, Option<u16>, Option<String>);

    fn retries(events: &[Result<StreamEvent, ProviderError>]) -> Vec<Retry> {
        events
            .iter()
            .filter_map(|e| match e {
                Ok(StreamEvent::Retrying {
                    attempt,
                    reason,
                    delay_ms,
                    status,
                    request_id,
                    ..
                }) => Some((
                    *attempt,
                    reason.clone(),
                    *delay_ms,
                    *status,
                    request_id.clone(),
                )),
                _ => None,
            })
            .collect()
    }

    fn completed(events: &[Result<StreamEvent, ProviderError>]) -> bool {
        matches!(events.last(), Some(Ok(StreamEvent::Completed { .. })))
    }

    #[tokio::test]
    async fn the_auth_refresh_does_not_consume_a_retry_slot() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = tcp_double(
            vec![AUTH_401, RETRY_429, SSE_OK],
            Record::Header("authorization"),
            seen.clone(),
        )
        .await;
        let transport = HttpTransport::new(FlippingKey::new());
        let events = collect(&transport, dialect(base, KeyUse::Optional)).await;
        assert!(completed(&events), "{events:?}");
        assert_eq!(
            *seen.lock().unwrap(),
            vec!["Bearer key-1", "Bearer key-2", "Bearer key-2"]
        );
        let found = retries(&events);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0].1, "auth failed — re-running api_key_helper");
        assert_eq!((found[0].2, found[0].3), (0, None));
        assert_eq!((found[1].0, found[1].3), (1, Some(429)));
    }

    #[tokio::test]
    async fn a_probe_resend_does_not_consume_a_retry_slot() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = tcp_double(
            vec![PROBE_400, RETRY_429, SSE_OK],
            Record::Body,
            seen.clone(),
        )
        .await;
        let transport = HttpTransport::new(Arc::new(hotl_provider::key::StaticKey(None)));
        let events = collect(&transport, dialect(base, KeyUse::Optional)).await;
        assert!(completed(&events), "{events:?}");
        assert_eq!(*seen.lock().unwrap(), vec!["{\"probe\":true}", "{}", "{}"]);
        let found = retries(&events);
        assert_eq!(
            found[0],
            (
                1,
                "endpoint rejects the probe field".to_string(),
                0,
                Some(400),
                Some("req-400".to_string())
            )
        );
        assert_eq!((found[1].0, found[1].3), (1, Some(429)));
        assert_eq!(found.len(), 2);
    }

    #[tokio::test]
    async fn a_header_timeout_is_reported_and_retried() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let (silent, _) = listener.accept().await.unwrap();
            let (mut answered, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 65536];
            let _ = answered.read(&mut buf).await;
            answered.write_all(SSE_OK.as_bytes()).await.unwrap();
            answered.shutdown().await.ok();
            drop(silent);
        });
        let transport = HttpTransport::new(Arc::new(hotl_provider::key::StaticKey(None)))
            .with_timeouts(
                Duration::from_secs(1),
                Duration::from_secs(1),
                Duration::from_secs(5),
            );
        let events = collect(&transport, dialect(base, KeyUse::Optional)).await;
        assert!(completed(&events), "{events:?}");
        let found = retries(&events);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].0, 1);
        assert_eq!(found[0].1, "response header timeout");
    }

    #[tokio::test]
    async fn a_second_header_timeout_gives_up() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let sends = Arc::new(AtomicUsize::new(0));
        let counted = sends.clone();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                counted.fetch_add(1, Ordering::SeqCst);
                held.push(socket);
            }
        });
        let transport = HttpTransport::new(Arc::new(hotl_provider::key::StaticKey(None)))
            .with_timeouts(
                Duration::from_secs(1),
                Duration::from_secs(1),
                Duration::from_secs(5),
            );
        let events = collect(&transport, dialect(base.clone(), KeyUse::Optional)).await;
        assert_eq!(sends.load(Ordering::SeqCst), 2, "{events:?}");
        assert_eq!(retries(&events).len(), 1, "{events:?}");
        match events.last() {
            Some(Err(ProviderError::Transport(message))) => assert_eq!(
                message,
                &format!("{} accepted the request but sent nothing for 1s, twice — giving up. If this provider thinks longer than that before it starts replying, raise [provider] headers_secs", host_of(&base))
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_long_retry_after_on_a_server_error_is_not_called_a_rate_limit() {
        let err = asked_to_wait_too_long(ProviderError::Http {
            status: 529,
            message: "busy".into(),
            retry_after: Some(120),
            request_id: None,
        });
        assert_eq!(
            err.to_string(),
            "the provider is overloaded (HTTP 529): busy — it asked hotl to wait 120s, longer than hotl waits on its own (60s). Send again after that, or switch model with /model"
        );
    }

    #[tokio::test]
    async fn a_long_retry_after_fails_without_sleeping() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = tcp_double(
            vec![
                "HTTP/1.1 429 Too Many Requests\r\nretry-after: 120\r\ncontent-length: 5\r\nconnection: close\r\n\r\nslow!",
                SSE_OK,
            ],
            Record::Body,
            seen.clone(),
        )
        .await;
        let transport = HttpTransport::new(Arc::new(hotl_provider::key::StaticKey(None)));
        let started = Instant::now();
        let events = collect(&transport, dialect(base, KeyUse::Optional)).await;
        assert!(started.elapsed() < Duration::from_secs(5), "{events:?}");
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert!(retries(&events).is_empty(), "{events:?}");
        match events.last() {
            Some(Err(ProviderError::Transport(message))) => assert_eq!(
                message,
                "rate limited by the provider (HTTP 429): slow! — it asked hotl to wait 120s, longer than hotl waits on its own (60s). Send again after that, or switch model with /model"
            ),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_retry_event_reports_the_delay_it_sleeps() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = tcp_double(vec![RETRY_500, SSE_OK], Record::Body, seen).await;
        let transport = HttpTransport::new(Arc::new(hotl_provider::key::StaticKey(None)));
        let mut stream = transport.stream(dialect(base, KeyUse::Optional), request());
        let mut announced: Option<(Instant, u64)> = None;
        let mut gap = None;
        tokio::time::timeout(LIMIT, async {
            while let Some(ev) = stream.next().await {
                match (&ev, announced) {
                    (
                        Ok(StreamEvent::Retrying {
                            delay_ms, status, ..
                        }),
                        None,
                    ) => {
                        assert_eq!(*status, Some(500));
                        announced = Some((Instant::now(), *delay_ms));
                    }
                    (_, Some((at, delay_ms))) if gap.is_none() => {
                        gap = Some((at.elapsed(), delay_ms));
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("the stream ends in time");
        let (gap, delay_ms) = gap.expect("an event followed the retry");
        assert!((500..=1000).contains(&delay_ms), "{delay_ms}");
        assert!(
            gap >= Duration::from_millis(delay_ms),
            "slept {gap:?}, announced {delay_ms} ms"
        );
    }

    #[test]
    fn arm_outside_a_runtime_is_a_noop() {
        let transport = HttpTransport::new(Arc::new(hotl_provider::key::StaticKey(None)));
        let guard = transport.arm("http://127.0.0.1:9/v1");
        assert_eq!(transport.armed.load(Ordering::Acquire), 0);
        drop(guard);
    }

    #[tokio::test]
    async fn the_observer_sees_each_attempt_and_no_url_path() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = tcp_double(vec![RETRY_429, SSE_OK], Record::Body, seen).await;
        let url = format!(
            "{}/hidden/path?key=abc",
            base.replace("http://", "http://user:secret@")
        );
        let host = host_of(&base);
        let recorder = Arc::new(Recorder::default());
        let transport = HttpTransport::new(Arc::new(hotl_provider::key::StaticKey(None)))
            .with_observer(recorder.clone());
        let events = collect(&transport, dialect(url, KeyUse::Optional)).await;
        assert!(completed(&events), "{events:?}");
        let recorded = recorder.0.lock().unwrap().clone();
        let summary: Vec<_> = recorded
            .iter()
            .map(|e| (e.host.as_str(), e.attempt, e.outcome, e.status))
            .collect();
        assert_eq!(
            summary,
            vec![
                (host.as_str(), 1, "retry", Some(429)),
                (host.as_str(), 1, "wait", Some(429)),
                (host.as_str(), 2, "ok", Some(200))
            ]
        );
        assert_eq!(recorded[2].request_id.as_deref(), Some("req-ok"));
        let text = format!("{recorded:?}");
        for hidden in ["hidden", "path", "abc", "secret", "user", "/v1"] {
            assert!(!text.contains(hidden), "{hidden} leaked: {text}");
        }
    }

    #[tokio::test]
    async fn a_retried_request_is_in_the_debug_log_by_default() {
        use hotl_types::debug_log::{capture, captured, Kind};
        assert!(capture());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = tcp_double(vec![RETRY_429, SSE_OK], Record::Body, seen).await;
        let host = host_of(&base);
        let transport = HttpTransport::new(Arc::new(hotl_provider::key::StaticKey(None)));
        let events = collect(&transport, dialect(base, KeyUse::Optional)).await;
        assert!(completed(&events), "{events:?}");
        let mine = |kind, name| -> Vec<serde_json::Value> {
            captured(kind, name)
                .into_iter()
                .filter(|r| {
                    r["detail"]
                        .as_str()
                        .is_some_and(|d| d.starts_with(&format!("{host},")))
                })
                .collect()
        };
        let requests = mine(Kind::Wait, "provider.request");
        let details: Vec<_> = requests.iter().map(|r| r["detail"].clone()).collect();
        assert_eq!(
            details,
            [
                format!("{host}, attempt 1, retry, HTTP 429"),
                format!("{host}, attempt 2, ok, HTTP 200"),
            ]
        );
        assert_eq!(requests[0]["ok"], false);
        assert_eq!(requests[1]["ok"], true);
        assert!(requests[0]["ms"].is_u64());
        let retries = mine(Kind::Retry, "provider.retry");
        assert_eq!(retries.len(), 1, "{retries:?}");
        let wait = retries[0]["ms"].as_u64().unwrap();
        assert_eq!(
            retries[0]["detail"],
            format!("{host}, after attempt 1, waiting {wait} ms: HTTP 429")
        );
    }

    #[tokio::test]
    async fn every_wait_is_recorded_with_its_length() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = tcp_double(vec![RETRY_500, SSE_OK], Record::Body, seen).await;
        let recorder = Arc::new(Recorder::default());
        let transport = HttpTransport::new(Arc::new(hotl_provider::key::StaticKey(None)))
            .with_observer(recorder.clone());
        let events = collect(&transport, dialect(base, KeyUse::Optional)).await;
        assert!(completed(&events), "{events:?}");
        let (delay_ms, reason) = match events.iter().find_map(|e| match e {
            Ok(StreamEvent::Retrying {
                delay_ms, reason, ..
            }) => Some((*delay_ms, reason.clone())),
            _ => None,
        }) {
            Some(found) => found,
            None => panic!("no retry in {events:?}"),
        };
        let recorded = recorder.0.lock().unwrap().clone();
        let summary: Vec<_> = recorded
            .iter()
            .map(|e| (e.attempt, e.outcome, e.status))
            .collect();
        assert_eq!(
            summary,
            vec![
                (1, "retry", Some(500)),
                (1, "wait", Some(500)),
                (2, "ok", Some(200))
            ]
        );
        assert_eq!(recorded[0].wait, None);
        assert_eq!(
            recorded[1].wait.map(|w| w.as_millis() as u64),
            Some(delay_ms)
        );
        assert_eq!(recorded[1].reason.as_deref(), Some(reason.as_str()));
        assert_eq!(recorded[2].wait, None);
        assert!(recorded[2].elapsed < LIMIT);
    }

    #[tokio::test]
    async fn a_dialect_that_never_uses_a_key_never_asks_the_key_source() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = tcp_double(vec![SSE_OK], Record::Header("authorization"), seen.clone()).await;
        let source = FlippingKey::new();
        let transport = HttpTransport::new(source.clone());
        let events = collect(&transport, dialect(base, KeyUse::Never)).await;
        assert!(completed(&events), "{events:?}");
        assert_eq!(source.gets.load(Ordering::SeqCst), 0);
        assert_eq!(*seen.lock().unwrap(), vec![String::new()]);
    }

    #[tokio::test]
    async fn a_dialect_that_never_uses_a_key_shows_a_401_without_a_refresh() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = tcp_double(vec![AUTH_401], Record::Body, seen.clone()).await;
        let source = FlippingKey::new();
        let transport = HttpTransport::new(source.clone());
        let events = collect(&transport, dialect(base, KeyUse::Never)).await;
        assert!(
            matches!(&events[..], [Err(ProviderError::Auth { .. })]),
            "{events:?}"
        );
        assert!(!*source.refreshed.lock().unwrap());
        assert_eq!(source.gets.load(Ordering::SeqCst), 0);
        assert_eq!(seen.lock().unwrap().len(), 1);
        let shown = events[0].as_ref().unwrap_err().to_string();
        assert!(!shown.contains("check"), "{shown}");
    }

    #[tokio::test]
    async fn a_required_key_that_is_missing_names_the_dialects_sentence() {
        let transport = HttpTransport::new(Arc::new(hotl_provider::key::StaticKey(None)));
        let events = collect(
            &transport,
            dialect(
                "http://127.0.0.1:9/v1".into(),
                KeyUse::Required {
                    missing: "no test key: set TEST_KEY",
                },
            ),
        )
        .await;
        assert!(
            matches!(&events[..], [Err(ProviderError::Auth { message, .. })] if message == "no test key: set TEST_KEY"),
            "{events:?}"
        );
    }

    fn refused_base() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        drop(listener);
        base
    }

    #[tokio::test]
    async fn a_refused_connection_names_the_host_and_the_cause() {
        let base = refused_base();
        let host = host_of(&base);
        let transport = HttpTransport::new(Arc::new(hotl_provider::key::StaticKey(None)));
        let mut stream = transport.stream(dialect(base, KeyUse::Optional), request());
        let first = tokio::time::timeout(LIMIT, stream.next())
            .await
            .expect("an event in time");
        match first {
            Some(Ok(StreamEvent::Retrying { reason, .. })) => {
                assert!(
                    reason.starts_with(&format!("could not reach {host}: ")),
                    "{reason}"
                );
                assert!(reason.to_lowercase().contains("refused"), "{reason}");
                assert!(!reason.contains("http://"), "{reason}");
                assert!(!reason.contains("/v1"), "{reason}");
            }
            other => panic!("{other:?}"),
        }
    }

    const THROW_AWAY_ROOT: &str = include_str!("../testdata/ca.pem");

    async fn tls_double() -> String {
        use rustls::pki_types::pem::PemObject;
        use rustls::pki_types::{CertificateDer, PrivateKeyDer};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let chain = CertificateDer::pem_slice_iter(include_bytes!("../testdata/leaf.pem"))
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let key = PrivateKeyDer::from_pem_slice(include_bytes!("../testdata/leaf.key")).unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("https://{}/v1", listener.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else {
                    return;
                };
                let acceptor = acceptor.clone();
                tokio::spawn(async move {
                    let Ok(mut tls) = acceptor.accept(sock).await else {
                        return;
                    };
                    let mut buf = vec![0u8; 65536];
                    let mut req: Vec<u8> = Vec::new();
                    while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                        match tls.read(&mut buf).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => req.extend_from_slice(&buf[..n]),
                        }
                    }
                    let _ = tls
                        .write_all(
                            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok",
                        )
                        .await;
                    let _ = tls.shutdown().await;
                });
            }
        });
        base
    }

    #[tokio::test]
    async fn an_untrusted_certificate_says_how_to_trust_it() {
        let base = tls_double().await;
        let host = host_of(&base);
        let transport = HttpTransport::new(Arc::new(hotl_provider::key::StaticKey(None)));
        let events = collect(&transport, dialect(base, KeyUse::Optional)).await;
        match &events[..] {
            [Err(ProviderError::Transport(message))] => {
                assert!(
                    message.starts_with(&format!(
                        "could not reach {host}: the server's certificate is not trusted ("
                    )),
                    "{message}"
                );
                assert!(message.contains("UnknownIssuer"), "{message}");
                assert!(
                    message.ends_with(") — if a company proxy re-signs HTTPS, set HOTL_CA_FILE to its root certificate"),
                    "{message}"
                );
            }
            other => panic!("a certificate failure ends at once, without a retry: {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_root_from_the_ca_file_is_trusted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("company-root.pem");
        std::fs::write(&path, THROW_AWAY_ROOT).unwrap();
        let roots = read_ca_file(&path).unwrap();
        assert_eq!(roots.len(), 1);
        let base = tls_double().await;
        let client = http_client(&ClientOptions {
            connect: Duration::from_secs(1),
            roots,
            ..ClientOptions::default()
        });
        let resp = tokio::time::timeout(LIMIT, client.get(format!("{base}/models")).send())
            .await
            .expect("the double answers")
            .unwrap();
        assert_eq!(resp.status(), 200);
    }

    #[test]
    fn a_ca_file_that_is_missing_or_holds_no_certificate_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("nothing-here.pem");
        let err = read_ca_file(&missing).unwrap_err();
        assert!(
            err.starts_with(&format!(
                "cannot read the root certificate file {}: ",
                missing.display()
            )),
            "{err}"
        );
        let empty = dir.path().join("empty.pem");
        std::fs::write(&empty, "not a certificate\n").unwrap();
        assert_eq!(
            read_ca_file(&empty).unwrap_err(),
            format!(
                "{} holds no certificate; it needs one or more -----BEGIN CERTIFICATE----- blocks",
                empty.display()
            )
        );
    }

    #[tokio::test]
    async fn credentials_in_a_base_url_never_reach_an_error_or_a_retry_notice() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            let (mut dropped, _) = listener.accept().await.unwrap();
            let _ = dropped.read(&mut buf).await;
            drop(dropped);
            let (mut cut, _) = listener.accept().await.unwrap();
            let _ = cut.read(&mut buf).await;
            cut.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n9\r\ndata: x\n\n\r\n")
                .await
                .unwrap();
            cut.flush().await.ok();
            drop(cut);
        });
        let url = format!("http://user:secret@127.0.0.1:{port}/v1?key=abc");
        let transport = HttpTransport::new(Arc::new(hotl_provider::key::StaticKey(None)));
        let events = collect(&transport, dialect(url, KeyUse::Optional)).await;
        assert_eq!(retries(&events).len(), 1, "{events:?}");
        match events.last() {
            Some(Err(e @ ProviderError::Transport(_))) => assert!(
                e.to_string().starts_with(&format!(
                    "the connection to 127.0.0.1:{port} dropped mid-reply: "
                )),
                "{e}"
            ),
            other => panic!("{other:?}"),
        }
        let mut text = format!("{events:?}");
        for event in &events {
            if let Err(e) = event {
                text.push_str(&e.to_string());
            }
        }
        for hidden in ["secret", "abc"] {
            assert!(!text.contains(hidden), "{hidden} leaked: {text}");
        }
    }

    #[tokio::test]
    async fn a_key_with_a_newline_is_an_auth_error_and_is_not_retried() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = tcp_double(
            vec![SSE_OK, SSE_OK],
            Record::Header("authorization"),
            seen.clone(),
        )
        .await;
        let transport = HttpTransport::new(Arc::new(hotl_provider::key::StaticKey(Some(
            "sk-one\nsk-two".into(),
        ))));
        let events = collect(&transport, dialect(base, KeyUse::Optional)).await;
        match &events[..] {
            [Err(e @ ProviderError::Auth { status: None, .. })] => assert_eq!(
                e.to_string(),
                "no usable API key: the key has a line break or another character that cannot go in an HTTP header — check TEST_KEY"
            ),
            other => panic!("{other:?}"),
        }
        assert!(seen.lock().unwrap().len() <= 1);
    }

    #[tokio::test]
    async fn a_key_with_trailing_whitespace_is_trimmed() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let base = tcp_double(vec![SSE_OK], Record::Header("authorization"), seen.clone()).await;
        let transport = HttpTransport::new(Arc::new(hotl_provider::key::StaticKey(Some(
            "  key-1 \n".into(),
        ))));
        let events = collect(&transport, dialect(base, KeyUse::Optional)).await;
        assert!(completed(&events), "{events:?}");
        assert_eq!(*seen.lock().unwrap(), vec!["Bearer key-1"]);
    }

    #[tokio::test]
    async fn a_403_is_told_apart_from_a_401() {
        const FORBIDDEN: &str = "HTTP/1.1 403 Forbidden\r\nrequest-id: req-403\r\ncontent-length: 3\r\nconnection: close\r\n\r\nno!";
        let mut shown = Vec::new();
        for reply in [AUTH_401, FORBIDDEN] {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let base = tcp_double(vec![reply], Record::Body, seen).await;
            let transport =
                HttpTransport::new(Arc::new(hotl_provider::key::StaticKey(Some("k".into()))));
            let events = collect(&transport, dialect(base, KeyUse::Optional)).await;
            match &events[..] {
                [Err(e @ ProviderError::Auth { .. })] => shown.push(e.to_string()),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(
            shown,
            vec![
                "the provider rejected the API key (HTTP 401): no! — check TEST_KEY".to_string(),
                "the provider refused this request (HTTP 403): no! — the key may not have access to this model, or a proxy in front of the provider blocked it (request-id req-403)".to_string(),
            ]
        );
    }

    #[test]
    fn giving_up_names_the_number_of_tries() {
        let max = hotl_provider::retry::MAX_ATTEMPTS;
        let busy = ProviderError::Http {
            status: 500,
            message: "boom".into(),
            retry_after: None,
            request_id: Some("req-5".into()),
        };
        match classify_send(busy, max, "HTTP 500".into()) {
            Attempt::Fail(e) => assert_eq!(
                e.to_string(),
                format!("the provider had a server error (HTTP 500): boom (request-id req-5) — gave up after {max} tries; wait a minute and send again, or switch model with /model")
            ),
            _ => panic!("the last try gives up"),
        }
        let unreachable = ProviderError::Transport("could not reach h:1: refused".into());
        match classify_send(unreachable, max, "could not reach h:1: refused".into()) {
            Attempt::Fail(e) => assert!(
                e.to_string().ends_with(&format!(" — gave up after {max} tries; wait a minute and send again, or switch model with /model")),
                "{e}"
            ),
            _ => panic!("the last try gives up"),
        }
        let bad = ProviderError::Http {
            status: 400,
            message: "bad".into(),
            retry_after: None,
            request_id: None,
        };
        match classify_send(bad, max, "HTTP 400".into()) {
            Attempt::Fail(e) => assert!(!e.to_string().contains("gave up"), "{e}"),
            _ => panic!("a 400 is not retried"),
        }
    }

    #[test]
    fn host_of_keeps_the_host_and_port_only() {
        assert_eq!(
            host_of("http://user:secret@127.0.0.1:8080/v1?key=abc"),
            "127.0.0.1:8080"
        );
        assert_eq!(
            host_of("https://api.anthropic.com/v1/messages"),
            "api.anthropic.com"
        );
        assert_eq!(host_of("not a url"), "");
    }

    #[derive(Debug)]
    struct Layer(&'static str, Option<Box<Layer>>);

    impl std::fmt::Display for Layer {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for Layer {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            self.1.as_deref().map(|l| l as _)
        }
    }

    #[test]
    fn network_cause_joins_the_chain_and_skips_repeats() {
        let chain = Layer(
            "client error (Connect)",
            Some(Box::new(Layer(
                "tcp connect error",
                Some(Box::new(Layer(
                    "Connection refused",
                    Some(Box::new(Layer("Connection refused", None))),
                ))),
            ))),
        );
        assert_eq!(
            network_cause(&chain),
            "client error (Connect): tcp connect error: Connection refused"
        );
    }

    #[test]
    fn the_network_sentences() {
        assert_eq!(
            could_not_reach("h:1", "refused"),
            "could not reach h:1: refused — check your network, VPN or proxy, or [provider] base_url"
        );
        assert_eq!(
            could_not_reach("h:1", &no_connection_within(Duration::from_secs(10))),
            "could not reach h:1: no connection within 10s — check your network, VPN or proxy, or [provider] base_url"
        );
    }
}
