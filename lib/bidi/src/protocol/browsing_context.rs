use serde::{Deserialize, Serialize};

use crate::Empty;
use crate::protocol::script::SharedReference;

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CreateType {
    Tab,
    Window,
}

#[derive(Debug, Clone, Serialize)]
pub struct Create {
    pub r#type: CreateType,
}
command!(Create, "browsingContext.create", CreateResult);

#[derive(Debug, Clone, Deserialize)]
pub struct CreateResult {
    pub context: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Close {
    pub context: String,
}
command!(Close, "browsingContext.close", Empty);

#[derive(Debug, Clone, Serialize)]
pub struct Activate {
    pub context: String,
}
command!(Activate, "browsingContext.activate", Empty);

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GetTree {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
}
command!(GetTree, "browsingContext.getTree", GetTreeResult);

#[derive(Debug, Clone, Deserialize)]
pub struct GetTreeResult {
    pub contexts: Vec<Info>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Info {
    pub context: String,
    pub url: String,
    pub parent: Option<String>,
    pub original_opener: Option<String>,
}

/// How far a navigation gets before its command returns.
#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ReadinessState {
    None,
    Interactive,
    Complete,
}

#[derive(Debug, Clone, Serialize)]
pub struct Navigate {
    pub context: String,
    pub url: String,
    pub wait: ReadinessState,
}
command!(Navigate, "browsingContext.navigate", NavigateResult);

#[derive(Debug, Clone, Deserialize)]
pub struct NavigateResult {
    pub navigation: Option<String>,
    pub url: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Reload {
    pub context: String,
    pub wait: ReadinessState,
}
command!(Reload, "browsingContext.reload", NavigateResult);

#[derive(Debug, Clone, Serialize)]
pub struct TraverseHistory {
    pub context: String,
    pub delta: i32,
}
command!(TraverseHistory, "browsingContext.traverseHistory", Empty);

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Viewport {
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetViewport {
    pub context: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub viewport: Option<Viewport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_pixel_ratio: Option<f64>,
}
command!(SetViewport, "browsingContext.setViewport", Empty);

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ScreenshotOrigin {
    Viewport,
    Document,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImageFormat {
    /// A media type, like `image/jpeg`.
    pub r#type: &'static str,
    /// Between 0 and 1.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CaptureScreenshot {
    pub context: String,
    pub origin: ScreenshotOrigin,
    pub format: ImageFormat,
}
command!(
    CaptureScreenshot,
    "browsingContext.captureScreenshot",
    CaptureScreenshotResult
);

#[derive(Debug, Clone, Deserialize)]
pub struct CaptureScreenshotResult {
    /// Base64 encoded.
    pub data: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct HandleUserPrompt {
    pub context: String,
    pub accept: bool,
}
command!(HandleUserPrompt, "browsingContext.handleUserPrompt", Empty);

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Locator {
    Css { value: String },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocateNodes {
    pub context: String,
    pub locator: Locator,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_node_count: Option<u32>,
}
command!(
    LocateNodes,
    "browsingContext.locateNodes",
    LocateNodesResult
);

#[derive(Debug, Clone, Deserialize)]
pub struct LocateNodesResult {
    pub nodes: Vec<SharedReference>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct NavigationInfo {
    pub context: String,
    pub navigation: Option<String>,
    pub url: String,
}

event!(
    NavigationStarted,
    "browsingContext.navigationStarted",
    NavigationInfo
);
event!(
    NavigationCommitted,
    "browsingContext.navigationCommitted",
    NavigationInfo
);
event!(
    NavigationAborted,
    "browsingContext.navigationAborted",
    NavigationInfo
);
event!(
    NavigationFailed,
    "browsingContext.navigationFailed",
    NavigationInfo
);
event!(
    FragmentNavigated,
    "browsingContext.fragmentNavigated",
    NavigationInfo
);
event!(
    DomContentLoaded,
    "browsingContext.domContentLoaded",
    NavigationInfo
);
event!(Load, "browsingContext.load", NavigationInfo);
event!(
    DownloadWillBegin,
    "browsingContext.downloadWillBegin",
    NavigationInfo
);
event!(ContextCreated, "browsingContext.contextCreated", Info);
event!(ContextDestroyed, "browsingContext.contextDestroyed", Info);

#[derive(Debug, Clone, Deserialize)]
pub struct HistoryUpdatedParams {
    pub context: String,
    pub url: String,
}
event!(
    HistoryUpdated,
    "browsingContext.historyUpdated",
    HistoryUpdatedParams
);

#[derive(Debug, Clone, Deserialize)]
pub struct UserPromptOpenedParams {
    pub context: String,
    pub r#type: String,
    pub message: String,
}
event!(
    UserPromptOpened,
    "browsingContext.userPromptOpened",
    UserPromptOpenedParams
);
