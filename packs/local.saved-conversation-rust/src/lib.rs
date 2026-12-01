//! Reads and saved message transactions for the original saved conversation owner document.

/// A title-only proposal primitive; it does not acquire authority or publish state.
#[cfg(any(feature = "component", test))]
pub mod legacy_title_update;

#[cfg(any(feature = "component", test))]
mod legacy_confirmation;

#[cfg(any(feature = "component", test))]
mod legacy_append_context;

#[cfg(any(feature = "component", test))]
mod legacy_append_receipt;

#[cfg(any(feature = "component", test))]
mod legacy_message_append;

#[cfg(any(feature = "component", test))]
mod old_message_lifecycle;

#[cfg(any(feature = "component", test))]
mod legacy_read;

#[cfg(any(feature = "component", test))]
mod legacy_list_presentation;

#[cfg(any(feature = "component", test))]
mod legacy_record_presentation;

#[cfg(any(feature = "component", test))]
mod legacy_file_edit_receipt;

#[cfg(any(feature = "component", test))]
mod saved_model;

#[cfg(feature = "component")]
mod component;
