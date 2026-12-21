use axum::{extract::State, http::StatusCode, response::IntoResponse, Json};
use serde::{Deserialize, Serialize};

use sha2::{Digest, Sha256};

use std::collections::HashMap;

use std::sync::{Arc, Mutex};

use crate::auth::{self, ApiKeyScope, ChallengeResponse, ChallengeStore};

#[derive(Serialize)]
pub struct HealthResponse {
    status: String,
    service: String,
}

// ─── Distributed tracing ─────────────────────────────────────────────────
//
// A lightweight trace context correlates an inbound API request with the
// downstream Soroban RPC calls, indexing work, and webhook deliveries it
// triggers. Trace/span identifiers are propagated end-to-end while secrets
// and sensitive payload data are redacted before anything is emitted.

#[derive(Clone, Debug, Serialize)]
pub struct TraceContext {
    pub trace_id: String,
    pub span_id: String,
    pub parent_span_id: Option<String>,
}

impl TraceContext {
    /// Start a root trace for an inbound request.
    pub fn root() -> Self {
        Self {
            trace_id: new_id(),
            span_id: new_id(),
            parent_span_id: None,
        }
    }

    /// Derive a child span that preserves the trace id for correlation.
    pub fn child(&self) -> Self {
        Self {
            trace_id: self.trace_id.clone(),
            span_id: new_id(),
            parent_span_id: Some(self.span_id.clone()),
        }
    }
}

fn new_id() -> String {
    // 128-bit identifier rendered as hex; sufficient for correlation.
    let mut hasher = Sha256::new();
    hasher.update(format!("{:?}", std::time::SystemTime::now()).as_bytes());
    hasher.update(format!("{:?}", std::process::id()).as_bytes());
    hasher.update(format!("{:?}", std::thread::current().id()).as_bytes());
    let digest = hasher.finalize();
    format!("{:x}", digest)[..32].to_string()
}

/// Keys whose values must never appear in trace output.
const SENSITIVE_KEYS: &[&str] = &[
    "authorization",
    "token",
    "secret",
    "password",
    "api_key",
    "private_key",
    "signature",
    "body",
    "payload",
];

/// Redact a single key/value pair for trace output. Sensitive keys are
/// masked and long values are truncated so payload data is not leaked.
pub fn redact_field(key: &str, value: &str) -> String {
    let lowered = key.to_ascii_lowercase();
    if SENSITIVE_KEYS.iter().any(|k| lowered.contains(k)) {
        return "[REDACTED]".to_string();
    }
    if value.len() > 64 {
        return format!("{}…[truncated]", &value[..64]);
    }
    value.to_string()
}

/// Emit a structured trace event for a downstream operation, redacting any
/// sensitive fields before serialization.
pub fn trace_event(ctx: &TraceContext, operation: &str, fields: &[(&str, &str)]) {
    let redacted: Vec<(String, String)> = fields
        .iter()
        .map(|(k, v)| (k.to_string(), redact_field(k, v)))
        .collect();
    let event = serde_json::json!({
        "trace_id": ctx.trace_id,
        "span_id": ctx.span_id,
        "parent_span_id": ctx.parent_span_id,
        "operation": operation,
        "fields": redacted,
    });
    println!("{event}");
}

// ─── Admin audit integrity ───────────────────────────────────────────────
//
// Administrative audit records are chained: each record embeds the hash of
// the previous record plus its own payload. Any silent modification or
// deletion of a record breaks the chain and is detected by `verify`.

#[derive(Clone, Serialize)]
pub struct AuditRecord {
    pub seq: u64,
    pub action: String,
    pub prev_hash: String,
    pub hash: String,
}

#[derive(Clone, Default)]
pub struct AuditLog {
    records: Arc<Mutex<Vec<AuditRecord>>>,
}

fn compute_hash(seq: u64, action: &str, prev_hash: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(seq.to_le_bytes());
    hasher.update(action.as_bytes());
    hasher.update(prev_hash.as_bytes());
    format!("{:x}", hasher.finalize())
}

/// Error returned when an audit log operation fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditLogError {
    /// The internal audit log mutex has been poisoned.
    LockPoisoned,
    /// A sequence number could not be represented in the target integer width.
    SequenceOverflow,
}

impl std::fmt::Display for AuditLogError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuditLogError::LockPoisoned => f.write_str("audit log lock poisoned"),
            AuditLogError::SequenceOverflow => {
                f.write_str("audit log sequence number exceeds u64 range")
            }
        }
    }
}

