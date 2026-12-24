use std::error::Error;
use std::fmt;

use axum::{
    extract::Request,
    http::{HeaderMap, HeaderValue},
    middleware::Next,
    response::Response,
};
use tracing::warn;
use uuid::Uuid;

const CORRELATION_ID_HEADER: &str = "X-Correlation-ID";

/// Errors produced while attaching the correlation id to a response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CorrelationIdError {
    /// The correlation id cannot be represented as an HTTP header value.
    InvalidHeaderValue {
        correlation_id: String,
        reason: String,
    },
}

impl fmt::Display for CorrelationIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CorrelationIdError::InvalidHeaderValue {
                correlation_id,
                reason,
            } => write!(
                f,
                "correlation id {correlation_id:?} is not a valid header value: {reason}"
            ),
        }
    }
}

impl Error for CorrelationIdError {}

/// Convert a correlation id into an [`HeaderValue`] without panicking.
///
/// Correlation ids normally originate from a UUID or from an already parsed
/// request header, both of which are always representable. The conversion is
/// still performed fallibly so that an id that is not representable as a
/// header value surfaces as [`CorrelationIdError`] instead of a runtime
/// panic (issue #1194).
fn correlation_header_value(correlation_id: &str) -> Result<HeaderValue, CorrelationIdError> {
    HeaderValue::from_str(correlation_id).map_err(|err| CorrelationIdError::InvalidHeaderValue {
        correlation_id: correlation_id.to_string(),
        reason: err.to_string(),
    })
}

pub async fn correlation_middleware(
    headers: HeaderMap,
    mut request: Request,
    next: Next,
) -> Response {
    let correlation_id = headers
        .get(CORRELATION_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    request.extensions_mut().insert(correlation_id.clone());

    let mut response = next.run(request).await;
    // Attach the correlation id fallibly: an unrepresentable id is reported as
    // a typed error and logged rather than unwrapping into a panic (#1194).
    match correlation_header_value(&correlation_id) {
        Ok(value) => {
            response
                .headers_mut()
                .insert(CORRELATION_ID_HEADER, value);
        }
        Err(error) => {
            warn!(error = %error, "failed to attach correlation id header");
        }
    }

    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{middleware, routing::get, Router};

    #[test]
    fn correlation_header_value_accepts_uuid_and_empty_ids() {
        let uuid_like = "0b9c5a1e-6f2f-4a6d-9a64-2f2f6a5f1f0f";
        let value = correlation_header_value(uuid_like).expect("uuid id should be valid");
        assert_eq!(value, HeaderValue::from_static(uuid_like));

        // Boundary: an empty id is still a representable header value.
        let empty = correlation_header_value("").expect("empty id should be valid");
        assert_eq!(empty, HeaderValue::from_static(""));
    }

    #[test]
    fn correlation_header_value_accepts_large_boundary_id() {
        // Boundary: a maximal-length but representable id must round-trip.
        let large = "a".repeat(8192);
        let value = correlation_header_value(&large).expect("large valid id should be accepted");
        assert_eq!(value.to_str().unwrap(), large);
    }

    #[test]
    fn correlation_header_value_rejects_header_injection() {
        // Negative branch for the previously panicking unwrap path (#1194).
        for invalid in ["id\r\nX-Injected: 1", "id\nx", "id\u{0}x"] {
            let error = correlation_header_value(invalid)
                .err()
                .expect("control characters must be rejected");
            assert!(matches!(
                error,
                CorrelationIdError::InvalidHeaderValue { .. }
            ));
            assert!(error.to_string().contains("not a valid header value"));
        }
    }

    #[test]
    fn correlation_id_error_display_is_descriptive() {
        let error = CorrelationIdError::InvalidHeaderValue {
            correlation_id: "bad\nid".to_string(),
            reason: "invalid HTTP header value".to_string(),
        };
        let rendered = error.to_string();
        assert!(rendered.contains("bad\\nid"));
        assert!(rendered.contains("invalid HTTP header value"));
    }

    #[tokio::test]
    async fn correlation_middleware_propagates_client_header_on_happy_path() {
        use tokio::net::TcpListener;

        let app = Router::new()
            .route("/ping", get(|| async { "pong" }))
            .layer(middleware::from_fn(correlation_middleware));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let response = reqwest::Client::new()
            .get(format!("http://{addr}/ping"))
            .header("X-Correlation-ID", "req-scope-id")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get("x-correlation-id")
                .and_then(|v| v.to_str().ok()),
            Some("req-scope-id")
        );
    }
}
