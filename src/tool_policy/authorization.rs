//! Capability token proving that a model tool call passed `tool_policy`
//! authorization (and, when required, an operator approval or session grant).
//!
//! Because `AuthorizedCall` has private fields and no public constructor
//! outside `tool_policy`, `tools::execute` cannot be invoked without a valid
//! policy verdict.

use super::Verdict;

/// Proof that a proposed tool call was authorized by a specific policy rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthorizedCall {
    rule_id: String,
    _private: (),
}

impl AuthorizedCall {
    /// Mint an authorization proof from a direct `Approve` verdict.
    /// Returns `None` for `Deny` or `Ask`.
    pub fn from_approve(verdict: Verdict) -> Option<Self> {
        match verdict {
            Verdict::Approve { rule_id } => Some(Self {
                rule_id,
                _private: (),
            }),
            Verdict::Ask { .. } | Verdict::Deny { .. } => None,
        }
    }

    /// Mint an authorization proof from an `Ask` verdict satisfied by an
    /// already-verified scoped `SessionGrant`.
    pub fn from_session_grant(verdict: Verdict, grant_matched: bool) -> Option<Self> {
        if !grant_matched {
            return None;
        }
        match verdict {
            Verdict::Ask { rule_id } => Some(Self {
                rule_id,
                _private: (),
            }),
            Verdict::Approve { .. } | Verdict::Deny { .. } => None,
        }
    }

    /// Mint an authorization proof from an `Ask` verdict after the operator
    /// explicitly approved the batch (`ToolDecision::Approve` or
    /// `ToolDecision::ApproveForSession`).
    pub fn from_operator_approval(verdict: Verdict, approved: bool) -> Option<Self> {
        if !approved {
            return None;
        }
        match verdict {
            Verdict::Ask { rule_id } => Some(Self {
                rule_id,
                _private: (),
            }),
            Verdict::Approve { .. } | Verdict::Deny { .. } => None,
        }
    }

    /// The policy rule ID that authorized execution.
    pub fn rule_id(&self) -> &str {
        &self.rule_id
    }

    /// Test-only constructor for exercising `tools::execute` directly in unit tests.
    #[cfg(test)]
    pub(crate) fn for_test(rule_id: impl Into<String>) -> Self {
        Self {
            rule_id: rule_id.into(),
            _private: (),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_token_only_mints_from_valid_authorization_paths() {
        assert!(AuthorizedCall::from_approve(Verdict::Deny { rule_id: None }).is_none());
        assert!(AuthorizedCall::from_approve(Verdict::Ask {
            rule_id: "r1".into()
        })
        .is_none());
        let approved = AuthorizedCall::from_approve(Verdict::Approve {
            rule_id: "r1".into(),
        })
        .expect("Approve mints token");
        assert_eq!(approved.rule_id(), "r1");

        assert!(AuthorizedCall::from_operator_approval(
            Verdict::Deny {
                rule_id: Some("d1".into())
            },
            true
        )
        .is_none());
        assert!(AuthorizedCall::from_operator_approval(
            Verdict::Ask {
                rule_id: "a1".into()
            },
            false
        )
        .is_none());
        let human = AuthorizedCall::from_operator_approval(
            Verdict::Ask {
                rule_id: "a1".into(),
            },
            true,
        )
        .expect("approved Ask mints token");
        assert_eq!(human.rule_id(), "a1");

        assert!(AuthorizedCall::from_session_grant(
            Verdict::Ask {
                rule_id: "g1".into()
            },
            false
        )
        .is_none());
        let granted = AuthorizedCall::from_session_grant(
            Verdict::Ask {
                rule_id: "g1".into(),
            },
            true,
        )
        .expect("matched session grant mints token");
        assert_eq!(granted.rule_id(), "g1");
    }
}
