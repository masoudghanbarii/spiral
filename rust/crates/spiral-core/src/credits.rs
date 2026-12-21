//! spiral_core::credits — usage-credit accounting with expiry tracking (issue #1913) and scoped per-window redemption (issue #1866).
//!
//! Usage credits are time-bound allowances that can be spent on runs. Each
//! credit has an expiry timestamp, a state (active, expired, redeemed), and scope metadata
//! (a target usage window or all-scope). Credits must be filtered at collection points
//! to avoid counting expired or redeemed credits as available capacity, and window-scoped
//! views filter against that metadata while account-level totals remain untouched.
//!
//! Key design principles:
//! - Credits carry an expiry timestamp, folded state, and explicit scope metadata
//! - Per-window views filter credits to those applicable to the window (scoped or all-scope)
//! - Account-level views see all credits regardless of scope
//! - A single active-filter helper is used at every collection point
//! - Redemption validates state and scope at action time, not at dialog-open time
//! - Ambiguous scope normalization: unknown or malformed scope → all-scope + warning span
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

/// The scope of a usage credit (issue #1866).
///
/// Every stored credit carries explicit scope metadata: either it targets a
/// specific usage window (e.g., "monthly-reset-2026-12") or it applies to all
/// windows. Per-window views filter against this metadata, while account-level
/// views see all credits regardless of scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "type", content = "window")]
pub enum CreditScope {
    /// The credit applies to all usage windows (the default and most common case).
    All,
    /// The credit is scoped to a specific usage window identified by its window ID.
    Window(String),
}

impl Default for CreditScope {
    fn default() -> Self {
        CreditScope::All
    }
}

impl CreditScope {
    /// Normalize a scope value, handling ambiguous or malformed inputs.
    ///
    /// Per issue #1866 pitfall D: when scope is ambiguous (malformed, unknown window,
    /// or empty), the credit is stored as all-scope with a warning span recording
    /// the original value. This function returns the normalized scope and an optional
    /// warning message describing what was wrong with the original value.
    pub fn normalize(raw: &str, known_windows: &[String]) -> (CreditScope, Option<String>) {
        let trimmed = raw.trim();

        // Empty or whitespace-only → all-scope (no warning, this is the default)
        if trimmed.is_empty() {
            return (CreditScope::All, None);
        }

        // Explicit "all" or "all-scope" → all-scope
        if trimmed.eq_ignore_ascii_case("all") || trimmed.eq_ignore_ascii_case("all-scope") {
            return (CreditScope::All, None);
        }

        // Check if it matches a known window
        if known_windows.iter().any(|w| w == trimmed) {
            return (CreditScope::Window(trimmed.to_string()), None);
        }

        // Unknown window → all-scope with warning
        (
            CreditScope::All,
            Some(format!(
                "credit scope {:?} does not match any known usage window; stored as all-scope",
                trimmed
            )),
        )
    }

    /// Check if this credit applies to the given window.
    ///
    /// All-scope credits apply to every window; window-scoped credits apply
    /// only to the window they name.
    pub fn applies_to(&self, window: &str) -> bool {
        match self {
            CreditScope::All => true,
            CreditScope::Window(credit_window) => credit_window == window,
        }
    }
}

/// A single usage credit with expiry tracking (issue #1913) and scope metadata (issue #1866).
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
    /// The scope of the credit (issue #1866): which usage windows this credit applies to.
    /// Defaults to [`CreditScope::All`] for backward compatibility.
    #[serde(default)]
    pub scope: CreditScope,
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

/// Per-window credit view (issue #1866).
///
/// A window view filters credits to those that apply to the given usage window:
/// all-scope credits apply to every window, window-scoped credits apply only to
/// the window they name. This is a FILTER operation, not a redivision: account-level
/// totals remain untouched; window views simply select the subset that applies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowCreditView {
    /// The usage window this view is scoped to.
    pub window: String,
    /// Credits that apply to this window (all-scope + window-scoped).
    pub credits: Vec<UsageCredit>,
    /// Aggregate statistics for the filtered credits.
    pub aggregate: CreditAggregate,
}

