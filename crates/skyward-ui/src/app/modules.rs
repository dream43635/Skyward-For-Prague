//! The modules page: the kernel modules the recovery loads, and the root
//! modules Magisk, KernelSU and APatch keep in `/data/adb/modules`.

use super::*;

/// One module the page lists: what it is called, what it says of itself,
/// and whether it is on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModuleRow {
    pub name: String,
    /// The readable name from module.prop, when it gives one.
    pub display: String,
    /// Who makes the module, from module.prop, when it says.
    pub author: String,
    pub note: String,
    pub on: bool,
    /// The newest version the module's update JSON names, once fetched.
    pub latest: Option<String>,
    /// A Chinese description from module.prop or the update JSON, when one is there.
    pub desc: String,
}

/// What the modules page shows: the kernel modules loaded at start, and
/// the root modules found where the data partition is open.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModulesView {
    pub kernel: Vec<ModuleRow>,
    pub root: Vec<ModuleRow>,
    /// Why the root modules could not be read, where they could not.
    pub root_error: Option<String>,
}

impl App {
    /// The runtime read the modules again: keep what it found.
    pub fn set_modules(&mut self, view: Result<ModulesView, String>) {
        let view = Some(view);
        if self.state.modules != view {
            self.state.modules = view;
            self.refresh();
        }
    }
}
