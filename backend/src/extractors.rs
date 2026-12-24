use axum::{
    async_trait,
    extract::{FromRequest, Request},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::de::DeserializeOwned;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::types::ErrorResponse;

const MAX_PAYLOAD_SIZE: u64 = 1_048_576; // 1 MB

/// Maximum accepted length for a single header value (e.g. `Content-Type`).
/// Longer values are rejected before any parsing to bound work on attacker
/// controlled input.
const MAX_HEADER_VALUE_LEN: usize = 8_192;

/// Maximum accepted length for a single string field inside a JSON body.
/// This bounds memory use and rejects pathological inputs early.
const MAX_FIELD_LEN: usize = 65_536;

/// Build the standard `422 Unprocessable Entity` rejection used for malformed
/// request bodies.
fn unprocessable(message: impl Into<String>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(ErrorResponse {
            error: message.into(),
            code: Some(422),
        }),
    )
        .into_response()
}

/// Build the standard `413 Payload Too Large` rejection.
fn payload_too_large() -> Response {
    (
        StatusCode::PAYLOAD_TOO_LARGE,
        Json(ErrorResponse {
            error: format!(
                "Request payload exceeds maximum size of {} bytes",
                MAX_PAYLOAD_SIZE
            ),
            code: Some(413),
        }),
    )
        .into_response()
}

/// Typed fail-closed rejection used when the configured payload cap cannot be
/// represented in the platform's `usize` width. Returning this deterministic
/// bounds error prevents a truncated limit from silently admitting oversized
/// request bodies.
fn payload_limit_unrepresentable() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(ErrorResponse {
            error: format!(
                "Configured payload limit {} exceeds platform addressable body size",
                MAX_PAYLOAD_SIZE
            ),
            code: Some(500),
        }),
    )
        .into_response()
}

/// A shared body extractor that wraps Axum's [`Json`] extractor and emits a
/// consistent `422 Unprocessable Entity` error shape when the request body is
/// missing, not JSON, or fails to deserialise. Also validates the payload size.
///
/// Use this in place of `Json(body): Json<T>` in every route handler that
/// accepts a request body, so that validation behaviour (and the error response
/// format) cannot drift between routes.
///
/// # Example
///
/// ```rust,ignore
/// use crate::extractors::ValidatedBody;
/// use crate::types::PayRequest;
///
/// pub async fn pay_invoice(
///     State(client): State<Arc<SorobanClient>>,
///     Path(id): Path<u64>,
///     ValidatedBody(body): ValidatedBody<PayRequest>,
/// ) -> impl IntoResponse { /* … */ }
/// ```
#[derive(Debug)]
pub struct ValidatedBody<T>(pub T);

#[async_trait]
impl<T, S> FromRequest<S> for ValidatedBody<T>
where
    T: DeserializeOwned,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        // Validate Content-Length if present to reject oversized payloads early.
        // A malformed Content-Length is treated as an invalid request rather
        // than silently ignored, so it cannot be used to bypass the size check.
        if let Some(raw) = req.headers().get(header::CONTENT_LENGTH) {
            let raw = raw
                .to_str()
                .map_err(|_| unprocessable("Invalid Content-Length header"))?;
            let content_length = raw
                .trim()
                .parse::<u64>()
                .map_err(|_| unprocessable("Invalid Content-Length header"))?;
            if content_length > MAX_PAYLOAD_SIZE {
                return Err(payload_too_large());
            }
        }

        // Reject early when the Content-Type header is not application/json.
        // Axum's Json extractor already does this, but we surface a structured
        // error body instead of the plain-text default rejection.
        // A non-UTF-8 header value cannot be a valid media type, so it gets a
        // precise typed rejection instead of falling through to the generic
        // "must be JSON" error below.
        let content_type = match req.headers().get(header::CONTENT_TYPE) {
            None => "",
            Some(value) => value
                .to_str()
                .map_err(|_| unprocessable("Invalid Content-Type header"))?,
        };

        if content_type.len() > MAX_HEADER_VALUE_LEN {
            return Err(unprocessable("Content-Type header is too long"));
        }

        // Accept `application/json` with optional parameters (e.g. charset).
        let media_type = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        if media_type != "application/json" {
            return Err(unprocessable(
                "Request body must be JSON (Content-Type: application/json)",
            ));
        }

        // Enforce the size limit on the streamed body as well, since a client
        // may omit or understate Content-Length (e.g. chunked transfer).
        // The u64 cap is converted to the platform's usize width fallibly: a
        // target that cannot represent the limit fails closed with the typed
        // bounds rejection rather than truncating the cap.
        let max_payload_bytes = usize::try_from(MAX_PAYLOAD_SIZE)
            .map_err(|_| payload_limit_unrepresentable())?;

        let (parts, body) = req.into_parts();
        let bytes = axum::body::to_bytes(body, max_payload_bytes)
            .await
            .map_err(|_| payload_too_large())?;

        // Reject string fields that exceed the per-field cap before handing the
        // body to serde, bounding memory and work on hostile inputs.
        if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) {
            if json_has_oversized_field(&value) {
                return Err(unprocessable(format!(
                    "Request field exceeds maximum length of {} characters",
                    MAX_FIELD_LEN
                )));
            }
        }

        let req = Request::from_parts(parts, axum::body::Body::from(bytes));

        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(ValidatedBody(value)),
            Err(rejection) => {
                let message = rejection.body_text();
                // Classify by the extractor's status rather than by message
                // text: JSON syntax errors also mention the request "body".
                if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
                    return Err(payload_too_large());
                }
                Err(unprocessable(format!("Invalid request body: {message}")))
            }
        }
    }
}

