//! Regression coverage for PIPI-002 through real Axum routes, without sockets.

use std::backtrace::Backtrace;

use axum::{
    body::{to_bytes, Body},
    http::{header::CONTENT_TYPE, Request, StatusCode},
    routing::{get, post},
    Router,
};
use pipi::{
    controller::{ErrorDetail, Json},
    Error,
};
use rstest::rstest;
use serde::Deserialize;
use serde_json::{json, Value};
use tower::ServiceExt;

fn with_backtraces(mut error: Error, depth: u8) -> Error {
    for _ in 0..depth {
        // Construct wrappers without changing the process-wide RUST_BACKTRACE.
        error = Error::WithBacktrace {
            inner: Box::new(error),
            backtrace: Box::new(Backtrace::disabled()),
        };
    }
    error
}

fn error_for_case(case: &str) -> Error {
    match case {
        "not_found" => Error::NotFound,
        "unauthorized" => Error::Unauthorized("internal authentication detail".to_string()),
        "internal" => Error::InternalServerError,
        "fallback" => Error::Message("internal database detail".to_string()),
        "bad_request" => Error::BadRequest("invalid input".to_string()),
        "custom" => Error::CustomError(
            StatusCode::TOO_MANY_REQUESTS,
            ErrorDetail::new("rate_limited", "Try again later"),
        ),
        "validation" => Error::Validation(
            serde_json::from_value(json!({
                "errors": {
                    "email": [{"code": "email", "message": "Invalid email", "params": {}}]
                }
            }))
            .expect("valid validation fixture"),
        ),
        _ => panic!("unknown error case: {case}"),
    }
}

#[rstest]
#[case::not_found("not_found", StatusCode::NOT_FOUND, json!({
    "error": "not_found", "description": "Resource was not found"
}))]
#[case::unauthorized("unauthorized", StatusCode::UNAUTHORIZED, json!({
    "error": "unauthorized", "description": "You do not have permission to access this resource"
}))]
#[case::internal("internal", StatusCode::INTERNAL_SERVER_ERROR, json!({
    "error": "internal_server_error", "description": "Internal Server Error"
}))]
#[case::fallback("fallback", StatusCode::INTERNAL_SERVER_ERROR, json!({
    "error": "internal_server_error", "description": "Internal Server Error"
}))]
#[case::bad_request("bad_request", StatusCode::BAD_REQUEST, json!({
    "error": "Bad Request", "description": "invalid input"
}))]
#[case::custom("custom", StatusCode::TOO_MANY_REQUESTS, json!({
    "error": "rate_limited", "description": "Try again later"
}))]
#[case::validation("validation", StatusCode::BAD_REQUEST, json!({
    "errors": {"email": [{"code": "email", "message": "Invalid email"}]}
}))]
#[tokio::test]
async fn backtrace_preserves_http_response(
    #[case] case: &'static str,
    #[case] status: StatusCode,
    #[case] expected: Value,
    #[values(0, 1, 2)] depth: u8,
) {
    let app = Router::new().route(
        "/",
        get(move || async move { with_backtraces(error_for_case(case), depth) }),
    );
    let response = app
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .expect("route response");

    assert_eq!(response.status(), status);
    assert_eq!(response.headers()[CONTENT_TYPE], "application/json");
    let body = to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("response body");
    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap(), expected);
}

#[derive(Deserialize)]
struct Input {
    name: String,
}

#[rstest]
#[case::malformed("{", StatusCode::BAD_REQUEST)]
#[case::invalid_schema("{}", StatusCode::UNPROCESSABLE_ENTITY)]
#[tokio::test]
async fn backtrace_preserves_json_rejection(
    #[case] body: &'static str,
    #[case] status: StatusCode,
    #[values(0, 1, 2)] depth: u8,
) {
    let app = Router::new().route(
        "/",
        post(move |payload: Result<Json<Input>, Error>| async move {
            payload
                .map(|Json(input)| Json(input.name))
                .map_err(|error| with_backtraces(error, depth))
        }),
    );
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/")
                .header(CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .expect("route response");

    assert_eq!(response.status(), status);
    let body = to_bytes(response.into_body(), 64 * 1024)
        .await
        .expect("response body");
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap(),
        json!({"error": "Bad Request"})
    );
}
