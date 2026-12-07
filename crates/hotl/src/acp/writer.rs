use super::*;

#[derive(Clone)]
pub(crate) struct Writer {
    pub(super) outbox: hotl_rpc::Outbox,
    streaming: bool,
    client: Arc<std::sync::atomic::AtomicU64>,
    seen: Option<u64>,
    pub(super) connection: Arc<std::sync::atomic::AtomicU64>,
    seen_connection: Option<u64>,
}

fn moved(seen: Option<u64>, now: &std::sync::atomic::AtomicU64) -> bool {
    seen.is_some_and(|seen| seen != now.load(std::sync::atomic::Ordering::SeqCst))
}

impl Writer {
    pub(crate) fn new(sink: impl AsyncWrite + Send + Unpin + 'static) -> Self {
        Writer::with_timeout(sink, None)
    }

    pub(crate) fn with_timeout(
        sink: impl AsyncWrite + Send + Unpin + 'static,
        write_timeout: Option<std::time::Duration>,
    ) -> Self {
        Writer {
            outbox: hotl_rpc::Outbox::start(
                sink,
                hotl_rpc::OutboxConfig {
                    stream_queue: STREAM_QUEUE_LINES,
                    reply_queue_bytes: REPLY_QUEUE_BYTES,
                    write_timeout,
                },
            ),
            streaming: false,
            client: Arc::default(),
            seen: None,
            connection: Arc::default(),
            seen_connection: None,
        }
    }

    pub(super) fn streaming(&self) -> Writer {
        Writer {
            streaming: true,
            ..self.clone()
        }
    }

    pub(super) fn linked(&self) -> Writer {
        Writer {
            seen: None,
            seen_connection: Some(self.connection.load(std::sync::atomic::Ordering::SeqCst)),
            ..self.clone()
        }
    }

    fn keep(&self) -> impl Fn() -> bool + Send + 'static {
        let (seen, client) = (self.seen, Arc::clone(&self.client));
        let (seen_connection, connection) = (self.seen_connection, Arc::clone(&self.connection));
        move || !moved(seen, &client) && !moved(seen_connection, &connection)
    }

    pub(super) fn stamped(&self) -> Writer {
        self.stamped_for(self.client())
    }

    pub(super) fn stamped_for(&self, client: u64) -> Writer {
        Writer {
            seen: Some(client),
            ..self.clone()
        }
    }

    pub(super) fn client(&self) -> u64 {
        self.seen
            .unwrap_or_else(|| self.client.load(std::sync::atomic::Ordering::SeqCst))
    }

    pub(crate) async fn next_client(
        &self,
        new_connection: bool,
        change: impl FnOnce() + Send + 'static,
    ) {
        let client = Arc::clone(&self.client);
        let connection = Arc::clone(&self.connection);
        self.outbox
            .between_lines(move || {
                change();
                client.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if new_connection {
                    connection.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                }
            })
            .await;
    }

    pub(crate) async fn drained(&self, limit: std::time::Duration) {
        let _ = tokio::time::timeout(limit, self.outbox.flushed()).await;
    }

    pub(super) fn reinitialized(&self) {
        self.client
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

#[derive(Serialize)]
struct ExtParams<'a> {
    #[serde(rename = "sessionId")]
    session_id: &'a str,
    update: Value,
}

#[derive(Serialize)]
struct ReplayParams<'a, U> {
    #[serde(rename = "sessionId")]
    session_id: &'a str,
    update: &'a U,
}

pub(super) async fn replay(
    writer: &Writer,
    session_id: &str,
    history: &[hotl_types::Item],
    ext: bool,
) {
    let ext_method = hotl_wire::ext::ext("session/update");
    for out in crate::acp_map::replay_updates(history, ext) {
        let line = match &out {
            crate::acp_map::Outgoing::Update(update) => hotl_rpc::encode(
                &hotl_rpc::Notification::new("session/update", ReplayParams { session_id, update }),
            ),
            crate::acp_map::Outgoing::Ext(update) => hotl_rpc::encode(
                &hotl_rpc::Notification::new(&ext_method, ReplayParams { session_id, update }),
            ),
        };
        let Ok(line) = line else {
            continue;
        };
        if writer.outbox.stream_if(line, writer.keep()).await.is_err() {
            return;
        }
    }
}

pub(super) async fn notify_ext(writer: &Writer, session_id: &str, update: Value) {
    let method = hotl_wire::ext::ext("session/update");
    send(
        writer,
        &hotl_rpc::Notification::new(&method, ExtParams { session_id, update }),
    )
    .await;
}

pub(crate) async fn send_update(writer: &Writer, session_id: &str, update: SessionUpdate) {
    let params = SessionNotification {
        session_id: session_id.to_string(),
        update,
    };
    send(
        writer,
        &hotl_rpc::Notification::new("session/update", &params),
    )
    .await;
}

pub(crate) async fn reply_ok(writer: &Writer, id: Value, result: &impl Serialize) {
    send(writer, &hotl_rpc::Response::new(&id, result)).await;
}

pub(crate) async fn reply_err(writer: &Writer, id: Value, code: i64, message: &str) {
    reply_error(writer, id, ErrorObject::new(code, message)).await;
}

pub(super) async fn reply_error(writer: &Writer, id: Value, error: ErrorObject) {
    send(writer, &hotl_rpc::ErrorResponse::new(&id, error)).await;
}

pub(crate) async fn send(writer: &Writer, msg: &impl Serialize) {
    let Ok(line) = hotl_rpc::encode(msg) else {
        return;
    };
    send_line(writer, line).await;
}

pub(crate) async fn send_line(writer: &Writer, line: Vec<u8>) {
    let keep = writer.keep();
    let _ = if writer.streaming {
        writer.outbox.stream_if(line, keep).await
    } else {
        writer.outbox.send_if(line, keep)
    };
}
