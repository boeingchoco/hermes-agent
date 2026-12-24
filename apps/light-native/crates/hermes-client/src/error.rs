//! Every failure of the net layer: a stable reason for code, and an English text that is safe to show.

use serde_json::Value;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Clone, Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The typed address or a header cannot be used.
    #[error("{0}")]
    Address(String),
    #[error("The gateway is not connected.")]
    Offline,
    /// The request left, the answer never came. It may have taken effect.
    #[error("The connection to the gateway was lost.")]
    ConnectionLost,
    #[error("The gateway took too long to answer.")]
    Timeout,
    #[error("The gateway cannot be reached: {0}")]
    Network(String),
    /// The web server answers, the gateway process behind it does not run yet.
    #[error("Hermes is still starting there.")]
    Starting,
    #[error("The secure connection failed: {0}")]
    Tls(String),
    #[error("Sign in again.")]
    SignInRequired,
    /// Wrong token, user name or password.
    #[error("The gateway did not accept this sign-in.")]
    BadCredentials,
    #[error("A proxy in front of the gateway wants its own sign-in.")]
    ProxySignIn,
    #[error("{0}")]
    Incompatible(String),
    #[error("Cancelled.")]
    Cancelled,
    /// Refused here, nothing was sent.
    #[error("{0}")]
    Invalid(String),
    #[error("{message}")]
    Rpc { code: i64, reason: String, message: String, data: Value },
    #[error("{message}")]
    Http { status: u16, reason: String, message: String },
    #[error("The gateway sent an unexpected answer: {0}")]
    Protocol(String),
    #[error("Saved connections: {0}")]
    Storage(String),
}

impl Error {
    /// Stable id for code and translations. Server refusals keep the server's own reason.
    pub fn reason(&self) -> &str {
        match self {
            Error::Address(_) => "bad_address",
            Error::Offline => "offline",
            Error::ConnectionLost => "connection_lost",
            Error::Timeout => "timeout",
            Error::Network(_) => "unreachable",
            Error::Starting => "starting",
            Error::Tls(_) => "tls",
            Error::SignInRequired => "sign_in_required",
            Error::BadCredentials => "bad_credentials",
            Error::ProxySignIn => "proxy_sign_in",
            Error::Incompatible(_) => "incompatible",
            Error::Cancelled => "cancelled",
            Error::Invalid(_) => "invalid",
            Error::Rpc { reason, .. } | Error::Http { reason, .. } => reason,
            Error::Protocol(_) => "protocol",
            Error::Storage(_) => "storage",
        }
    }

    /// The same request may succeed later without the user changing anything.
    pub fn is_transient(&self) -> bool {
        match self {
            Error::Offline | Error::ConnectionLost | Error::Timeout | Error::Network(_) | Error::Starting => true,
            Error::Http { status, .. } => *status >= 500 || *status == 429,
            Error::Rpc { reason, .. } => reason == "runtime_draining",
            _ => false,
        }
    }

    /// Connecting again by itself is pointless until the user acts.
    pub(crate) fn is_final(&self) -> bool {
        matches!(self, Error::SignInRequired | Error::BadCredentials | Error::Incompatible(_))
    }

    /// From the `error` member of a JSON-RPC answer.
    pub(crate) fn rpc(error: &Value) -> Error {
        let code = error["code"].as_i64().unwrap_or_default();
        let text = error["message"].as_str().unwrap_or_default();
        let data = error["data"].clone();
        let reason = match data["reason"].as_str() {
            Some(reason) => reason.to_owned(),
            None if code == -32601 => "unknown_method".into(),
            None => slug(text).unwrap_or("internal_error").into(),
        };
        let message = match data["detail"].as_str() {
            Some(detail) => detail.to_owned(),
            None => explain(&reason).map_or_else(|| text.to_owned(), str::to_owned),
        };
        Error::Rpc { code, reason, message, data }
    }

    /// From the status and JSON body of a refused HTTP request.
    pub(crate) fn http(status: u16, body: &Value) -> Error {
        // FastAPI answers 422 with a list of problems instead of a text.
        let detail = match &body["detail"] {
            Value::Array(problems) => problems.iter().filter_map(|p| p["msg"].as_str()).collect::<Vec<_>>().join(", "),
            other => other.as_str().or_else(|| body["error"].as_str()).unwrap_or_default().to_owned(),
        };
        let reason = (body["reason"].as_str().and_then(slug))
            .or_else(|| slug(&detail))
            .or_else(|| body["error"].as_str().and_then(slug))
            .map_or_else(|| format!("http_{status}"), str::to_owned);
        let message = match explain(&reason) {
            Some(text) => text.to_owned(),
            None if detail.is_empty() => format!("The gateway answered with HTTP {status}."),
            None => detail,
        };
        Error::Http { status, reason, message }
    }

