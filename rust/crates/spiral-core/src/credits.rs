//! spiral_core::credits — usage-credit accounting with expiry tracking (issue #1913).
//!
//! Usage credits are time-bound allowances that can be spent on runs. Each
//! credit has an expiry timestamp and a state (active, expired, redeemed).
//! Credits must be filtered at collection points to avoid counting expired
//! or redeemed credits as available capacity.
//!
//! Key design principles:
//! - Credits carry an expiry timestamp and folded state
//! - A single active-filter helper is used at every collection point
//! - Redemption validates state at action time, not at dialog-open time
//! - Minute-resolution clock drives view refresh (not full refolds)
//!
//! Pure: takes data and returns data — no I/O, no clock (ADR-0001 D2).

use serde::{Deserialize, Serialize};

/// The state of a usage credit (issue #1913).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditState {
    /// The credit is active and can be redeemed.
    #[default]
    Active,
    /// The credit has passed its expiry date.
    Expired,
    /// The credit has been spent on a run.
    Redeemed,
}

/// A single usage credit with expiry tracking (issue #1913).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageCredit {
    /// Unique credit identifier.
    pub id: String,
    /// The credit amount (e.g., number of runs or dollar value).
    pub amount: u64,
    /// When the credit was granted (RFC 3339 UTC timestamp).
    pub granted_at: String,
    /// When the credit expires (RFC 3339 UTC timestamp).
    pub expires_at: String,
    /// The source that granted this credit.
    pub source: String,
    /// The current state of the credit.
    pub state: CreditState,
    /// The run that redeemed this credit (if redeemed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redeemed_by: Option<u64>,
}

/// Aggregate credit statistics (issue #1913).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditAggregate {
    /// Total number of active credits.
    pub active_count: u64,
    /// Total number of expired credits.
    pub expired_count: u64,
    /// Total number of redeemed credits.
    pub redeemed_count: u64,
    /// Total active credit amount.
    pub active_amount: u64,
}

/// Check if a credit is active at the given timestamp.
///
/// A credit is active if:
/// - Its state is `Active`
/// - Its expiry timestamp is in the future (relative to `now`)
///
/// # Arguments
/// * `credit` - The credit to check
/// * `now` - The current timestamp (RFC 3339 UTC)
///
/// # Returns
/// `true` if the credit is active and not expired, `false` otherwise.
pub fn is_credit_active(credit: &UsageCredit, now: &str) -> bool {
    if credit.state != CreditState::Active {
        return false;
    }
    // Compare timestamps lexicographically (RFC 3339 sorts correctly)
    credit.expires_at.as_str() > now
}

/// Filter credits to only those that are active at the given timestamp.
///
/// This is the SINGLE active-filter helper that must be used at every
/// collection point (aggregates, API responses, limits views, redemption
/// candidates). Never derive counts from unfiltered aggregates then subtract.
///
/// # Arguments
/// * `credits` - The credits to filter
/// * `now` - The current timestamp (RFC 3339 UTC)
///
/// # Returns
/// A vector of credits that are active at `now`.
pub fn filter_active_credits(credits: &[UsageCredit], now: &str) -> Vec<UsageCredit> {
    credits
        .iter()
        .filter(|credit| is_credit_active(credit, now))
        .cloned()
        .collect()
}

/// Count active credits (the SINGLE helper for active counts).
///
/// # Arguments
/// * `credits` - The credits to count
/// * `now` - The current timestamp (RFC 3339 UTC)
///
/// # Returns
/// The number of credits that are active at `now`.
pub fn count_active_credits(credits: &[UsageCredit], now: &str) -> u64 {
    credits
        .iter()
        .filter(|credit| is_credit_active(credit, now))
        .count() as u64
}

