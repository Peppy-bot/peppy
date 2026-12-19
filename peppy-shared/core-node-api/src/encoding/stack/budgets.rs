//! The time budgets carried by every goal that adds nodes to a stack:
//! `stack launch`, `stack build` and `stack join`.

use crate::Result;

/// The idle budget in seconds of adding a node and of starting one when the
/// caller sets none.
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 600;

/// What every goal that adds nodes to a stack runs under: the idle budget of
/// each phase, a positive number of seconds, and the deadline of the whole
/// operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackBudgets {
    pub node_add_idle_timeout_secs: u64,
    pub node_build_idle_timeout_secs: u64,
    pub node_run_idle_timeout_secs: u64,
    /// Whole-operation deadline. `None` means no overall deadline is
    /// enforced (only idle timeouts apply); the wire carries 0 for it.
    pub max_timeout_secs: Option<u64>,
}

impl StackBudgets {
    pub fn new(
        node_add_idle_timeout_secs: u64,
        node_build_idle_timeout_secs: u64,
        node_run_idle_timeout_secs: u64,
        max_timeout_secs: Option<u64>,
    ) -> Self {
        Self {
            node_add_idle_timeout_secs,
            node_build_idle_timeout_secs,
            node_run_idle_timeout_secs,
            max_timeout_secs,
        }
    }

    /// The budgets as one goal's wire fields carry them. An idle budget of 0
    /// is refused: a phase idles for at least one second.
    pub(super) fn decode(
        node_add_idle_timeout_secs: u64,
        node_build_idle_timeout_secs: u64,
        node_run_idle_timeout_secs: u64,
        max_timeout_secs: u64,
    ) -> Result<Self> {
        Ok(Self {
            node_add_idle_timeout_secs: idle_secs(
                node_add_idle_timeout_secs,
                "node_add_idle_timeout_secs",
            )?,
            node_build_idle_timeout_secs: idle_secs(
                node_build_idle_timeout_secs,
                "node_build_idle_timeout_secs",
            )?,
            node_run_idle_timeout_secs: idle_secs(
                node_run_idle_timeout_secs,
                "node_run_idle_timeout_secs",
            )?,
            max_timeout_secs: (max_timeout_secs > 0).then_some(max_timeout_secs),
        })
    }
}

/// An idle budget off the wire; the refusal names the field.
fn idle_secs(value: u64, field: &str) -> Result<u64> {
    if value == 0 {
        return Err(crate::Error::Decoding(format!(
            "`{field}` is 0; give the phase a positive number of seconds"
        )));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encoding::decoding_error;

    /// The budgets of a goal carrying those wire timeouts, in the order
    /// `decode` reads them.
    fn decode_budgets(timeouts: [u64; 4]) -> Result<StackBudgets> {
        let [add, build, run, max] = timeouts;
        StackBudgets::decode(add, build, run, max)
    }

    /// An idle budget of 0 is refused, naming its phase; a deadline of 0 is
    /// no deadline.
    #[test]
    fn a_zero_idle_budget_is_refused_and_a_zero_deadline_is_none() {
        for (timeouts, field) in [
            ([0, 1, 1, 0], "node_add_idle_timeout_secs"),
            ([1, 0, 1, 0], "node_build_idle_timeout_secs"),
            ([1, 1, 0, 0], "node_run_idle_timeout_secs"),
        ] {
            let refusal = decoding_error(decode_budgets(timeouts));
            assert!(refusal.contains(field), "{refusal}");
        }
        assert_eq!(
            decode_budgets([1, 1, 1, 0]).expect("decode"),
            StackBudgets::new(1, 1, 1, None)
        );
    }

    #[test]
    fn budgets_carry_their_timeouts() {
        assert_eq!(
            decode_budgets([42, 900, 73, 1200]).expect("decode"),
            StackBudgets::new(42, 900, 73, Some(1200))
        );
    }
}
