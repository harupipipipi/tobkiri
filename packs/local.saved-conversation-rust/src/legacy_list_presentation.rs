//! Owner-bound conversation list projection for a single Store invocation.

use crate::legacy_read::{self, ReadError};
use saved_conversation_presentation::project_value;

/// Reuse the legacy owner snapshot and add its optional presentation.
pub(super) fn list(profile: &str, document: Option<&str>) -> Result<String, ReadError> {
    let snapshot = legacy_read::list_snapshot(profile, document)?;
    let owner_result = legacy_read::encode_owner_snapshot(&snapshot)?;
    legacy_read::encode_presented_owner_reply(owner_result, project_value(snapshot).ok())
}

#[cfg(test)]
mod tests;
