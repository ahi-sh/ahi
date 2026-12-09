//! Shared rule, skill, worker, and SSH-target identifier validation.

/// Valid identifier grammar shared across `ahi.hooks.yaml`, `ahi.modes.yaml`,
/// skills, SSH targets, and delegation worker labels: 1 to 64 ASCII letters,
/// digits, `-`, `_`, or `.`.
pub fn valid_rule_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_bounded_ascii_identifiers_and_rejects_empty_or_invalid() {
        assert!(valid_rule_id("cargo-test"));
        assert!(valid_rule_id("worker_1.local"));
        assert!(!valid_rule_id(""));
        assert!(!valid_rule_id(&"a".repeat(65)));
        assert!(!valid_rule_id("bad/name"));
        assert!(!valid_rule_id("bad name"));
    }
}