/// Recursively check whether any string value in `value` exceeds
/// [`MAX_FIELD_LEN`]. Object keys are also bounded so a hostile body cannot
/// smuggle oversized keys past the check.
fn json_has_oversized_field(value: &serde_json::Value) -> bool {
    match value {
        serde_json::Value::String(s) => s.len() > MAX_FIELD_LEN,
        serde_json::Value::Array(items) => items.iter().any(json_has_oversized_field),
        serde_json::Value::Object(map) => map
            .iter()
            .any(|(k, v)| k.len() > MAX_FIELD_LEN || json_has_oversized_field(v)),
        _ => false,
    }
}

/// A single least-privilege permission that can be granted to a merchant API
/// key. Keys are created with an explicit set of scopes; authorization checks
/// require the key to hold the scope a route needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ApiScope {
    /// Read-only access to merchant resources.
    Read,
    /// Mutating access (create / update / delete).
    Write,
    /// Ability to register and manage webhook endpoints.
    Webhook,
}

impl ApiScope {
    /// Stable string form used for persistence and request parsing.
    pub fn as_str(&self) -> &'static str {
        match self {
            ApiScope::Read => "read",
            ApiScope::Write => "write",
            ApiScope::Webhook => "webhook",
        }
    }

    /// Parse a scope from its string form. Returns `None` for unknown values.
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "read" => Some(ApiScope::Read),
            "write" => Some(ApiScope::Write),
            "webhook" => Some(ApiScope::Webhook),
            _ => None,
        }
    }
}

/// The set of scopes granted to an API key.
///
/// A key created without explicit scopes is treated as a legacy key and is
/// granted the full set of scopes, preserving the behaviour of keys that
/// predate scoped permissions (backward compatibility).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiScopes {
    scopes: Vec<ApiScope>,
}

impl ApiScopes {
    /// Build a scope set from an explicit list of scopes.
    pub fn new<I>(scopes: I) -> Self
    where
        I: IntoIterator<Item = ApiScope>,
    {
        let mut scopes: Vec<ApiScope> = scopes.into_iter().collect();
        scopes.sort_by_key(|s| s.as_str());
        scopes.dedup();
        ApiScopes { scopes }
    }

    /// The full set of scopes, used for legacy keys created without explicit
    /// scopes so their behaviour is unchanged.
    pub fn all() -> Self {
        ApiScopes::new([ApiScope::Read, ApiScope::Write, ApiScope::Webhook])
    }

    /// Parse a scope set from string values (e.g. a request body or a stored
    /// column). Unknown values are ignored; an empty result is treated as a
    /// legacy key and granted all scopes.
    pub fn from_strings<I, S>(values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let parsed: Vec<ApiScope> = values
            .into_iter()
            .filter_map(|v| ApiScope::parse(v.as_ref()))
            .collect();
        if parsed.is_empty() {
            ApiScopes::all()
        } else {
            ApiScopes::new(parsed)
        }
    }

    /// Whether the set contains the given scope.
    pub fn contains(&self, scope: ApiScope) -> bool {
        self.scopes.contains(&scope)
    }

