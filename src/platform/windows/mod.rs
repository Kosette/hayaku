mod env;
mod links;
mod script;
mod shim;
mod shortcut;

use std::os::windows::ffi::OsStrExt;

pub use env::{EnvBatchImpl, broadcast_env_change};
pub use links::{create_dir_link, create_file_link, is_link, read_link_target, remove_link};
pub use script::{run_installer_file, run_lifecycle_scripts};
pub use shim::{create_shim, remove_shim};
pub use shortcut::{create_shortcut, remove_shortcut};

pub(super) fn ps_escape(s: &str) -> String {
    s.replace('\'', "''")
}

pub(super) fn to_wide_null(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}
