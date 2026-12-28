//! The apps page: third-party packages installed in the data partition,
//! the system packages that have an updated copy there, and uninstalling
//! a third-party package together with its data.

use super::*;

/// One installed package that has its code under `/data/app`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppRow {
    pub package: String,
    /// The readable name when one is known, otherwise the package name.
    pub label: String,
    /// The bytes its installation directory takes.
    pub size: u64,
    /// Preinstalled packages are shown only and cannot be removed here.
    pub system: bool,
}

/// What the apps page shows, as the runtime read it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AppsView {
    pub apps: Vec<AppRow>,
}

impl App {
    /// The runtime read the applications again: keep what it found. A
    /// package that has gone clears the pending uninstall question.
    pub fn set_apps(&mut self, view: Result<AppsView, String>) {
        if let Ok(found) = &view {
            if let Some(asking) = &self.state.asking_app {
                if !found.apps.iter().any(|a| &a.package == asking) {
                    self.state.asking_app = None;
                    self.state.confirm = 0.0;
                }
            }
        }
        let view = Some(view);
        if self.state.apps != view {
            self.state.apps = view;
            self.refresh();
        }
    }

    /// The row the page asks to uninstall, if it is still listed.
    pub fn uninstall_row(&self) -> Option<&AppRow> {
        let view = self.state.apps.as_ref()?.as_ref().ok()?;
        let package = self.state.asking_app.as_deref()?;
        view.apps.iter().find(|a| a.package == package && !a.system)
    }
}