    /// From a close frame of the live socket.
    pub(crate) fn closed(code: u16, reason: &str) -> Error {
        match code {
            4401 => Error::SignInRequired,
            4513 if reason.contains("profile_unknown") => {
                Error::Incompatible("The gateway does not know this profile.".into())
            }
            4513 if reason.contains("protocol_mismatch") => Error::Incompatible(
                "The gateway and its web server have different versions. Restart Hermes there.".into(),
            ),
            4513 if reason.contains(": gateway_") || reason.contains("dial_timeout") => Error::Starting,
            4513 | 4514 | 1013 => Error::Network("Hermes is starting or restarting there".into()),
            _ => Error::ConnectionLost,
        }
    }
}

/// `"client_upgrade_required: this app ..."` and `"revision_conflict"` start with a machine-readable word.
fn slug(text: &str) -> Option<&str> {
    let word = text.split(':').next()?;
    let fits = word.contains('_') && word.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
    (fits || matches!(text, "unauthenticated")).then_some(word)
}

fn explain(reason: &str) -> Option<&'static str> {
    Some(match reason {
        "not_found" => "This no longer exists on the gateway.",
        "revision_conflict" => "It was changed somewhere else at the same time. Try again.",
        "stale_generation" => "The reply already ended.",
        "session_busy" => "A reply is running. Wait for it or stop it first.",
        "session_read_only" => "This conversation can be read here but not continued.",
        "request_failed" => "The gateway refused this change.",
        "permission_denied" => "The gateway does not allow this.",
        "profile_mismatch" => "The gateway does not know this profile.",
        "runtime_draining" => "The gateway is restarting. Try again in a moment.",
        "storage_unavailable" => "The gateway cannot write to its disk.",
        "unsupported_command" => "The gateway does not know this command.",
        "fast_unavailable" => "This model has no fast mode.",
        "admission_conflict" => "This message was already delivered.",
        "client_upgrade_required" => "This app does not match the gateway version.",
        "unknown_method" => "This gateway does not support that.",
        "internal_error" => "The gateway had an internal error.",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rpc_errors_keep_the_server_reason() {
        let error = Error::rpc(&json!({"code":4001,"message":"revision_conflict",
            "data":{"reason":"revision_conflict","revision":5,"execution_generation":4}}));
        assert_eq!(error.reason(), "revision_conflict");
        assert!(matches!(&error, Error::Rpc { data, .. } if data["revision"] == 5));

        let detail =
            Error::rpc(&json!({"code":4001,"message":"session_read_only","data":{"reason":"session_read_only",
            "detail":"this stored conversation can be read but not continued; start a new chat"}}));
        assert!(detail.to_string().starts_with("this stored conversation"));

        assert_eq!(Error::rpc(&json!({"code":-32603,"message":"internal error"})).reason(), "internal_error");
        assert_eq!(Error::rpc(&json!({"code":-32601,"message":"unknown method: x"})).reason(), "unknown_method");
        assert_eq!(Error::rpc(&json!("nonsense")).reason(), "internal_error");
    }

    #[test]
    fn http_errors_come_in_many_shapes() {
        let reason = |status, body: Value| Error::http(status, &body).reason().to_owned();
        assert_eq!(reason(401, json!({"detail":"Unauthorized"})), "http_401");
        assert_eq!(reason(409, json!({"detail":"revision_conflict"})), "revision_conflict");
        assert_eq!(
            reason(409, json!({"detail":"client_upgrade_required: this app is out of sync"})),
            "client_upgrade_required"
        );
        assert_eq!(
            reason(
                401,
                json!({"error":"session_expired","detail":"Unauthorized","reason":"invalid_or_expired_session"})
            ),
            "invalid_or_expired_session"
        );
        let missing = Error::http(422, &json!({"detail":[{"msg":"Field required"},{"msg":"Too long"}]}));
        assert_eq!(missing.to_string(), "Field required, Too long");
        assert_eq!(Error::http(502, &Value::Null).to_string(), "The gateway answered with HTTP 502.");
        assert!(Error::http(502, &Value::Null).is_transient());
        assert!(!Error::http(404, &json!({"detail":"Session not found"})).is_transient());
    }

    #[test]
    fn close_codes_say_whether_to_try_again() {
        assert!(Error::closed(4401, "Signed out").is_final());
        assert!(Error::closed(4513, "gateway_unavailable: profile_unknown").is_final());
        let starting = Error::closed(4513, "gateway_unavailable: gateway_starting:deadline");
        assert_eq!(starting.reason(), "starting");
        assert!(starting.is_transient() && !starting.is_final());
        let refused = Error::closed(4513, "gateway_unavailable: dial_refused");
        assert_eq!(refused.reason(), "unreachable");
        assert!(!Error::closed(4514, "").is_final());
        assert!(!Error::closed(1011, "").is_final());
    }
}