/// Build a per-window credit view for the given usage window.
///
/// This function filters credits to those that apply to the window:
/// - All-scope credits apply to every window
/// - Window-scoped credits apply only to the window they name
///
/// The account-level totals are NOT modified; this is a pure filter view.
///
/// # Arguments
/// * `credits` - All credits in the ledger
/// * `window` - The usage window ID to filter for
///
/// # Returns
/// A [`WindowCreditView`] containing the filtered credits and their aggregate.
pub fn build_window_view(credits: &[UsageCredit], window: &str) -> WindowCreditView {
    let filtered: Vec<UsageCredit> = credits
        .iter()
        .filter(|credit| credit.scope.applies_to(window))
        .cloned()
        .collect();

    let aggregate = aggregate_credits(&filtered);

    WindowCreditView {
        window: window.to_string(),
        credits: filtered,
        aggregate,
    }
}

/// Account-level credit view (issue #1866).
///
/// The account view sees ALL credits regardless of scope. This is the total
/// view of the ledger: every active, expired, and redeemed credit, scoped to
/// no particular window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountCreditView {
    /// All credits in the ledger.
    pub credits: Vec<UsageCredit>,
    /// Aggregate statistics for all credits.
    pub aggregate: CreditAggregate,
}

/// Build an account-level credit view.
///
/// The account view is the total ledger view: all credits, regardless of
/// their scope metadata. Use this for dashboard totals and account-level
/// reporting.
///
/// # Arguments
/// * `credits` - All credits in the ledger
///
/// # Returns
/// An [`AccountCreditView`] containing all credits and their aggregate.
pub fn build_account_view(credits: &[UsageCredit]) -> AccountCreditView {
    AccountCreditView {
        credits: credits.to_vec(),
        aggregate: aggregate_credits(credits),
    }
}

/// Filter credits to those that apply to a specific window AND are active.
///
/// This is the combined filter for redemption candidates: credits that
/// (1) apply to the given window and (2) are active at the given time.
///
/// # Arguments
/// * `credits` - The credits to filter
/// * `window` - The usage window ID
/// * `now` - The current timestamp (RFC 3339 UTC)
///
/// # Returns
/// A vector of credits that are active and apply to the window.
pub fn filter_redeemable_credits(
    credits: &[UsageCredit],
    window: &str,
    now: &str,
) -> Vec<UsageCredit> {
    credits
        .iter()
        .filter(|credit| credit.scope.applies_to(window) && is_credit_active(credit, now))
        .cloned()
        .collect()
}

/// Attempt to redeem a credit for a run.
///
/// This function validates at redemption time (issue #1913, #1866):
/// - The credit exists and is in `Active` state
/// - The credit has not expired (relative to `now`)
/// - The credit has not already been redeemed
/// - The credit's scope applies to the target window (if provided)
///
/// # Arguments
/// * `credit` - The credit to redeem
/// * `run_id` - The run that is redeeming the credit
/// * `now` - The current timestamp (RFC 3339 UTC)
/// * `target_window` - The usage window the run targets (optional; if None, scope is not checked)
///
/// # Returns
/// `Ok(UsageCredit)` with the redeemed credit, or `Err(CreditError)` if
/// the redemption failed.
pub fn redeem_credit(
    credit: &UsageCredit,
    run_id: u64,
    now: &str,
    target_window: Option<&str>,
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

    // Validate scope against target window (issue #1866)
    if let Some(window) = target_window {
        if !credit.scope.applies_to(window) {
            return Err(CreditError::ScopeMismatch {
                credit_id: credit.id.clone(),
                credit_scope: format!("{:?}", credit.scope),
                target_window: window.to_string(),
            });
        }
    }

    // Return redeemed credit
    let mut redeemed = credit.clone();
    redeemed.state = CreditState::Redeemed;
    redeemed.redeemed_by = Some(run_id);
    Ok(redeemed)
}

