//! Session cost and context usage/capacity figures.
//!
//! `None` means a figure is unknown. The backend fills these figures; current
//! context usage/capacity is rendered within the input's upper rule, and
//! cumulative reported cost appears in the commands popup status line.

/// Latest response's context figures and cumulative reported usage cost.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct SessionMeters {
    pub(crate) cost_usd: Option<f64>,
    pub(crate) context_tokens: Option<u64>,
    pub(crate) context_window: Option<u64>,
}

impl SessionMeters {
    /// Record one usage report. Context used becomes this report's input count.
    pub(crate) fn record_usage(&mut self, input_tokens: u64, cost_usd: Option<f64>) {
        self.cost_usd = match (self.context_tokens, self.cost_usd, cost_usd) {
            (None, _, cost) => cost,
            (Some(_), Some(total), Some(cost)) => {
                let total = total + cost;
                total.is_finite().then_some(total)
            }
            _ => None,
        };
        self.context_tokens = Some(input_tokens);
    }

    pub(crate) fn set_context_window(&mut self, window: u64) {
        self.context_window = Some(window);
    }

    /// Drop cost and context figures.
    pub(crate) fn clear_counts(&mut self) {
        *self = Self::default();
    }
}
