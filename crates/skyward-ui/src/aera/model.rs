use crate::line::Line;

pub const AERA_MAX_INPUT_CHARS: usize = 255;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AeraLayout {
    #[default]
    List,
    Grid,
    ReadableList,
    ReadableGrid,
}

impl AeraLayout {
    pub fn grid(self) -> bool { matches!(self, Self::Grid | Self::ReadableGrid) }
    pub fn readable(self) -> bool { matches!(self, Self::ReadableList | Self::ReadableGrid) }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AeraTone {
    #[default]
    Normal,
    Good,
    Warning,
    Critical,
    Accent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AeraButtonStyle {
    #[default]
    Normal,
    Primary,
    Destructive,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AeraIcon {
    #[default]
    Default,
    Home,
    Back,
    Download,
    Folder,
    Refresh,
    Info,
    Network,
    Storage,
    Image,
    Settings,
    Stop,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AeraButton {
    pub id: u32,
    pub title: String,
    pub detail: String,
    pub style: AeraButtonStyle,
    pub disabled: bool,
    pub icon: AeraIcon,
    pub tile: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AeraInputFlags {
    pub password: bool,
    pub number: bool,
    pub multiline: bool,
    pub disabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AeraRow {
    Section(String),
    Metric {
        id: u32,
        title: String,
        value: String,
        tone: AeraTone,
    },
    Progress {
        id: u32,
        title: String,
        detail: String,
        /// `0..=10000`, mapped to `0.0..=1.0`.
        progress: u32,
        tone: AeraTone,
    },
    TextInput {
        id: u32,
        title: String,
        value: String,
        placeholder: String,
        flags: AeraInputFlags,
        max_chars: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AeraOperationPrompt {
    pub request_id: u32,
    pub title: String,
    pub prompt: String,
    pub destructive: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AeraActivity {
    pub plugin_id: String,
    pub plugin_name: String,
    pub id: u32,
    pub title: String,
    pub detail: String,
    /// `None` for indeterminate, `Some(0..=10000)` for determinate progress.
    pub progress: Option<u32>,
    pub active: bool,
    pub cancellable: bool,
    pub cancelling: bool,
    pub failed: bool,
    pub result_file: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AeraTextEditor {
    pub field_id: u32,
    pub title: String,
    pub placeholder: String,
    pub flags: AeraInputFlags,
    pub max_chars: u32,
    pub line: Line,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AeraFilePickerEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AeraFilePicker {
    pub request_id: u32,
    pub folders: bool,
    pub directory: String,
    pub extensions: Vec<String>,
    pub entries: Result<Vec<AeraFilePickerEntry>, String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AeraPage {
    pub plugin_id: String,
    pub title: String,
    pub body: String,
    pub status: String,
    pub layout: AeraLayout,
    pub buttons: Vec<AeraButton>,
    pub rows: Vec<AeraRow>,
    pub back_action: Option<u32>,
    pub background: bool,
    pub activity: Option<AeraActivity>,
    pub pending_operation: Option<AeraOperationPrompt>,
    pub text_editor: Option<AeraTextEditor>,
    pub file_picker: Option<AeraFilePicker>,
}

impl AeraPage {
    pub fn has_modal(&self) -> bool {
        self.pending_operation.is_some()
            || self.text_editor.is_some()
            || self.file_picker.is_some()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AeraAction {
    Button(u32),
    OpenTextInput(u32),
    SubmitTextInput,
    CancelTextInput,
    ClearTextInput,
    ApproveOperation(u32),
    DenyOperation(u32),
    PickNavigate(usize),
    PickUp,
    PickUseFolder,
    PickCancel,
    CancelActivity,
    StopBackground,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AeraEffect {
    Button(u32),
    TextInputSubmit { field_id: u32, value: String },
    TextInputCancel { field_id: u32 },
    OperationDecision { request_id: u32, approved: bool },
    FilePickerBrowse { directory: String },
    FilePickerSelect { request_id: u32, path: String },
    FilePickerCancel { request_id: u32 },
    CancelActivity,
    StopBackground,
}

pub fn valid_aera_input(text: &str, flags: AeraInputFlags, max_chars: u32) -> bool {
    let limit = (max_chars as usize).clamp(1, AERA_MAX_INPUT_CHARS);
    if text.len() > 1023 || text.chars().count() > limit {
        return false;
    }
    for ch in text.chars() {
        if ch == '\0' || ch == '\x7f' {
            return false;
        }
        if (ch as u32) < 0x20 && !(ch == '\n' && flags.multiline) {
            return false;
        }
        if flags.number && !matches!(ch, '0'..='9' | '.' | '-') {
            return false;
        }
    }
    true
}

