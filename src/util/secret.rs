//! Redacting wrapper for credentials and authentication headers.
//!
//! `SecretString` never leaks its inner bytes through `Debug` or `Display`;
//! callers must explicitly invoke `.expose()` at the boundary where the secret
//! is transmitted or validated.

use std::fmt;

use serde::{Deserialize, Serialize};

/// A sensitive string value whose `Debug` and `Display` representations always
/// render as `[REDACTED]`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Explicitly access the underlying secret string at an authorized boundary.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_and_display_never_reveal_secret_contents() {
        let secret = SecretString::new("sk-live-super-secret-value");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(format!("{secret}"), "[REDACTED]");
        assert_eq!(secret.expose(), "sk-live-super-secret-value");
    }
}