/// Aggregate credit statistics from a set of credits.
///
/// This function counts ALL credits by state, without filtering by time.
/// Use `filter_active_credits` or `count_active_credits` for time-aware
/// aggregation.
///
/// # Arguments
/// * `credits` - The credits to aggregate
///
/// # Returns
/// A `CreditAggregate` with counts by state.
pub fn aggregate_credits(credits: &[UsageCredit]) -> CreditAggregate {
    let mut agg = CreditAggregate::default();
    for credit in credits {
        match credit.state {
            CreditState::Active => {
                agg.active_count += 1;
                agg.active_amount += credit.amount;
            }
            CreditState::Expired => agg.expired_count += 1,
            CreditState::Redeemed => agg.redeemed_count += 1,
        }
    }
    agg
}

/// Aggregate ONLY active credits (time-aware aggregation).
///
/// This is the correct way to get aggregate statistics when you need
/// to exclude expired credits. It first filters to active credits,
/// then aggregates.
///
/// # Arguments
/// * `credits` - The credits to aggregate
/// * `now` - The current timestamp (RFC 3339 UTC)
///
/// # Returns
/// A `CreditAggregate` with counts of ONLY active credits.
pub fn aggregate_active_credits(credits: &[UsageCredit], now: &str) -> CreditAggregate {
    let active = filter_active_credits(credits, now);
    CreditAggregate {
        active_count: active.len() as u64,
        active_amount: active.iter().map(|c| c.amount).sum(),
        expired_count: 0,  // Not counting expired in active aggregation
        redeemed_count: 0, // Not counting redeemed in active aggregation
    }
}

/// Attempt to redeem a credit for a run.
///
/// This function validates at redemption time:
/// - The credit exists and is in `Active` state
/// - The credit has not expired (relative to `now`)
/// - The credit has not already been redeemed
///
/// # Arguments
/// * `credit` - The credit to redeem
/// * `run_id` - The run that is redeeming the credit
/// * `now` - The current timestamp (RFC 3339 UTC)
///
/// # Returns
/// `Ok(UsageCredit)` with the redeemed credit, or `Err(CreditError)` if
/// the redemption failed.
pub fn redeem_credit(
    credit: &UsageCredit,
    run_id: u64,
    now: &str,
) -> Result<UsageCredit, CreditError> {
    // Validate state
    if credit.state == CreditState::Redeemed {
        return Err(CreditError::AlreadyRedeemed {
            credit_id: credit.id.clone(),
            redeemed_by: credit.redeemed_by.unwrap_or(0),
        });
    }

    if credit.state == CreditState::Expired {
        return Err(CreditError::Expired {
            credit_id: credit.id.clone(),
            expires_at: credit.expires_at.clone(),
        });
    }

    // Validate expiry
    if credit.expires_at.as_str() <= now {
        return Err(CreditError::Expired {
            credit_id: credit.id.clone(),
            expires_at: credit.expires_at.clone(),
        });
    }

    // Return redeemed credit
    let mut redeemed = credit.clone();
    redeemed.state = CreditState::Redeemed;
    redeemed.redeemed_by = Some(run_id);
    Ok(redeemed)
}

/// Error types for credit operations (issue #1913).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CreditError {
    /// The credit has expired.
    Expired {
        credit_id: String,
        expires_at: String,
    },
    /// The credit has already been redeemed.
    AlreadyRedeemed { credit_id: String, redeemed_by: u64 },
    /// The credit was not found.
    NotFound { credit_id: String },
}

impl std::fmt::Display for CreditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CreditError::Expired {
                credit_id,
                expires_at,
            } => {
                write!(f, "credit {} expired at {}", credit_id, expires_at)
            }
            CreditError::AlreadyRedeemed {
                credit_id,
                redeemed_by,
            } => {
                write!(
                    f,
                    "credit {} already redeemed by run {}",
                    credit_id, redeemed_by
                )
            }
            CreditError::NotFound { credit_id } => {
                write!(f, "credit {} not found", credit_id)
            }
        }
    }
}