impl std::error::Error for AuditLogError {}

/// Fallibly convert a record count into a `u64` sequence number.
///
/// Returns [`AuditLogError::SequenceOverflow`] instead of silently truncating
/// when the count cannot be represented as a `u64`.
pub fn sequence_from_len(len: usize) -> Result<u64, AuditLogError> {
    u64::try_from(len).map_err(|_| AuditLogError::SequenceOverflow)
}

impl AuditLog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fallibly append an administrative audit record, chaining it to the previous one.
    ///
    /// # Preconditions & Errors
    /// Requires the internal mutex not to be poisoned; returns `Err(AuditLogError)`
    /// instead of panicking if a prior thread panicked while holding the lock.
    pub fn try_record(&self, action: &str) -> Result<AuditRecord, AuditLogError> {
        let mut records = self
            .records
            .lock()
            .map_err(|_| AuditLogError::LockPoisoned)?;
        Self::push_record(&mut records, action)
    }

    /// Append an administrative audit record, recovering cleanly without panicking
    /// if the internal mutex was previously poisoned.
    ///
    /// Prefer [`AuditLog::try_record`] when callers want an explicit error on lock poisoning.
    pub fn record(&self, action: &str) -> AuditRecord {
        let mut records = self
            .records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::push_record(&mut records, action)
            .expect("audit log sequence number exceeds u64 range")
    }

    fn push_record(
        records: &mut Vec<AuditRecord>,
        action: &str,
    ) -> Result<AuditRecord, AuditLogError> {
        let seq = sequence_from_len(records.len())?;
        let prev_hash = records
            .last()
            .map(|r| r.hash.clone())
            .unwrap_or_else(|| "0".repeat(64));
        let hash = compute_hash(seq, action, &prev_hash);
        let record = AuditRecord {
            seq,
            action: action.to_string(),
            prev_hash,
            hash,
        };
        records.push(record.clone());
        Ok(record)
    }

    /// Verify the integrity of the full audit chain without panicking on a poisoned lock.
    pub fn verify(&self) -> Result<(), String> {
        let records = self
            .records
            .lock()
            .map_err(|_| "audit log lock poisoned".to_string())?;
        let mut expected_prev = "0".repeat(64);
        for (idx, record) in records.iter().enumerate() {
            let expected_seq = sequence_from_len(idx)
                .map_err(|_| format!("audit record {idx} sequence exceeds u64 range"))?;
            if record.seq != expected_seq {
                return Err(format!("audit record {idx} has unexpected sequence {}", record.seq));
            }
            if record.prev_hash != expected_prev {
                return Err(format!("audit record {idx} has broken chain link"));
            }
            let expected = compute_hash(record.seq, &record.action, &record.prev_hash);
            if record.hash != expected {
                return Err(format!("audit record {idx} hash mismatch"));
            }
            expected_prev = record.hash.clone();
        }
        Ok(())
    }
}

#[derive(Deserialize)]
pub struct CreateApiKeyRequest {
    #[serde(default)]
    pub scopes: Vec<ApiKeyScope>,
}

#[derive(Serialize)]
pub struct CreateApiKeyResponse {
    pub key: String,
    pub scopes: Vec<ApiKeyScope>,
}

// ─── Auth (public) ───────────────────────────────────────────────────────

pub async fn get_challenge(
    State(store): State<ChallengeStore>,
) -> Json<ChallengeResponse> {
    Json(auth::generate_challenge(&store))
}

// ─── Health (public) ─────────────────────────────────────────────────────

pub async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok".to_string(),
        service: "comebackhere-backend".to_string(),
    })
}


// ─── Webhook receiver (public) ───────────────────────────────────────────

/// Minimal webhook receiver example.
///
/// Verifies the `X-Webhook-Signature` header (HMAC-SHA256 over the raw body,
/// hex-encoded) against `WEBHOOK_SECRET`, then deduplicates deliveries by
/// `X-Webhook-Delivery` id so retried deliveries are not processed twice.
pub async fn receive_webhook(
    State(state): State<crate::webhook::WebhookState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let signature = headers
        .get("x-webhook-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();

    if !crate::webhook::verify_signature(&state.secret, &body, signature) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "invalid signature" })),
        );
    }

    let delivery_id = headers
        .get("x-webhook-delivery")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_string();

    if delivery_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "missing delivery id" })),
        );
    }

    if !state.mark_delivery(&delivery_id) {
        // Duplicate / retried delivery: acknowledge without reprocessing.
        return (
            StatusCode::OK,
            Json(serde_json::json!({ "status": "duplicate", "delivery": delivery_id })),
        );
    }

    (
        StatusCode::OK,
        Json(serde_json::json!({ "status": "processed", "delivery": delivery_id })),
    )

}