    /// Whether the set grants every scope in `required`.
    pub fn allows_all<I>(&self, required: I) -> bool
    where
        I: IntoIterator<Item = ApiScope>,
    {
        required.into_iter().all(|s| self.contains(s))
    }

    /// The scopes as their stable string forms, suitable for persistence.
    pub fn to_strings(&self) -> Vec<String> {
        self.scopes.iter().map(|s| s.as_str().to_string()).collect()
    }
}

impl Default for ApiScopes {
    fn default() -> Self {
        ApiScopes::all()
    }
}

/// Operator-configurable rotation policy for API keys.
///
/// `max_key_age` bounds how long a key may live before it must be rotated; a
/// value of `None` disables age-based rotation. `rotation_window` is the
/// advisory period before expiry during which clients should rotate.
#[derive(Debug, Clone, Default)]
pub struct RotationPolicy {
    /// Maximum age a key may reach before it is considered stale.
    pub max_key_age: Option<Duration>,
    /// Advisory window before expiry during which rotation is recommended.
    pub rotation_window: Option<Duration>,
}

impl RotationPolicy {
    /// Build a policy from an optional max age and rotation window.
    pub fn new(max_key_age: Option<Duration>, rotation_window: Option<Duration>) -> Self {
        RotationPolicy {
            max_key_age,
            rotation_window,
        }
    }

    /// Whether a key created at `created_at` has exceeded the max age.
    pub fn is_stale(&self, created_at: SystemTime, now: SystemTime) -> bool {
        match self.max_key_age {
            Some(max_age) => now
                .duration_since(created_at)
                .map(|age| age >= max_age)
                .unwrap_or(false),
            None => false,
        }
    }

    /// Whether a key expiring at `expires_at` is within the rotation window.
    pub fn should_rotate(&self, expires_at: SystemTime, now: SystemTime) -> bool {
        match self.rotation_window {
            Some(window) => expires_at
                .duration_since(now)
                .map(|remaining| remaining <= window)
                .unwrap_or(true),
            None => false,
        }
    }
}

/// Non-secret metadata describing an API key.
///
/// This deliberately never carries the secret key value; it only exposes
/// lifecycle information (creation, expiry, last use) and the rotation policy
/// so operators can audit keys without leaking credentials.
#[derive(Debug, Clone)]
pub struct ApiKeyMetadata {
    /// Opaque identifier for the key (never the secret itself).
    pub key_id: String,
    /// When the key was created.
    pub created_at: SystemTime,
    /// When the key expires, if it does.
    pub expires_at: Option<SystemTime>,
    /// When the key was last used to authenticate, if ever.
    pub last_used_at: Option<SystemTime>,
    /// The scopes granted to the key.
    pub scopes: ApiScopes,
    /// The rotation policy applied to the key.
    pub rotation_policy: RotationPolicy,
}

impl ApiKeyMetadata {
    /// Whether the key has expired as of `now`.
    pub fn is_expired(&self, now: SystemTime) -> bool {
        match self.expires_at {
            Some(expires_at) => now >= expires_at,
            None => false,
        }
    }

    /// Whether the key should be rotated as of `now`, either because it is
    /// within the rotation window or has exceeded the max key age.
    pub fn needs_rotation(&self, now: SystemTime) -> bool {
        if let Some(expires_at) = self.expires_at {
            if self.rotation_policy.should_rotate(expires_at, now) {
                return true;
            }
        }
        self.rotation_policy.is_stale(self.created_at, now)
    }

    /// Record a successful use of the key at `now`.
    pub fn record_use(&mut self, now: SystemTime) {
        self.last_used_at = Some(now);
    }

    /// Reject the key if it has expired as of `now`.
    pub fn ensure_not_expired(&self, now: SystemTime) -> Result<(), Response> {
        if self.is_expired(now) {
            Err((
                StatusCode::UNAUTHORIZED,
                Json(ErrorResponse {
                    error: "API key has expired".to_string(),
                    code: Some(401),
                }),
            )
                .into_response())
        } else {
            Ok(())
        }
    }

    /// Serialise the non-secret metadata for API responses.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "key_id": self.key_id,
            "created_at": system_time_to_unix(self.created_at),
            "expires_at": self.expires_at.map(system_time_to_unix),
            "last_used_at": self.last_used_at.map(system_time_to_unix),
            "scopes": self.scopes.to_strings(),
            "rotation_policy": {
                "max_key_age_secs": self.rotation_policy.max_key_age.map(|d| d.as_secs()),
                "rotation_window_secs": self.rotation_policy.rotation_window.map(|d| d.as_secs()),
            },
        })
    }
}

