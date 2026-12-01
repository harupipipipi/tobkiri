//! Layouts for the original Profile-owned registry adapters.

use tobkiri_store::LegacyRegistryDirectory;

/// One of the fixed original Profile stores served by the native adapters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OriginalProfileRegistry {
    /// The original Provider Registry owner.
    Provider,
    /// The original Model Registry owner.
    Model,
    /// The original Conversation Store owner.
    Conversation,
}

impl OriginalProfileRegistry {
    /// Return this adapter's validated, single-component pack directory.
    pub fn directory(self) -> LegacyRegistryDirectory {
        let component = match self {
            Self::Provider => "rumi_provider_registry_pack",
            Self::Model => "rumi_model_registry_pack",
            Self::Conversation => "rumi_conversation_store_pack",
        };
        LegacyRegistryDirectory::parse(component)
            .expect("fixed original Registry directory is one path component")
    }
}