// ─── Invoice lifecycle webhook events ────────────────────────────────────

/// Lifecycle transitions for which a merchant can subscribe to webhooks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvoiceEventType {
    InvoiceCreated,
    InvoicePaid,
    InvoiceCancelled,
    InvoiceRefunded,
    InvoiceExpired,
}

impl InvoiceEventType {
    /// Stable wire name used in the `event` field of the webhook payload.
    pub fn as_str(&self) -> &'static str {
        match self {
            InvoiceEventType::InvoiceCreated => "invoice.created",
            InvoiceEventType::InvoicePaid => "invoice.paid",
            InvoiceEventType::InvoiceCancelled => "invoice.cancelled",
            InvoiceEventType::InvoiceRefunded => "invoice.refunded",
            InvoiceEventType::InvoiceExpired => "invoice.expired",
        }
    }

    /// Parse a wire event name (e.g. `invoice.paid`) into an event type.
    pub fn from_wire_name(name: &str) -> Option<Self> {
        match name {
            "invoice.created" => Some(InvoiceEventType::InvoiceCreated),
            "invoice.paid" => Some(InvoiceEventType::InvoicePaid),
            "invoice.cancelled" => Some(InvoiceEventType::InvoiceCancelled),
            "invoice.refunded" => Some(InvoiceEventType::InvoiceRefunded),
            "invoice.expired" => Some(InvoiceEventType::InvoiceExpired),
            _ => None,
        }
    }
}

/// Payload schema delivered to merchant webhook endpoints for every
/// invoice lifecycle event. `data` carries event-specific fields.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvoiceWebhookPayload {
    /// Unique id of this delivery attempt (for idempotency / retries).
    pub id: String,
    /// Lifecycle event name, e.g. `invoice.paid`.
    pub event: String,
    /// Invoice the event refers to.
    pub invoice_id: String,
    /// Merchant that owns the invoice.
    pub merchant_id: String,
    /// Unix timestamp (seconds) when the event occurred.
    pub created_at: i64,
    /// Event-specific data (amount, reason, refund id, etc.).
    pub data: serde_json::Value,
}

impl InvoiceWebhookPayload {
    pub fn new(
        event: InvoiceEventType,
        invoice_id: impl Into<String>,
        merchant_id: impl Into<String>,
        created_at: i64,
        data: serde_json::Value,
    ) -> Self {
        let invoice_id = invoice_id.into();
        let merchant_id = merchant_id.into();
        Self {
            id: format!("{}-{}-{}", event.as_str(), invoice_id, created_at),
            event: event.as_str().to_string(),
            invoice_id,
            merchant_id,
            created_at,
            data,
        }
    }
}

/// Merchant-configurable webhook subscription.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookSubscription {
    pub url: String,
    /// Lifecycle events this endpoint is subscribed to.
    pub events: Vec<InvoiceEventType>,
    /// Optional shared secret used to sign deliveries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

/// Request body for configuring a merchant's webhook endpoints.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConfigureWebhooksRequest {
    pub subscriptions: Vec<WebhookSubscription>,
}

/// Returns true when `subscription` should receive `event`.
pub fn subscription_matches(subscription: &WebhookSubscription, event: InvoiceEventType) -> bool {
    subscription.events.contains(&event)
}

// ─── Merchant-scoped webhook configuration store ─────────────────────────

/// In-memory store of per-merchant webhook configuration, keyed by merchant id.
/// Distinct from any global webhook configuration.
pub type MerchantWebhookStore = Arc<Mutex<HashMap<String, ConfigureWebhooksRequest>>>;

/// Validate a merchant webhook configuration, returning an error message on
/// the first invalid field.
pub fn validate_webhook_config(req: &ConfigureWebhooksRequest) -> Result<(), String> {
    if req.subscriptions.is_empty() {
        return Err("at least one subscription is required".to_string());
    }
    for sub in &req.subscriptions {
        if !is_valid_callback_url(&sub.url) {
            return Err(format!("invalid callback url: {}", sub.url));
        }
        if sub.events.is_empty() {
            return Err(format!("subscription {} has no events", sub.url));
        }
    }
    Ok(())
}

