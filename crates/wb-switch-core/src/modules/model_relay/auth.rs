use axum::http::HeaderMap;
use subtle::ConstantTimeEq;

use super::errors;
use super::Protocol;

pub fn host_header_allowed(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    if h.is_empty() || h.contains('[') {
        return false;
    }
    let name = h.split(':').next().unwrap_or("");
    name == "127.0.0.1" || name == "localhost"
}

pub fn origin_header_allowed(origin: &str) -> bool {
    let lower = origin.trim().to_ascii_lowercase();
    if lower == "null" || lower.is_empty() {
        return false;
    }
    let rest = if let Some(rest) = lower.strip_prefix("http://") {
        rest
    } else if let Some(rest) = lower.strip_prefix("https://") {
        rest
    } else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() {
        return false;
    }
    let host = authority.split(':').next().unwrap_or("");
    host == "127.0.0.1" || host == "localhost"
}

pub fn extract_presented_token(headers: &HeaderMap) -> Option<&str> {
    if let Some(s) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if s.len() > 7
            && s.get(..7)
                .map(|p| p.eq_ignore_ascii_case("bearer "))
                .unwrap_or(false)
        {
            if let Some(token) = s.get(7..).map(str::trim).filter(|t| !t.is_empty()) {
                return Some(token);
            }
        }
    }
    headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(crate) fn protocol_for_path(path: &str) -> Protocol {
    if path == "/v1/messages" || path.starts_with("/v1/messages/") {
        Protocol::Anthropic
    } else {
        Protocol::OpenAi
    }
}

pub async fn guard_mw(
    axum::extract::State(service): axum::extract::State<std::sync::Arc<super::RelayService>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse;

    let protocol = protocol_for_path(req.uri().path());
    let host_ok = req
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(host_header_allowed)
        .unwrap_or(false);
    if !host_ok {
        return errors::local_error_response(
            protocol,
            403,
            "forbidden_origin",
            "forbidden",
            "Host header rejected",
            None,
        )
        .into_response();
    }
    if let Some(origin) = req
        .headers()
        .get(axum::http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    {
        if !origin_header_allowed(origin) {
            return errors::local_error_response(
                protocol,
                403,
                "forbidden_origin",
                "forbidden",
                "Origin header rejected",
                None,
            )
            .into_response();
        }
    }
    if req.uri().path() != "/healthz" {
        let expected = service.config_snapshot().await.token;
        let presented = extract_presented_token(req.headers());
        let ok = !expected.is_empty()
            && presented
                .map(|p| !p.is_empty() && bool::from(p.as_bytes().ct_eq(expected.as_bytes())))
                .unwrap_or(false);
        if !ok {
            let err_type = if protocol == Protocol::OpenAi {
                "invalid_request_error"
            } else {
                "authentication_error"
            };
            return errors::local_error_response(
                protocol,
                401,
                "invalid_local_token",
                err_type,
                "invalid local relay token",
                None,
            )
            .into_response();
        }
    }
    next.run(req).await
}
