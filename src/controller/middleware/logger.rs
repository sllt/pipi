//! Logger Middleware
//!
//! This middleware provides logging functionality for HTTP requests. It uses
//! `TraceLayer` to log detailed information about each request, such as the
//! HTTP method, URI, version, user agent, and an associated request ID.
//! Additionally, it integrates the application's runtime environment
//! into the log context, allowing environment-specific logging (e.g.,
//! "development", "production").

use axum::{extract::MatchedPath, http, Router as AXRouter};
use serde::{Deserialize, Serialize};
use tower_http::{add_extension::AddExtensionLayer, trace::TraceLayer};

use crate::{
    app::AppContext,
    controller::middleware::{request_id::PipiRequestId, MiddlewareLayer},
    environment::Environment,
    Result,
};

const REDACTED: &str = "[REDACTED]";
const SENSITIVE_ROUTE_PARAM_KEYWORDS: &[&str] = &["token", "secret", "key", "code", "password"];
const SENSITIVE_PATH_PREFIX_SEGMENTS: &[&str] = &["verify", "magic-link", "reset", "token"];
const SENSITIVE_QUERY_KEYWORDS: &[&str] = &[
    "token",
    "key",
    "secret",
    "pass",
    "pwd",
    "code",
    "sig",
    "auth",
    "credential",
];

fn is_sensitive_param_segment(route_segment: &str) -> bool {
    let inner = route_segment
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .or_else(|| route_segment.strip_prefix(':'));
    inner.is_some_and(|name| {
        let lower = name.to_ascii_lowercase();
        SENSITIVE_ROUTE_PARAM_KEYWORDS
            .iter()
            .any(|kw| lower.contains(kw))
    })
}

fn is_sensitive_query_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    SENSITIVE_QUERY_KEYWORDS.iter().any(|kw| lower.contains(kw))
}

fn sanitize_path(path: &str, matched_route: Option<&str>) -> String {
    let leading_slash = path.starts_with('/');
    let path_segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
    let route_segments: Option<Vec<&str>> =
        matched_route.map(|r| r.trim_start_matches('/').split('/').collect());

    let mut sanitized = Vec::with_capacity(path_segments.len());
    for (idx, seg) in path_segments.iter().enumerate() {
        let redact_by_route = route_segments
            .as_ref()
            .and_then(|r| r.get(idx))
            .is_some_and(|route_seg| is_sensitive_param_segment(route_seg));
        let redact_by_prev_segment = idx > 0
            && !seg.is_empty()
            && SENSITIVE_PATH_PREFIX_SEGMENTS
                .iter()
                .any(|prefix| path_segments[idx - 1].eq_ignore_ascii_case(prefix));

        if redact_by_route || redact_by_prev_segment {
            sanitized.push(REDACTED);
        } else {
            sanitized.push(*seg);
        }
    }

    if leading_slash {
        format!("/{}", sanitized.join("/"))
    } else {
        sanitized.join("/")
    }
}

fn sanitize_query(query: &str) -> String {
    query
        .split('&')
        .map(|pair| {
            if let Some((key, _value)) = pair.split_once('=') {
                if is_sensitive_query_key(key) {
                    format!("{key}={REDACTED}")
                } else {
                    pair.to_string()
                }
            } else if is_sensitive_query_key(pair) {
                format!("{pair}={REDACTED}")
            } else {
                pair.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

#[must_use]
pub(crate) fn sanitize_uri_for_log(uri: &http::Uri, matched_route: Option<&str>) -> String {
    let path = sanitize_path(uri.path(), matched_route);
    match uri.query() {
        Some(q) if !q.is_empty() => format!("{path}?{}", sanitize_query(q)),
        _ => path,
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Config {
    #[serde(default)]
    pub enable: bool,
}

/// [`Middleware`] struct responsible for logging HTTP requests.
#[derive(Serialize, Debug)]
pub struct Middleware {
    config: Config,
    environment: Environment,
}

/// Creates a new instance of [`Middleware`] by cloning the [`Config`]
/// configuration.
#[must_use]
pub fn new(config: &Config, environment: &Environment) -> Middleware {
    Middleware {
        config: config.clone(),
        environment: environment.clone(),
    }
}

impl MiddlewareLayer for Middleware {
    /// Returns the name of the middleware
    fn name(&self) -> &'static str {
        "logger"
    }

    /// Returns whether the middleware is enabled or not
    fn is_enabled(&self) -> bool {
        self.config.enable
    }

    fn config(&self) -> serde_json::Result<serde_json::Value> {
        serde_json::to_value(self)
    }

    /// Applies the logger middleware to the application router by adding layers
    /// for:
    ///
    /// - `TraceLayer`: Logs detailed information about each HTTP request.
    /// - `AddExtensionLayer`: Adds the current environment to the request
    ///   extensions, making it accessible to the `TraceLayer` for logging.
    ///
    /// The `TraceLayer` is customized with `make_span_with` to extract
    /// request-specific details like method, URI, version, user agent, and
    /// request ID, then create a tracing span for the request.
    fn apply(&self, app: AXRouter<AppContext>) -> Result<AXRouter<AppContext>> {
        Ok(app
            .layer(
                TraceLayer::new_for_http().make_span_with(|request: &http::Request<_>| {
                    let ext = request.extensions();
                    let request_id = ext
                        .get::<PipiRequestId>()
                        .map_or_else(|| "req-id-none".to_string(), |r| r.get().to_string());
                    let user_agent = request
                        .headers()
                        .get(axum::http::header::USER_AGENT)
                        .map_or("", |h| h.to_str().unwrap_or(""));

                    let env: String = request
                        .extensions()
                        .get::<Environment>()
                        .map(std::string::ToString::to_string)
                        .unwrap_or_default();

                    let matched_route = request
                        .extensions()
                        .get::<MatchedPath>()
                        .map(MatchedPath::as_str);
                    let sanitized_uri = sanitize_uri_for_log(request.uri(), matched_route);

                    tracing::error_span!(
                        "http-request",
                        "http.method" = tracing::field::display(request.method()),
                        "http.uri" = tracing::field::display(&sanitized_uri),
                        "http.route" = tracing::field::display(matched_route.unwrap_or("")),
                        "http.version" = tracing::field::debug(request.version()),
                        "http.user_agent" = tracing::field::display(user_agent),
                        "environment" = tracing::field::display(env),
                        request_id = tracing::field::display(request_id),
                    )
                }),
            )
            .layer(AddExtensionLayer::new(self.environment.clone())))
    }
}

#[cfg(test)]
mod tests {
    use axum::http::Uri;

    use super::sanitize_uri_for_log;

    #[test]
    fn redacts_sensitive_path_and_query_tokens() {
        let uri: Uri = "/api/auth/verify/secret-tok-123?page=2&token=jwt-abc&code=999"
            .parse()
            .unwrap();
        assert_eq!(
            sanitize_uri_for_log(&uri, Some("/api/auth/verify/{token}")),
            "/api/auth/verify/[REDACTED]?page=2&token=[REDACTED]&code=[REDACTED]"
        );

        let magic_uri: Uri = "/api/auth/magic-link/one-time-secret".parse().unwrap();
        assert_eq!(
            sanitize_uri_for_log(&magic_uri, None),
            "/api/auth/magic-link/[REDACTED]"
        );
    }

    #[test]
    fn preserves_benign_paths_and_queries() {
        let uri: Uri = "/api/posts/42?page=3&sort=desc".parse().unwrap();
        assert_eq!(
            sanitize_uri_for_log(&uri, Some("/api/posts/{id}")),
            "/api/posts/42?page=3&sort=desc"
        );
    }
}
