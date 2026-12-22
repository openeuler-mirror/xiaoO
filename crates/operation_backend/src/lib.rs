mod backends;
mod builder;
pub mod process_group;

pub use backends::client::{
    ClientBackend, ClientCommand, ClientOperationCapabilities, ClientOperations,
};
pub use backends::local::{
    is_filesystem_root, local_backend, local_backend_provider, local_backend_with_isolation,
    normalize_absolute_host_path, normalize_for_write, write_grant_root, LocalBackendProvider,
    LocalOperationBackend,
};
pub use builder::OperationBackendBuilderImpl;

/// Build a minimal local backend for the LSP subsystem.
///
/// Uses the process home directory as workspace root. Suitable for
/// daemon-level singletons that need file / exec operations independently
/// of any per-session backend.
pub use backends::local::lsp_backend::local_lsp_backend;

#[cfg(test)]
#[path = "../../../tests/unit/operation_backend/test_support.rs"]
pub(crate) mod test_support;
