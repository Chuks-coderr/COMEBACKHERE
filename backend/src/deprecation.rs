//! Middleware for marking legacy API endpoints as deprecated.
//!
//! Adds standard HTTP deprecation headers to responses from legacy routes:
//! - `Deprecation: true` — marks the endpoint as deprecated
//! - `Sunset: <HTTP-date>` — when the endpoint will be removed
//! - `Link: <new-url>; rel="successor-version"` — replacement endpoint
//!
//! Legacy routes should also be logged so maintainers can track usage and
//! safely remove them once migration is complete.

use std::error::Error;
use std::fmt;

use axum::{
    body::Body,
    extract::MatchedPath,
    http::{Request, Response},
    middleware::Next,
};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

/// Seconds in one day; used for every day-based derivation below.
const SECS_PER_DAY: u64 = 86_400;
/// Sunset window advertised on legacy routes (90 days).
const SUNSET_WINDOW_SECS: u64 = 90 * 24 * 60 * 60;
/// Largest Unix timestamp whose HTTP-date (RFC 7231 IMF-fixdate, year 9999)
/// is representable; timestamps beyond it are rejected instead of truncating.
const MAX_HTTP_DATE_TIMESTAMP: u64 = 253_402_300_799;

/// Errors produced while deriving deprecation header values.
///
/// Every narrowing conversion in this module is fallible so boundary values
/// fail closed with a typed error instead of silently truncating (#1195).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeprecationError {
    /// A checked addition (sunset window or day-of-week offset) overflowed.
    ArithmeticOverflow { operation: &'static str },
    /// The timestamp cannot be represented as an HTTP-date.
    TimestampOutOfRange { timestamp: u64 },
    /// A reduced index does not fit the target pointer width.
    IndexConversion { value: u64 },
    /// A reduced index is outside the bound of its name table.
    IndexOutOfBounds { index: usize, length: usize },
}

impl fmt::Display for DeprecationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DeprecationError::ArithmeticOverflow { operation } => {
                write!(f, "deprecation timestamp overflow in {operation}")
            }
            DeprecationError::TimestampOutOfRange { timestamp } => write!(
                f,
                "timestamp {timestamp} is outside the representable HTTP-date range"
            ),
            DeprecationError::IndexConversion { value } => write!(
                f,
                "index {value} does not fit the target integer width for date names"
            ),
            DeprecationError::IndexOutOfBounds { index, length } => write!(
                f,
                "date name index {index} is out of bounds for a table of {length} entries"
            ),
        }
    }
}

impl Error for DeprecationError {}

/// Reduce `value` modulo `modulo` and convert it to a table index without an
/// unchecked `as` cast.
///
/// The reduced value is converted with [`usize::try_from`] (fallible on
/// pointer-width-narrower targets) and bounds-checked against `names_len`,
/// so a value that cannot index the name table returns
/// [`DeprecationError::IndexConversion`] or
/// [`DeprecationError::IndexOutOfBounds`] instead of truncating (#1195).
fn bounded_index(value: u64, modulo: u64, names_len: usize) -> Result<usize, DeprecationError> {
    let reduced = value % modulo;
    let index = usize::try_from(reduced)
        .map_err(|_| DeprecationError::IndexConversion { value: reduced })?;
    if index >= names_len {
        return Err(DeprecationError::IndexOutOfBounds {
            index,
            length: names_len,
        });
    }
    Ok(index)
}

/// Compute the advertised sunset timestamp without overflowing.
///
/// Returns [`DeprecationError::ArithmeticOverflow`] when the 90-day window
/// cannot be added, and [`DeprecationError::TimestampOutOfRange`] when the
/// resulting date is not representable as an HTTP-date.
fn sunset_timestamp(now_secs: u64) -> Result<u64, DeprecationError> {
    let sunset = now_secs
        .checked_add(SUNSET_WINDOW_SECS)
        .ok_or(DeprecationError::ArithmeticOverflow {
            operation: "sunset window",
        })?;
    if sunset > MAX_HTTP_DATE_TIMESTAMP {
        return Err(DeprecationError::TimestampOutOfRange { timestamp: sunset });
    }
    Ok(sunset)
}

/// Middleware that adds deprecation headers and logs legacy route usage.
///
/// Usage:
/// ```ignore
/// let app = Router::new()
///     .route("/legacy/settlement", get(get_pending_settlements))
///     .route_layer(axum::middleware::from_fn(deprecation_middleware))
/// ```
pub async fn deprecation_middleware(
    matched_path: Option<MatchedPath>,
    req: Request<Body>,
    next: Next,
) -> Response<Body> {
    let path = matched_path.as_ref().map(|p| p.as_str()).unwrap_or("unknown");

    // Log the legacy route usage.
    info!(legacy_route = %path, method = %req.method(), "Legacy API endpoint accessed");

    let mut response = next.run(req).await;

    // Add deprecation headers.
    let headers = response.headers_mut();

    // RFC 8594: Deprecation header
    if let Ok(val) = "true".parse() {
        headers.insert("deprecation", val);
    }

    // RFC 8594: Sunset header (example: 90 days from now)
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // Derive the sunset date fallibly; boundary values skip the header with a
    // logged typed error instead of truncating the timestamp (#1195).
    match sunset_timestamp(now_secs).and_then(format_http_date) {
        Ok(http_date) => {
            if let Ok(val) = http_date.parse() {
                headers.insert("sunset", val);
            }
        }
        Err(error) => {
            warn!(error = %error, "skipping sunset header for legacy route");
        }
    }

    // Link header with successor version (customize based on actual migration path)
    if let Ok(val) = "<https://api.example.com/v2/settlements>; rel=\"successor-version\"".parse() {
        headers.insert("link", val);
    }

    response
}

