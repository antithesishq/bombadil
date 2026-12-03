use serde::Serialize;

use crate::Empty;
use crate::protocol::script::SharedReference;

#[derive(Debug, Clone, Serialize)]
pub struct PerformActions {
    pub context: String,
    pub actions: Vec<SourceActions>,
}
command!(PerformActions, "input.performActions", Empty);

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SourceActions {
    Pointer {
        id: &'static str,
        actions: Vec<PointerAction>,
    },
    Key {
        id: &'static str,
        actions: Vec<KeyAction>,
    },
    Wheel {
        id: &'static str,
        actions: Vec<WheelAction>,
    },
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PointerAction {
    Pause { duration: u64 },
    PointerDown { button: u8 },
    PointerUp { button: u8 },
    PointerMove { x: f64, y: f64 },
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum KeyAction {
    KeyDown { value: String },
    KeyUp { value: String },
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum WheelAction {
    #[serde(rename_all = "camelCase")]
    Scroll {
        x: i64,
        y: i64,
        delta_x: i64,
        delta_y: i64,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct ReleaseActions {
    pub context: String,
}
command!(ReleaseActions, "input.releaseActions", Empty);

#[derive(Debug, Clone, Serialize)]
pub struct SetFiles {
    pub context: String,
    pub element: SharedReference,
    pub files: Vec<String>,
}
command!(SetFiles, "input.setFiles", Empty);