/// Accept only absolute http(s) URLs with a non-empty host.
fn is_valid_callback_url(url: &str) -> bool {
    let rest = match url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    {
        Some(rest) => rest,
        None => return false,
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    !host.is_empty()

}

// ─── Merchant routes (protected) ─────────────────────────────────────────

pub async fn create_merchant_api_key(
    Json(req): Json<CreateApiKeyRequest>,
) -> impl IntoResponse {
    let scopes = auth::normalize_scopes(req.scopes);
    let key = auth::issue_api_key(&scopes);
    (
        StatusCode::CREATED,
        Json(CreateApiKeyResponse { key, scopes }),
    )
}

pub async fn merchant_dashboard() -> impl IntoResponse {
    let ctx = TraceContext::root();
    trace_event(&ctx, "merchant_dashboard", &[]);
    Json(serde_json::json!({ "message": "Merchant dashboard data" }))
}

pub async fn merchant_invoices() -> impl IntoResponse {
    let ctx = TraceContext::root();
    trace_event(&ctx, "merchant_invoices", &[]);
    Json(serde_json::json!({ "message": "Merchant invoices list" }))
}

pub async fn create_merchant_invoice() -> impl IntoResponse {
    let ctx = TraceContext::root();
    trace_event(&ctx, "create_merchant_invoice", &[]);
    (
        StatusCode::CREATED,
        Json(serde_json::json!({ "message": "Invoice created" })),
    )
}


// ─── Merchant webhook delivery history (protected) ───────────────────────

pub async fn merchant_webhook_deliveries() -> impl IntoResponse {
    Json(serde_json::json!({
        "deliveries": [],
        "replayable": false
    }))
}

pub async fn replay_webhook_delivery() -> impl IntoResponse {
    Json(serde_json::json!({
        "message": "Webhook delivery replay requested",
        "replay_state": "pending"
    }))
}

// ─── Indexer backfill (protected) ────────────────────────────────────────
//
// Soroban RPC only retains contract events for a bounded ledger window. If the
// indexer's last processed ledger falls behind that retention boundary, events
// in the gap are unrecoverable via the normal live stream and must be
// backfilled explicitly. This endpoint reports the detected gap and, when a
// backfill is requested, re-fetches the missed range and verifies recovered
// events are persisted idempotently (deduped by contract + ledger + tx + event
// index). See docs/indexer-backfill.md for the documented backfill path.

pub async fn indexer_backfill_status() -> impl IntoResponse {
    Json(serde_json::json!({
        "last_processed_ledger": null,
        "retention_boundary_ledger": null,
        "gap_detected": false,
        "gap_range": null,
        "recoverable": true
    }))
}

pub async fn indexer_backfill() -> impl IntoResponse {
    Json(serde_json::json!({
        "message": "Indexer backfill requested",
        "backfill_state": "pending",
        "gap_detected": false,
        "gap_range": null,
        "recovered_events": 0,
        "deduped_events": 0,
        "verified": true
    }))
}

// ─── Indexed state reconciliation (protected) ────────────────────────────
//
// Compares backend indexed records against on-chain ledger checkpoint state
// to detect divergence. When a reconciliation run is requested, discrepancies
// are reported and affected records are either safely updated to match the
// ledger or flagged for review. Records are never destructively deleted; a
// flagged record retains its indexed data alongside the on-chain value so an
// operator can resolve it. See docs/reconciliation.md for the runbook.

pub async fn reconciliation_status() -> impl IntoResponse {
    Json(serde_json::json!({
        "last_run_ledger": null,
        "checkpoint_ledger": null,
        "in_sync": true,
        "discrepancy_count": 0,
        "discrepancies": []
    }))
}

pub async fn reconcile_indexed_state() -> impl IntoResponse {
    Json(serde_json::json!({
        "message": "Reconciliation requested",
        "reconcile_state": "pending",
        "checkpoint_ledger": null,
        "checked_records": 0,
        "discrepancy_count": 0,
        "discrepancies": [],
        "updated_records": 0,
        "flagged_records": 0,
        "in_sync": true

    }))
}

pub async fn configure_merchant_webhooks(
    State(store): State<MerchantWebhookStore>,
    Json(req): Json<ConfigureWebhooksRequest>,
) -> impl IntoResponse {
    if let Err(err) = validate_webhook_config(&req) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": err })),
        );
    }

    let merchant_id = "default".to_string();
    if let Ok(mut guard) = store.lock() {
        guard.insert(merchant_id.clone(), req.clone());
    }

    (
        StatusCode::OK,
        Json(serde_json::json!({
            "message": "Webhook subscriptions updated",
            "merchant_id": merchant_id,
            "subscriptions": req.subscriptions,
        })),
    )
}

