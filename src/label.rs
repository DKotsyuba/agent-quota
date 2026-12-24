//! Owner display names per account.
//!
//! A label is presentation only: no ranking, admission, digest or identity reads
//! it, and it never appears in text delivered to agents.

use crate::setting::AccountSetting;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Upper bound of a trimmed label, in UTF-8 bytes.
pub(crate) const MAX_LABEL_BYTES: usize = 64;

/// One stored account label as committed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct Label {
    pub account: String,
    pub label: String,
    /// Server commit time in Unix seconds.
    pub set_at: f64,
    /// Peer UID that committed the label.
    pub set_by_uid: u32,
    /// Label revision created by this label.
    pub revision: u64,
}

/// Requested value of a `label_set`, already validated.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SetLabel {
    pub label: String,
}

impl AccountSetting for SetLabel {
    const KIND: &'static str = "label";
    type Record = Label;

    /// The requested label.
    fn payload(&self) -> Value {
        json!({"label":self.label})
    }

    /// The label as committed.
    fn record(&self, account: &str, set_at: f64, set_by_uid: u32, revision: u64) -> Label {
        Label {
            account: account.to_owned(),
            label: self.label.clone(),
            set_at,
            set_by_uid,
            revision,
        }
    }

    /// The labelled account.
    fn account(record: &Label) -> &str {
        &record.account
    }
}

/// Whether a character changes the direction of the surrounding text.
fn bidi_format(character: char) -> bool {
    matches!(character, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// Validates a `label_set` value: trimmed, 1–64 UTF-8 bytes, without control or
/// bidirectional formatting characters.
pub(crate) fn set_label(text: &str) -> Result<SetLabel, &'static str> {
    let text = text.trim();
    if text.is_empty()
        || text.len() > MAX_LABEL_BYTES
        || text.chars().any(|c| c.is_control() || bidi_format(c))
    {
        return Err("invalid_request");
    }
    Ok(SetLabel {
        label: text.to_owned(),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "Explicit regression assertions")]
mod tests {
    use super::*;

    /// A label is trimmed, bounded in bytes and free of control and bidi characters.
    #[test]
    fn set_label_validation() {
        assert_eq!(set_label("  My GLM ").unwrap().label, "My GLM");
        assert!(set_label(&"a".repeat(MAX_LABEL_BYTES)).is_ok());
        assert!(set_label(&"я".repeat(MAX_LABEL_BYTES / 2)).is_ok());
        let long = "я".repeat(MAX_LABEL_BYTES / 2 + 1);
        for text in [
            "",
            "   ",
            long.as_str(),
            "a\nb",
            "a\tb",
            "a\u{0}b",
            "a\u{85}b",
            "a\u{61c}b",
            "a\u{200e}b",
            "a\u{200f}b",
            "a\u{202a}b",
            "a\u{202e}b",
            "a\u{2066}b",
            "a\u{2069}b",
        ] {
            assert_eq!(set_label(text), Err("invalid_request"), "{text:?}");
        }
    }
}
