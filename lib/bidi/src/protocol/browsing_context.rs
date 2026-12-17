use serde::{Deserialize, Serialize};

use crate::Empty;
use crate::protocol::script::SharedReference;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum CreateType {
    Tab,
}

#[derive(Debug, Serialize)]
pub struct Create {
    pub r#type: CreateType,
}
command!(Create, "browsingContext.create", CreateResult);

#[derive(Debug, Deserialize)]
pub struct CreateResult {
    pub context: String,
}

#[derive(Debug, Serialize)]
pub struct Close {
    pub context: String,
}
command!(Close, "browsingContext.close", Empty);

#[derive(Debug, Serialize)]
pub struct Activate {
    pub context: String,
}
command!(Activate, "browsingContext.activate", Empty);

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GetTree {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_depth: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
}
command!(GetTree, "browsingContext.getTree", GetTreeResult);

#[derive(Debug, Deserialize)]
pub struct GetTreeResult {
    pub contexts: Vec<Info>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Info {
    pub context: String,
    pub url: String,
    pub parent: Option<String>,
    pub original_opener: Option<String>,
    #[serde(default)]
    pub children: Option<Vec<Info>>,
}

/// How far a navigation gets before its command returns.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ReadinessState {
    None,
    Complete,
}

#[derive(Debug, Serialize)]
pub struct Navigate {
    pub context: String,
    pub url: String,
    pub wait: ReadinessState,
}
command!(Navigate, "browsingContext.navigate", NavigateResult);

#[derive(Debug, Deserialize)]
pub struct NavigateResult {
    pub navigation: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Reload {
    pub context: String,
    pub wait: ReadinessState,
}
command!(Reload, "browsingContext.reload", NavigateResult);

#[derive(Debug, Serialize)]
pub struct TraverseHistory {
    pub context: String,
    pub delta: i32,
}
command!(TraverseHistory, "browsingContext.traverseHistory", Empty);

#[derive(Debug, Serialize)]
pub struct Viewport {
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetViewport {
    pub context: String,
    pub viewport: Viewport,
    pub device_pixel_ratio: f64,
}
command!(SetViewport, "browsingContext.setViewport", Empty);

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ScreenshotOrigin {
    Viewport,
}

#[derive(Debug, Serialize)]
pub struct ImageFormat {
    /// A media type, like `image/jpeg`.
    pub r#type: &'static str,
    /// Between 0 and 1.
    pub quality: f64,
}

#[derive(Debug, Serialize)]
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

#[derive(Debug, Deserialize)]
pub struct CaptureScreenshotResult {
    /// Base64 encoded.
    pub data: String,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Locator {
    Css { value: String },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocateNodes {
    pub context: String,
    pub locator: Locator,
    pub max_node_count: u32,
}
command!(
    LocateNodes,
    "browsingContext.locateNodes",
    LocateNodesResult
);

#[derive(Debug, Deserialize)]
pub struct LocateNodesResult {
    pub nodes: Vec<SharedReference>,
}

#[derive(Debug, Deserialize)]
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

#[derive(Debug, Deserialize)]
pub struct HistoryUpdatedParams {
    pub context: String,
    pub url: String,
}
event!(
    HistoryUpdated,
    "browsingContext.historyUpdated",
    HistoryUpdatedParams
);