/// Convert a [`SystemTime`] to Unix seconds, saturating at the epoch.
fn system_time_to_unix(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The identity bucket a request is rate-limited under.
///
/// The key is derived **only** from verified credentials (the authenticated
/// merchant identity resolved by the auth layer), never from caller-controlled
/// headers such as `X-Merchant-Id` or `X-Forwarded-For`. Anonymous traffic is
/// collapsed into a single bounded bucket so it cannot be used to evade limits
/// by rotating spoofed headers.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RateLimitKey {
    /// A verified, authenticated merchant identity.
    Merchant(String),
    /// Unauthenticated / anonymous traffic (single shared bucket).
    Anonymous,
}

impl RateLimitKey {
    /// Build a rate-limit key from the *verified* merchant identity.
    ///
    /// `verified_merchant_id` must come from the auth layer (e.g. the
    /// authenticated principal resolved from a validated API key / signature),
    /// not from a request header. Any caller-supplied identity headers are
    /// intentionally ignored here so they cannot be spoofed to bypass limits.
    pub fn from_verified(verified_merchant_id: Option<&str>) -> Self {
        match verified_merchant_id {
            Some(id) if !id.trim().is_empty() => RateLimitKey::Merchant(id.to_string()),
            _ => RateLimitKey::Anonymous,
        }
    }

    /// Stable string form suitable for use as a rate-limiter bucket key.
    pub fn as_bucket(&self) -> String {
        match self {
            RateLimitKey::Merchant(id) => format!("merchant:{id}"),
            RateLimitKey::Anonymous => "anonymous".to_string(),
        }
    }
}

