use super::*;

mod ext;
mod standard;

pub(super) type RpcError = ErrorObject;

pub(super) fn invalid(message: impl Into<String>) -> RpcError {
    ErrorObject::new(codes::INVALID_PARAMS, message)
}

pub(super) fn not_found(message: impl Into<String>) -> RpcError {
    ErrorObject::new(codes::NOT_FOUND, message)
}

pub(super) fn internal(message: impl Into<String>) -> RpcError {
    ErrorObject::new(codes::INTERNAL, message)
}

pub(super) fn no_session() -> RpcError {
    not_found("no session — call session/new first")
}

pub(super) fn params<T: serde::de::DeserializeOwned>(msg: &Value) -> Result<T, serde_json::Error> {
    serde_json::from_value(msg.get("params").cloned().unwrap_or(Value::Null))
}

pub(super) fn text_param<'a>(msg: &'a Value, name: &str) -> Option<&'a str> {
    msg.get("params")
        .and_then(|p| p.get(name))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

impl Connection {
    pub(super) fn session(&self) -> Result<&SessionState, RpcError> {
        self.session.as_ref().ok_or_else(no_session)
    }

    pub(super) fn session_for(&self, method: &str) -> Result<&SessionState, RpcError> {
        self.session
            .as_ref()
            .ok_or_else(|| not_found(format!("{method} requires an open session")))
    }

    pub(super) async fn handle_request(&mut self, msg: &Value) {
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        if let Err(error) = self.dispatch(method, msg, id.clone()).await {
            reply_error(&self.writer, id, error).await;
        }
    }

    async fn dispatch(&mut self, method: &str, msg: &Value, id: Value) -> Result<(), RpcError> {
        match method {
            "initialize" => self.initialize(msg, id).await,
            "authenticate" => self.authenticate(msg, id).await,
            "session/new" => self.open(method, msg, id).await,
            "session/load" => self.open(method, msg, id).await,
            "session/resume" => self.open(method, msg, id).await,
            "_hotl/session/fork" => self.open(method, msg, id).await,
            "session/list" => self.list(msg, id).await,
            "session/close" => self.close_session(msg, id).await,
            "session/prompt" => self.prompt(msg, id).await,
            "session/cancel" => self.cancel(msg, id).await,
            "session/set_mode" => self.set_mode(msg, id).await,
            "session/set_config_option" => self.set_config_option(msg, id).await,
            "_hotl/session/stop" => self.stop(id).await,
            "_hotl/session/rename" => self.rename(msg, id).await,
            "_hotl/session/set_color" => self.set_color(msg, id).await,
            "_hotl/session/set_goal" => self.set_goal(msg, id).await,
            "_hotl/session/remember" => self.remember(msg, id).await,
            "_hotl/session/steer" => self.steer(msg, id).await,
            "_hotl/session/shell_note" => self.shell_note(msg, id).await,
            "_hotl/session/fold" => self.fold(msg, id).await,
            "_hotl/session/reload_config" => self.reload_config(id).await,
            "_hotl/session/aside" => self.aside(msg, id).await,
            "_hotl/session/context" => self.context(id).await,
            "_hotl/session/workflows" => self.workflows(id).await,
            "_hotl/session/jobs" => self.jobs(id).await,
            "_hotl/session/children" => self.children(id).await,
            "_hotl/session/children/stop" => self.stop_child(msg, id).await,
            "_hotl/session/jobs/stop" => self.stop_job(msg, id).await,
            "_hotl/session/permissions" => self.permissions(id).await,
            "_hotl/session/permissions/forget" => self.forget(msg, id).await,
            other => Err(ErrorObject::new(
                codes::METHOD_NOT_FOUND,
                format!("unknown method `{other}`"),
            )),
        }
    }
}
