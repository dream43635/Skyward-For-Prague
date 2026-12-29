//! Third-party AERA Host API 2 plugins for the K90 Max recovery.
//!
//! Packages are read from `/sdcard/Skyward/plugin`. Unsigned packages are
//! allowed here by design; every worker runs as recovery root, so only install
//! plugins you trust. This host implements the declarative UI subset used by
//! AERA-Recovery: buttons, sections, metrics, progress rows and back actions.

pub mod model;
mod package;
mod protocol;
mod host;

pub use host::{Session, Ui, plugin_dir, scan, launch, stop, pump, send_action, send_back, status, current_page};
pub use model::{AeraButton, AeraButtonStyle, AeraIcon, AeraPage, AeraRow, AeraTone};
pub use package::{Kind, Package, Plugin};