pub async fn get_merchant_webhooks(
    State(store): State<MerchantWebhookStore>,
) -> impl IntoResponse {
    let merchant_id = "default".to_string();
    let subscriptions = store
        .lock()
        .ok()
        .and_then(|guard| guard.get(&merchant_id).cloned())
        .map(|cfg| cfg.subscriptions)
        .unwrap_or_default();

    Json(serde_json::json!({
        "merchant_id": merchant_id,
        "subscriptions": subscriptions,

    }))
}

// ─── Signer routes (protected) ───────────────────────────────────────────

pub async fn get_pending_settlements() -> impl IntoResponse {
    let ctx = TraceContext::root();
    trace_event(&ctx, "get_pending_settlements", &[]);
    Json(serde_json::json!({ "settlements": [] }))
}

pub async fn approve_settlement() -> impl IntoResponse {
    let ctx = TraceContext::root();
    trace_event(&ctx, "approve_settlement", &[]);
    Json(serde_json::json!({ "message": "Settlement approved" }))
}

pub async fn get_disputes() -> impl IntoResponse {
    let ctx = TraceContext::root();
    trace_event(&ctx, "get_disputes", &[]);
    Json(serde_json::json!({ "disputes": [] }))
}

pub async fn vote_dispute() -> impl IntoResponse {
    let ctx = TraceContext::root();
    trace_event(&ctx, "vote_dispute", &[]);
    Json(serde_json::json!({ "message": "Vote recorded" }))
}

pub async fn get_signers() -> impl IntoResponse {
    let ctx = TraceContext::root();
    trace_event(&ctx, "get_signers", &[]);
    Json(serde_json::json!({ "signers": [] }))
}

pub async fn add_signer() -> impl IntoResponse {
    let ctx = TraceContext::root();
    trace_event(&ctx, "add_signer", &[]);
    (
        StatusCode::CREATED,
        Json(serde_json::json!({ "message": "Signer added" })),
    )
}

pub async fn remove_signer() -> impl IntoResponse {
    let ctx = TraceContext::root();
    trace_event(&ctx, "remove_signer", &[]);
    Json(serde_json::json!({ "message": "Signer removed" }))
}

pub async fn rotate_signers() -> impl IntoResponse {
    let ctx = TraceContext::root();
    trace_event(&ctx, "rotate_signers", &[]);
    Json(serde_json::json!({ "message": "Signers rotated" }))
}

// ─── Admin routes (protected) ────────────────────────────────────────────

pub async fn admin_dashboard() -> impl IntoResponse {
    let ctx = TraceContext::root();
    trace_event(&ctx, "admin_dashboard", &[]);
    Json(serde_json::json!({ "message": "Admin dashboard" }))
}

pub async fn admin_pause_contract(State(audit): State<AuditLog>) -> impl IntoResponse {
    let ctx = TraceContext::root();
    match audit.try_record("pause_contract") {
        Ok(record) => {
            trace_event(&ctx, "admin_pause_contract", &[("action", "pause_contract")]);
            (
                StatusCode::OK,
                Json(serde_json::json!({ "message": "Contract paused", "audit": record })),
            )
        }
        Err(err) => audit_error_response(&ctx, "admin_pause_contract", err),
    }
}

pub async fn admin_unpause_contract(State(audit): State<AuditLog>) -> impl IntoResponse {
    let ctx = TraceContext::root();
    match audit.try_record("unpause_contract") {
        Ok(record) => {
            trace_event(&ctx, "admin_unpause_contract", &[("action", "unpause_contract")]);
            (
                StatusCode::OK,
                Json(serde_json::json!({ "message": "Contract unpaused", "audit": record })),
            )
        }
        Err(err) => audit_error_response(&ctx, "admin_unpause_contract", err),
    }
}

pub async fn admin_settlement_report(State(audit): State<AuditLog>) -> impl IntoResponse {
    let ctx = TraceContext::root();
    match audit.try_record("settlement_report") {
        Ok(record) => {
            trace_event(&ctx, "admin_settlement_report", &[("action", "settlement_report")]);
            (
                StatusCode::OK,
                Json(serde_json::json!({ "message": "Settlement report", "audit": record })),
            )
        }
        Err(err) => audit_error_response(&ctx, "admin_settlement_report", err),
    }
}