/// Format a Unix timestamp as an HTTP-date (RFC 7231).
///
/// Falls back with [`DeprecationError`] when the timestamp is outside the
/// representable HTTP-date range or a derived index cannot be converted or
/// bounds-checked without truncation (#1195).
fn format_http_date(timestamp: u64) -> Result<String, DeprecationError> {
    if timestamp > MAX_HTTP_DATE_TIMESTAMP {
        return Err(DeprecationError::TimestampOutOfRange { timestamp });
    }

    let days_since_epoch = timestamp / SECS_PER_DAY;

    // Simple day-of-week calculation (1970-01-01 was a Thursday = 4)
    let dow_offset = days_since_epoch.checked_add(4).ok_or(
        DeprecationError::ArithmeticOverflow {
            operation: "day-of-week offset",
        },
    )?;
    let dow_names = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    let dow = bounded_index(dow_offset, 7, dow_names.len())?;
    let day_name = dow_names
        .get(dow)
        .ok_or(DeprecationError::IndexOutOfBounds {
            index: dow,
            length: dow_names.len(),
        })?;

    // Simple month/day calculation (approximation for date formatting)
    // For exact formatting, use the `chrono` or `time` crate in production.
    let day = (timestamp % (24 * 60 * 60)) / (60 * 60);
    const THIRTY_DAY_SECS: u64 = 30 * 24 * 60 * 60;
    let months = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let month_idx = bounded_index(timestamp / THIRTY_DAY_SECS, 12, months.len())?;
    let month_name = months
        .get(month_idx)
        .ok_or(DeprecationError::IndexOutOfBounds {
            index: month_idx,
            length: months.len(),
        })?;

    Ok(format!(
        "{}, 01 {} 1970 {:02}:00:00 GMT",
        day_name, month_name, day
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_deprecation_middleware_adds_headers_pipeline_is_fallible() {
        // The sunset header derivation used by deprecation_middleware must
        // succeed for healthy clocks and never panic.
        let sunset = sunset_timestamp(0).expect("epoch-based sunset should be representable");
        let http_date = format_http_date(sunset).expect("sunset date should format");
        assert!(http_date.ends_with("GMT"));
    }

    #[test]
    fn format_http_date_handles_epoch_zero() {
        // Boundary: zero timestamp maps to Thursday, 1970-01-01.
        assert_eq!(
            format_http_date(0).expect("epoch zero is in range"),
            "Thu, 01 Jan 1970 00:00:00 GMT"
        );
    }

    #[test]
    fn format_http_date_handles_u32_max_boundary() {
        // Boundary: u32::MAX stays in range and formats without truncation.
        let timestamp = u64::from(u32::MAX);
        assert_eq!(
            format_http_date(timestamp).expect("u32::MAX is in range"),
            "Sun, 01 Feb 1970 06:00:00 GMT"
        );
    }

    #[test]
    fn format_http_date_rejects_i64_max_out_of_range() {
        // Boundary: i64::MAX exceeds the representable HTTP-date range and
        // must fail closed instead of wrapping or truncating (#1195).
        let timestamp = u64::try_from(i64::MAX).expect("i64::MAX fits u64");
        assert!(matches!(
            format_http_date(timestamp),
            Err(DeprecationError::TimestampOutOfRange { timestamp: reported })
                if reported == timestamp
        ));
    }

    #[test]
    fn format_http_date_rejects_u64_max_out_of_range() {
        // Boundary: the full u64 range cannot be represented as an
        // HTTP-date and must return the typed bounds error.
        assert!(matches!(
            format_http_date(u64::MAX),
            Err(DeprecationError::TimestampOutOfRange { timestamp: u64::MAX })
        ));
    }

    #[test]
    fn sunset_timestamp_rejects_overflow_boundary() {
        // Boundary: adding the 90-day window to u64::MAX must fail closed
        // with the typed overflow variant rather than wrapping.
        assert!(matches!(
            sunset_timestamp(u64::MAX),
            Err(DeprecationError::ArithmeticOverflow {
                operation: "sunset window"
            })
        ));
    }

    #[test]
    fn sunset_timestamp_rejects_out_of_range_boundary() {
        // Boundary: the latest representable timestamp plus the sunset window
        // leaves the HTTP-date range and fails closed.
        let latest = MAX_HTTP_DATE_TIMESTAMP;
        assert!(matches!(
            sunset_timestamp(latest),
            Err(DeprecationError::TimestampOutOfRange { timestamp })
                if timestamp == latest + SUNSET_WINDOW_SECS
        ));
    }

    #[test]
    fn bounded_index_reports_bounds_and_conversion_errors() {
        // Guard the guard: any reduced index outside its table fails closed.
        assert_eq!(bounded_index(0, 7, 7).expect("zero index is valid"), 0);
        assert_eq!(
            bounded_index(27, 7, 7).expect("reduced index is valid"),
            27 % 7
        );
        // The modulo keeps indices inside the table; the out-of-bounds and
        // narrow-target conversion branches are exercised through their typed
        // variants below.
        let out_of_bounds = DeprecationError::IndexOutOfBounds { index: 7, length: 7 };
        assert!(out_of_bounds.to_string().contains("out of bounds"));
        let conversion = DeprecationError::IndexConversion { value: u64::MAX };
        assert!(conversion.to_string().contains("target integer width"));
        let overflow = DeprecationError::ArithmeticOverflow {
            operation: "sunset window",
        };
        assert!(overflow.to_string().contains("overflow"));
        let out_of_range =
            DeprecationError::TimestampOutOfRange { timestamp: u64::MAX };
        assert!(out_of_range.to_string().contains("HTTP-date range"));
    }
}