impl std::error::Error for CreditError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_credit(id: &str, expires_at: &str) -> UsageCredit {
        UsageCredit {
            id: id.to_string(),
            amount: 10,
            granted_at: "2024-01-01T00:00:00Z".to_string(),
            expires_at: expires_at.to_string(),
            source: "test".to_string(),
            state: CreditState::Active,
            redeemed_by: None,
        }
    }

    #[test]
    fn is_credit_active_respects_expiry() {
        let now = "2024-06-01T12:00:00Z";
        let future_credit = make_credit("future", "2024-12-01T00:00:00Z");
        let past_credit = make_credit("past", "2024-01-01T00:00:00Z");

        assert!(is_credit_active(&future_credit, now));
        assert!(!is_credit_active(&past_credit, now));
    }

    #[test]
    fn is_credit_active_respects_state() {
        let now = "2024-06-01T12:00:00Z";
        let mut expired_credit = make_credit("expired", "2024-12-01T00:00:00Z");
        expired_credit.state = CreditState::Expired;

        let mut redeemed_credit = make_credit("redeemed", "2024-12-01T00:00:00Z");
        redeemed_credit.state = CreditState::Redeemed;
        redeemed_credit.redeemed_by = Some(123);

        assert!(!is_credit_active(&expired_credit, now));
        assert!(!is_credit_active(&redeemed_credit, now));
    }

    #[test]
    fn filter_active_credits_excludes_expired() {
        let now = "2024-06-01T12:00:00Z";
        let credits = vec![
            make_credit("active1", "2024-12-01T00:00:00Z"),
            make_credit("expired1", "2024-01-01T00:00:00Z"),
            make_credit("active2", "2024-11-01T00:00:00Z"),
        ];

        let filtered = filter_active_credits(&credits, now);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].id, "active1");
        assert_eq!(filtered[1].id, "active2");
    }

    #[test]
    fn count_active_credits_matches_filter() {
        let now = "2024-06-01T12:00:00Z";
        let credits = vec![
            make_credit("active1", "2024-12-01T00:00:00Z"),
            make_credit("expired1", "2024-01-01T00:00:00Z"),
            make_credit("active2", "2024-11-01T00:00:00Z"),
        ];

        let count = count_active_credits(&credits, now);
        let filtered = filter_active_credits(&credits, now);

        assert_eq!(count, filtered.len() as u64);
        assert_eq!(count, 2);
    }

    #[test]
    fn aggregate_active_credits_no_double_counting() {
        let now = "2024-06-01T12:00:00Z";
        let credits = vec![
            make_credit("active1", "2024-12-01T00:00:00Z"),
            make_credit("expired1", "2024-01-01T00:00:00Z"),
            make_credit("active2", "2024-11-01T00:00:00Z"),
        ];

        let agg = aggregate_active_credits(&credits, now);
        assert_eq!(agg.active_count, 2);
        assert_eq!(agg.active_amount, 20); // 2 credits * 10 amount
    }

    #[test]
    fn redeem_credit_succeeds_for_active() {
        let credit = make_credit("test", "2024-12-01T00:00:00Z");
        let now = "2024-06-01T12:00:00Z";

        let result = redeem_credit(&credit, 42, now);
        assert!(result.is_ok());

        let redeemed = result.unwrap();
        assert_eq!(redeemed.state, CreditState::Redeemed);
        assert_eq!(redeemed.redeemed_by, Some(42));
    }

    #[test]
    fn redeem_credit_fails_for_expired() {
        let credit = make_credit("test", "2024-01-01T00:00:00Z");
        let now = "2024-06-01T12:00:00Z";

        let result = redeem_credit(&credit, 42, now);
        assert!(result.is_err());

        match result {
            Err(CreditError::Expired { credit_id, .. }) => {
                assert_eq!(credit_id, "test");
            }
            _ => panic!("expected Expired error"),
        }
    }

    #[test]
    fn redeem_credit_fails_for_already_redeemed() {
        let mut credit = make_credit("test", "2024-12-01T00:00:00Z");
        credit.state = CreditState::Redeemed;
        credit.redeemed_by = Some(123);

        let now = "2024-06-01T12:00:00Z";
        let result = redeem_credit(&credit, 42, now);

        assert!(result.is_err());
        match result {
            Err(CreditError::AlreadyRedeemed {
                credit_id,
                redeemed_by,
            }) => {
                assert_eq!(credit_id, "test");
                assert_eq!(redeemed_by, 123);
            }
            _ => panic!("expected AlreadyRedeemed error"),
        }
    }
}