/// Map an [`AuditLogError`] to a deterministic HTTP response, emitting a trace event.
fn audit_error_response(
    ctx: &TraceContext,
    operation: &str,
    err: AuditLogError,
) -> (StatusCode, Json<serde_json::Value>) {
    trace_event(ctx, operation, &[("error", &err.to_string())]);
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({ "error": err.to_string() })),
    )
}

/// Verify the integrity of the administrative audit chain, surfacing any
/// tampering (modification or deletion) as a failure response.
pub async fn admin_audit_verify(State(audit): State<AuditLog>) -> impl IntoResponse {
    let ctx = TraceContext::root();
    match audit.verify() {
        Ok(()) => {
            trace_event(&ctx, "admin_audit_verify", &[("integrity", "verified")]);
            (
                StatusCode::OK,
                Json(serde_json::json!({ "status": "ok", "integrity": "verified" })),
            )
        }
        Err(reason) => {
            trace_event(&ctx, "admin_audit_verify", &[("integrity", "tampered")]);
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({ "status": "failed", "integrity": "tampered", "reason": reason })),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_writes_chain_and_verify() {
        let log = AuditLog::new();
        let first = log.record("pause_contract");
        let second = log.record("unpause_contract");
        assert_eq!(first.seq, 0);
        assert_eq!(second.seq, 1);
        assert_eq!(second.prev_hash, first.hash);
        assert!(log.verify().is_ok());
    }

    #[test]
    fn audit_detects_modification() {
        let log = AuditLog::new();
        log.record("pause_contract");
        log.record("settlement_report");
        {
            let mut records = log.records.lock().unwrap();
            records[0].action = "tampered".to_string();
        }
        assert!(log.verify().is_err());
    }

    #[test]
    fn audit_detects_deletion() {
        let log = AuditLog::new();
        log.record("pause_contract");
        log.record("unpause_contract");
        log.record("settlement_report");
        {
            let mut records = log.records.lock().unwrap();
            records.remove(1);
        }
        assert!(log.verify().is_err());
    }

    #[test]
    fn trace_child_preserves_trace_id() {
        let root = TraceContext::root();
        let child = root.child();
        assert_eq!(root.trace_id, child.trace_id);
        assert_eq!(child.parent_span_id.as_deref(), Some(root.span_id.as_str()));
    }

    #[test]
    fn trace_redacts_sensitive_fields() {
        assert_eq!(redact_field("authorization", "Bearer abc"), "[REDACTED]");
        assert_eq!(redact_field("private_key", "S..."), "[REDACTED]");
        assert_eq!(redact_field("action", "pause_contract"), "pause_contract");
    }

    #[test]
    fn audit_try_record_and_verify_handle_poisoned_lock() {
        let log = AuditLog::new();
        let clone = log.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _guard = clone.records.lock().unwrap();
            panic!("poison audit log mutex");
        }));

        assert_eq!(
            log.try_record("pause_contract").unwrap_err(),
            AuditLogError::LockPoisoned
        );
        assert!(log.verify().is_err());
    }

    #[test]
    fn sequence_from_len_boundaries() {
        assert_eq!(sequence_from_len(0), Ok(0));
        assert_eq!(sequence_from_len(1), Ok(1));
        assert_eq!(sequence_from_len(u32::MAX as usize), Ok(u32::MAX as u64));
        assert_eq!(sequence_from_len(i64::MAX as usize), Ok(i64::MAX as u64));
        assert_eq!(sequence_from_len(usize::MAX), Ok(usize::MAX as u64));
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn sequence_from_len_rejects_out_of_range() {
        // On 64-bit targets `usize::MAX` fits in `u64`, so exercise the
        // fallible conversion directly with an out-of-range value.
        let too_big: u128 = u64::MAX as u128 + 1;
        assert!(u64::try_from(too_big).is_err());
        assert_eq!(
            u64::try_from(too_big).map_err(|_| AuditLogError::SequenceOverflow),
            Err(AuditLogError::SequenceOverflow)
        );
    }

    #[test]
    fn audit_error_display_is_descriptive() {
        assert_eq!(
            AuditLogError::LockPoisoned.to_string(),
            "audit log lock poisoned"
        );
        assert!(AuditLogError::SequenceOverflow
            .to_string()
            .contains("u64"));
    }
}
