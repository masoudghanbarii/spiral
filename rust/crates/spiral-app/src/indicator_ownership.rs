//! Indicator ownership mechanism (issue #133): ensures exactly one
//! component renders the loading indicator for each async state.
//!
//! The problem: when a work item enters an async state (planning,
//! building, verifying), multiple sub-components may independently
//! render loading spinners or progress indicators, creating visual
//! clutter and confusion.
//!
//! The solution: a state-to-owner mapping that assigns exactly one
//! component to render the indicator for each state. Components query
//! the ownership check before rendering their indicator.

use spiral_core::state::ItemState;

/// The owner of the loading indicator for a given state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndicatorOwner {
    /// The plan-row widget owns the indicator during planning.
    PlanRow,
    /// The status badge owns the indicator during building and verifying.
    StatusBadge,
    /// No component should render an indicator (e.g., settled states).
    None,
}

/// Determine which component owns the loading indicator for a state.
///
/// This is the single source of truth for indicator ownership. All
/// components must query this before rendering their indicator.
pub fn indicator_owner(state: ItemState) -> IndicatorOwner {
    match state {
        // Planning phase: the plan-row widget owns the indicator.
        ItemState::Planning => IndicatorOwner::PlanRow,
        // Building phase: the status badge owns the indicator.
        ItemState::Building => IndicatorOwner::StatusBadge,
        // Verifying phase: the status badge owns the indicator.
        ItemState::Verifying => IndicatorOwner::StatusBadge,
        // Post-settle continuation window open (#3075): work is still active.
        ItemState::Settling => IndicatorOwner::StatusBadge,
        // All other states: no indicator should be rendered.
        _ => IndicatorOwner::None,
    }
}

/// Check if a component should render the loading indicator for a state.
///
/// Returns `true` if the component is the owner of the indicator for
/// this state and should render it. Returns `false` otherwise.
///
/// # Arguments
///
/// * `component_owner` - The component's owner type (e.g., PlanRow, StatusBadge)
/// * `state` - The current state of the work item
///
/// # Returns
///
/// `true` if the component should render the indicator, `false` otherwise.
pub fn should_render_indicator(component_owner: IndicatorOwner, state: ItemState) -> bool {
    indicator_owner(state) == component_owner
}
