//! Bounded staging of a single mutation against the original locked Registry.

use crate::{
    failure::{SourceError, SourceResult},
    registry::Registry,
    state::{Clock, DocumentStore, text},
};
use ordered_python_compat::{
    CodecError, PyValue, dumps_bounded, dumps_pretty_document, loads_finite_python_json as loads,
};

/// Ceiling shared by the locked Registry document and its escaped proposal.
pub const MAX_PUBLICATION_BYTES: usize = 1024 * 1024;

/// Failure before the caller receives a Registry replacement proposal.
#[derive(Clone, Debug, PartialEq)]
pub enum PublicationError {
    /// Exact original failure used for differential testing. Wire adapters
    /// expose only fixed classes.
    Source(SourceError),
    /// The input is outside the codec or adaptation's represented domain.
    RequiresOwner,
    /// An input, document or escaped proposal exceeds its bound.
    Limit,
    /// The codec could not allocate its bounded working set.
    Resource,
    /// The trusted clock failed to produce the original UTC timestamp.
    Clock,
}

impl From<CodecError> for PublicationError {
    fn from(error: CodecError) -> Self {
        match error {
            CodecError::ByteLimit | CodecError::NodeLimit => Self::Limit,
            CodecError::Resource => Self::Resource,
            _ => Self::RequiresOwner,
        }
    }
}

/// Exact replacement and owner result strings, without publication authority.
#[derive(Clone, Debug, PartialEq)]
pub struct PublicationProposal {
    pub document: String,
    pub owner_result: String,
}

pub(crate) fn check_input_size<'a>(
    inputs: impl IntoIterator<Item = &'a str>,
) -> Result<(), PublicationError> {
    if inputs
        .into_iter()
        .any(|raw| raw.len() > MAX_PUBLICATION_BYTES)
    {
        return Err(PublicationError::Limit);
    }
    Ok(())
}

pub(crate) fn stage_registry_mutation<'document, C: Clock>(
    profile: &str,
    document: Option<&'document str>,
    clock: C,
    mutate: impl FnOnce(&mut Registry<LockedDocument<'document>, C>) -> SourceResult<PyValue>,
) -> Result<PublicationProposal, PublicationError> {
    let store = LockedDocument {
        raw: document,
        replacement: None,
        observed: false,
    };
    let mut registry =
        Registry::new(&text(profile), store, clock).map_err(PublicationError::Source)?;
    let outcome = mutate(&mut registry);
    let (store, _) = registry.into_parts();
    let result = outcome.map_err(|error| match error.exception_class {
        "PublicationDocumentUnrepresented" => PublicationError::RequiresOwner,
        "PublicationDocumentLimit" => PublicationError::Limit,
        "PublicationDocumentResource" => PublicationError::Resource,
        "ClockUnavailable" => PublicationError::Clock,
        _ => PublicationError::Source(error),
    })?;
    let proposal = PublicationProposal {
        document: store
            .replacement
            .expect("successful mutation stages exactly one replacement"),
        owner_result: dumps_bounded(&result, MAX_PUBLICATION_BYTES)?,
    };
    encode_publication_reply(&proposal)?;
    Ok(proposal)
}

/// Encode a bounded wire reply while preserving raw JSON numbers in its strings.
pub fn encode_publication_reply(
    proposal: &PublicationProposal,
) -> Result<String, PublicationError> {
    dumps_bounded(
        &PyValue::object([
            ("document".into(), text(&proposal.document)),
            ("owner_result".into(), text(&proposal.owner_result)),
        ]),
        MAX_PUBLICATION_BYTES,
    )
    .map_err(Into::into)
}

pub(crate) struct LockedDocument<'a> {
    raw: Option<&'a str>,
    replacement: Option<String>,
    observed: bool,
}

impl DocumentStore for LockedDocument<'_> {
    fn read(&mut self) -> SourceResult<Option<PyValue>> {
        assert!(!self.observed, "mutation has one original locked read");
        self.observed = true;
        self.raw.map(loads).transpose().map_err(codec_failure)
    }

    fn write(&mut self, document: &PyValue) -> SourceResult<()> {
        assert!(
            self.replacement.is_none(),
            "mutation stages exactly one replacement"
        );
        self.replacement =
            Some(dumps_pretty_document(document, MAX_PUBLICATION_BYTES).map_err(codec_failure)?);
        Ok(())
    }
}

fn codec_failure(error: CodecError) -> SourceError {
    SourceError::new(
        match error {
            CodecError::ByteLimit | CodecError::NodeLimit => "PublicationDocumentLimit",
            CodecError::Resource => "PublicationDocumentResource",
            _ => "PublicationDocumentUnrepresented",
        },
        "locked Registry document codec boundary",
    )
}