/// The live trusted-proxy configuration used by the rate limiter lives in the
/// crate root (`crate::TrustedProxies`); no duplicate is kept here.

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    struct Sample {
        #[allow(dead_code)]
        name: String,
    }

    fn json_request(body: &str) -> Request {
        HttpRequest::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .expect("test request must build")
    }

    async fn extract(req: Request) -> Result<ValidatedBody<Sample>, Response> {
        ValidatedBody::<Sample>::from_request(req, &()).await
    }

    #[tokio::test]
    async fn accepts_valid_json() {
        let result = extract(json_request(r#"{"name":"ok"}"#)).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn accepts_json_with_charset_parameter() {
        let req = HttpRequest::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .body(Body::from(r#"{"name":"ok"}"#))
            .expect("test request must build");
        assert!(extract(req).await.is_ok());
    }

    #[tokio::test]
    async fn rejects_missing_content_type() {
        let req = HttpRequest::builder()
            .method("POST")
            .body(Body::from(r#"{"name":"ok"}"#))
            .expect("test request must build");
        let err = extract(req).await.unwrap_err();
        assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn rejects_non_json_content_type() {
        let req = HttpRequest::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "text/plain")
            .body(Body::from(r#"{"name":"ok"}"#))
            .expect("test request must build");
        let err = extract(req).await.unwrap_err();
        assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn rejects_malformed_json() {
        let err = extract(json_request("{not json")).await.unwrap_err();
        assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn rejects_oversized_content_length() {
        let req = HttpRequest::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, (MAX_PAYLOAD_SIZE + 1).to_string())
            .body(Body::from(r#"{"name":"ok"}"#))
            .expect("test request must build");
        let err = extract(req).await.unwrap_err();
        assert_eq!(err.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn rejects_invalid_content_length() {
        let req = HttpRequest::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, "not-a-number")
            .body(Body::from(r#"{"name":"ok"}"#))
            .expect("test request must build");
        let err = extract(req).await.unwrap_err();
        assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn rejects_oversized_streamed_body() {
        // No Content-Length: the streamed body must still be bounded.
        let big = format!(
            r#"{{"name":"{}"}}"#,
            "a".repeat(usize::try_from(MAX_PAYLOAD_SIZE).expect("payload cap must fit usize") + 1)
        );
        let req = HttpRequest::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(big))
            .expect("test request must build");
        let err = extract(req).await.unwrap_err();
        assert_eq!(err.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn rejects_oversized_field() {
        let big = format!(r#"{{"name":"{}"}}"#, "a".repeat(MAX_FIELD_LEN + 1));
        let err = extract(json_request(&big)).await.unwrap_err();
        assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[tokio::test]
    async fn accepts_content_length_zero() {
        let req = HttpRequest::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, "0")
            .body(Body::from(r#"{"name":"ok"}"#))
            .expect("test request must build");
        let result = extract(req).await;
        assert!(result.is_ok(), "zero Content-Length must be accepted");
    }

    #[tokio::test]
    async fn accepts_content_length_exactly_at_limit() {
        // Exactly at the cap: not oversized, so it must not be rejected as 413.
        let req = HttpRequest::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, MAX_PAYLOAD_SIZE.to_string())
            .body(Body::from(r#"{"name":"ok"}"#))
            .expect("test request must build");
        let result = extract(req).await;
        assert!(result.is_ok(), "payload at the exact limit must be accepted");
    }

    #[tokio::test]
    async fn rejects_content_length_u32_and_i64_max_as_oversized() {
        for raw in [u32::MAX.to_string(), i64::MAX.to_string(), u64::MAX.to_string()] {
            let req = HttpRequest::builder()
                .method("POST")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::CONTENT_LENGTH, raw)
                .body(Body::from(r#"{"name":"ok"}"#))
                .expect("test request must build");
            let err = extract(req)
                .await
                .expect_err("oversized Content-Length must be rejected");
            assert_eq!(err.status(), StatusCode::PAYLOAD_TOO_LARGE);
        }
    }

    #[tokio::test]
    async fn rejects_out_of_range_content_length_as_invalid() {
        // u64::MAX + 1 cannot be parsed as a u64 length; it must fail closed
        // with the typed invalid-header rejection, never wrap or truncate.
        let req = HttpRequest::builder()
            .method("POST")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_LENGTH, "18446744073709551616")
            .body(Body::from(r#"{"name":"ok"}"#))
            .expect("test request must build");
        let err = extract(req)
            .await
            .expect_err("out-of-range Content-Length must be rejected");
        assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[test]
    fn payload_cap_converts_losslessly_to_usize() {
        // On platforms whose usize width cannot represent the configured cap,
        // the extractor fails closed; here we assert the current platform
        // converts the cap without truncation.
        let converted = usize::try_from(MAX_PAYLOAD_SIZE)
            .expect("payload cap must convert to usize on this platform");
        assert_eq!(converted as u64, MAX_PAYLOAD_SIZE);
    }

    #[tokio::test]
    async fn rejects_non_utf8_content_type_header() {
        // A header value that is not valid UTF-8 cannot be a media type; the
        // extractor must return the deterministic typed rejection for an
        // invalid Content-Type header instead of panicking or masking it with
        // the generic "must be JSON" error.
        let invalid_value = axum::http::HeaderValue::from_bytes(&[0xFF, 0xFE])
            .expect("opaque header bytes must be representable");
        let mut req = json_request(r#"{"name":"ok"}"#);
        req.headers_mut()
            .insert(header::CONTENT_TYPE, invalid_value);

        let err = extract(req).await.expect_err("non-UTF-8 Content-Type must be rejected");
        assert_eq!(err.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    #[test]
    fn pre_epoch_timestamps_saturate_to_zero() {
        // Timestamps before the Unix epoch cannot be represented as unsigned
        // seconds; serialisation must saturate deterministically instead of
        // panicking or wrapping.
        assert_eq!(
            system_time_to_unix(SystemTime::UNIX_EPOCH - Duration::from_secs(10)),
            0
        );
    }

    #[test]
    fn rate_limit_key_ignores_spoofed_headers() {
        // Only the verified identity is consulted; caller headers are never
        // passed to `from_verified`, so spoofing them cannot change the bucket.
        let key = RateLimitKey::from_verified(None);
        assert_eq!(key, RateLimitKey::Anonymous);
        assert_eq!(key.as_bucket(), "anonymous");
    }

    #[test]
    fn rate_limit_key_uses_verified_identity() {
        let key = RateLimitKey::from_verified(Some("merchant-1"));
        assert_eq!(key, RateLimitKey::Merchant("merchant-1".to_string()));
        assert_eq!(key.as_bucket(), "merchant:merchant-1");
    }

    #[test]
    fn rate_limit_key_treats_blank_identity_as_anonymous() {
        assert_eq!(RateLimitKey::from_verified(Some("")), RateLimitKey::Anonymous);
        assert_eq!(
            RateLimitKey::from_verified(Some("   ")),
            RateLimitKey::Anonymous
        );
    }
}