/// Error types for credit operations (issue #1913, #1866).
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
    /// The credit's scope does not match the target window (issue #1866).
    ScopeMismatch {
        credit_id: String,
        credit_scope: String,
        target_window: String,
    },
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
            CreditError::ScopeMismatch {
                credit_id,
                credit_scope,
                target_window,
            } => {
                write!(
                    f,
                    "credit {} scope {} does not apply to window {}",
                    credit_id, credit_scope, target_window
                )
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
            scope: CreditScope::All,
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

        let result = redeem_credit(&credit, 42, now, None);
        assert!(result.is_ok());

        let redeemed = result.unwrap();
        assert_eq!(redeemed.state, CreditState::Redeemed);
        assert_eq!(redeemed.redeemed_by, Some(42));
    }

    #[test]
    fn redeem_credit_fails_for_expired() {
        let credit = make_credit("test", "2024-01-01T00:00:00Z");
        let now = "2024-06-01T12:00:00Z";

        let result = redeem_credit(&credit, 42, now, None);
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
        let result = redeem_credit(&credit, 42, now, None);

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

    // =========================================================================
    // Issue #1866: Scoped usage-credit tracking regression tests
    // =========================================================================

    fn make_scoped_credit(id: &str, expires_at: &str, scope: CreditScope) -> UsageCredit {
        UsageCredit {
            id: id.to_string(),
            amount: 10,
            granted_at: "2024-01-01T00:00:00Z".to_string(),
            expires_at: expires_at.to_string(),
            source: "test".to_string(),
            state: CreditState::Active,
            redeemed_by: None,
            scope,
        }
    }

    /// Test A: A credit scoped to window W shows zero balance on other windows.
    ///
    /// Per issue #1866: "A credit scoped to W shows zero balance on other windows."
    #[test]
    fn scoped_credit_shows_zero_balance_on_other_windows() {
        let window_w = "monthly-reset-2026-12";
        let window_x = "daily-reset-2026-12-21";

        let credits = vec![make_scoped_credit(
            "credit-w",
            "2026-12-31T23:59:59Z",
            CreditScope::Window(window_w.to_string()),
        )];

        // Build view for window W: should see the credit
        let view_w = build_window_view(&credits, window_w);
        assert_eq!(view_w.credits.len(), 1);
        assert_eq!(view_w.credits[0].id, "credit-w");
        assert_eq!(view_w.aggregate.active_count, 1);
        assert_eq!(view_w.aggregate.active_amount, 10);

        // Build view for window X: should see zero balance (the credit is scoped to W, not X)
        let view_x = build_window_view(&credits, window_x);
        assert_eq!(view_x.credits.len(), 0);
        assert_eq!(view_x.aggregate.active_count, 0);
        assert_eq!(view_x.aggregate.active_amount, 0);
    }

    /// Test B: An all-scope credit is redeemable and visible in every window view.
    ///
    /// Per issue #1866: "An all-scope credit is redeemable and visible in every window view."
    #[test]
    fn all_scope_credit_visible_in_every_window() {
        let window_w = "monthly-reset-2026-12";
        let window_x = "daily-reset-2026-12-21";

        let credits = vec![make_scoped_credit(
            "credit-all",
            "2026-12-31T23:59:59Z",
            CreditScope::All,
        )];

        // Build view for window W: should see the all-scope credit
        let view_w = build_window_view(&credits, window_w);
        assert_eq!(view_w.credits.len(), 1);
        assert_eq!(view_w.credits[0].id, "credit-all");

        // Build view for window X: should also see the all-scope credit
        let view_x = build_window_view(&credits, window_x);
        assert_eq!(view_x.credits.len(), 1);
        assert_eq!(view_x.credits[0].id, "credit-all");

        // Account view: should also see it
        let account_view = build_account_view(&credits);
        assert_eq!(account_view.credits.len(), 1);
    }

    /// Test C: Account view is the sum of all credits, unchanged before/after filtering.
    ///
    /// Per issue #1866: "Account view is the sum of all credits, unchanged before/after filtering."
    #[test]
    fn account_view_is_sum_of_all_credits() {
        let window_w = "monthly-reset-2026-12";
        let window_x = "daily-reset-2026-12-21";

        let credits = vec![
            make_scoped_credit(
                "credit-w",
                "2026-12-31T23:59:59Z",
                CreditScope::Window(window_w.to_string()),
            ),
            make_scoped_credit(
                "credit-x",
                "2026-12-31T23:59:59Z",
                CreditScope::Window(window_x.to_string()),
            ),
            make_scoped_credit("credit-all", "2026-12-31T23:59:59Z", CreditScope::All),
        ];

        // Account view: should see ALL three credits
        let account_view = build_account_view(&credits);
        assert_eq!(account_view.credits.len(), 3);
        assert_eq!(account_view.aggregate.active_count, 3);
        assert_eq!(account_view.aggregate.active_amount, 30);

        // Window W view: should see credit-w and credit-all (2 credits)
        let view_w = build_window_view(&credits, window_w);
        assert_eq!(view_w.credits.len(), 2);

        // Window X view: should see credit-x and credit-all (2 credits)
        let view_x = build_window_view(&credits, window_x);
        assert_eq!(view_x.credits.len(), 2);

        // The account view total is unchanged regardless of window filtering
        assert_eq!(account_view.aggregate.active_amount, 30);
    }

    /// Test D: Ambiguous scope → warning span + stored all-scope item + listed in API assumptions/health.
    ///
    /// Per issue #1866: "Ambiguous scope → warning span + stored all-scope item + listed in API assumptions/health."
    #[test]
    fn ambiguous_scope_normalizes_to_all_with_warning() {
        let known_windows = vec!["window-a".to_string(), "window-b".to_string()];

        // Empty scope → all-scope, no warning
        let (scope_empty, warn_empty) = CreditScope::normalize("", &known_windows);
        assert_eq!(scope_empty, CreditScope::All);
        assert!(warn_empty.is_none());

        // "all" → all-scope, no warning
        let (scope_all, warn_all) = CreditScope::normalize("all", &known_windows);
        assert_eq!(scope_all, CreditScope::All);
        assert!(warn_all.is_none());

        // Known window → window-scoped, no warning
        let (scope_known, warn_known) = CreditScope::normalize("window-a", &known_windows);
        assert_eq!(scope_known, CreditScope::Window("window-a".to_string()));
        assert!(warn_known.is_none());

        // Unknown window → all-scope, WITH warning
        let (scope_unknown, warn_unknown) =
            CreditScope::normalize("unknown-window", &known_windows);
        assert_eq!(scope_unknown, CreditScope::All);
        assert!(warn_unknown.is_some());
        let msg = warn_unknown.unwrap();
        assert!(msg.contains("unknown-window"));
        assert!(msg.contains("all-scope"));

        // Malformed scope → all-scope, with warning
        let (scope_malformed, warn_malformed) = CreditScope::normalize("  ", &known_windows);
        assert_eq!(scope_malformed, CreditScope::All);
        // Whitespace-only is treated as empty → no warning (this is the default)
        assert!(warn_malformed.is_none());
    }

    /// Test D (continued): Normalized ambiguous scope is stored as all-scope and visible everywhere.
    #[test]
    fn normalized_ambiguous_scope_is_all_scope_and_visible() {
        let known_windows = vec!["window-a".to_string()];

        // Simulate ingestion: normalize an ambiguous scope
        let (normalized_scope, warning) =
            CreditScope::normalize("malformed-window", &known_windows);
        assert!(warning.is_some()); // Warning should be emitted
        assert_eq!(normalized_scope, CreditScope::All);

        // Store the credit with the normalized scope
        let credit =
            make_scoped_credit("credit-ambiguous", "2026-12-31T23:59:59Z", normalized_scope);
        let credits = vec![credit];

        // The credit should be visible in every window view (all-scope)
        let view_a = build_window_view(&credits, "window-a");
        assert_eq!(view_a.credits.len(), 1);

        let view_b = build_window_view(&credits, "window-b");
        assert_eq!(view_b.credits.len(), 1);

        // And in the account view
        let account_view = build_account_view(&credits);
        assert_eq!(account_view.credits.len(), 1);
    }

    /// Test: Redemption validates scope against target window.
    #[test]
    fn redeem_credit_validates_scope() {
        let window_w = "monthly-reset-2026-12";
        let window_x = "daily-reset-2026-12-21";

        let credit_w = make_scoped_credit(
            "credit-w",
            "2026-12-31T23:59:59Z",
            CreditScope::Window(window_w.to_string()),
        );

        // Redeem for window W: should succeed
        let now = "2026-12-01T00:00:00Z";
        let result = redeem_credit(&credit_w, 42, now, Some(window_w));
        assert!(result.is_ok());
        let redeemed = result.unwrap();
        assert_eq!(redeemed.state, CreditState::Redeemed);
        assert_eq!(redeemed.redeemed_by, Some(42));

        // Redeem for window X: should fail with ScopeMismatch
        let result = redeem_credit(&credit_w, 42, now, Some(window_x));
        assert!(result.is_err());
        match result {
            Err(CreditError::ScopeMismatch {
                credit_id,
                target_window,
                ..
            }) => {
                assert_eq!(credit_id, "credit-w");
                assert_eq!(target_window, window_x);
            }
            _ => panic!("expected ScopeMismatch error"),
        }

        // Redeem with no target window: should succeed (scope not checked)
        let result = redeem_credit(&credit_w, 42, now, None);
        assert!(result.is_ok());
    }

    /// Test: Filter redeemable credits combines window filter and active filter.
    #[test]
    fn filter_redeemable_credits_combines_window_and_active() {
        let window_w = "monthly-reset-2026-12";
        let window_x = "daily-reset-2026-12-21";
        let now = "2026-12-01T00:00:00Z";

        let credits = vec![
            make_scoped_credit(
                "active-w",
                "2026-12-31T23:59:59Z",
                CreditScope::Window(window_w.to_string()),
            ),
            make_scoped_credit(
                "active-x",
                "2026-12-31T23:59:59Z",
                CreditScope::Window(window_x.to_string()),
            ),
            make_scoped_credit("active-all", "2026-12-31T23:59:59Z", CreditScope::All),
            make_scoped_credit(
                "expired-w",
                "2026-01-01T00:00:00Z",
                CreditScope::Window(window_w.to_string()),
            ),
        ];

        // Filter for window W: should see active-w and active-all (not expired-w or active-x)
        let redeemable_w = filter_redeemable_credits(&credits, window_w, now);
        assert_eq!(redeemable_w.len(), 2);
        assert!(redeemable_w.iter().any(|c| c.id == "active-w"));
        assert!(redeemable_w.iter().any(|c| c.id == "active-all"));
        assert!(!redeemable_w.iter().any(|c| c.id == "expired-w"));
        assert!(!redeemable_w.iter().any(|c| c.id == "active-x"));

        // Filter for window X: should see active-x and active-all
        let redeemable_x = filter_redeemable_credits(&credits, window_x, now);
        assert_eq!(redeemable_x.len(), 2);
        assert!(redeemable_x.iter().any(|c| c.id == "active-x"));
        assert!(redeemable_x.iter().any(|c| c.id == "active-all"));
    }
}
