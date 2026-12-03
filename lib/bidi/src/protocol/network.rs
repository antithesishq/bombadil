use serde::{Deserialize, Serialize};

use crate::Empty;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum BytesValue {
    String(String),
    Base64(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    pub name: String,
    pub value: BytesValue,
}

#[derive(Debug, Clone, Copy, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum InterceptPhase {
    BeforeRequestSent,
    ResponseStarted,
    AuthRequired,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum UrlPattern {
    /// Matches the URLs that have the given parts.
    Pattern { protocol: Option<String> },
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddIntercept {
    pub phases: Vec<InterceptPhase>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contexts: Option<Vec<String>>,
    /// Without patterns, every request is intercepted.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub url_patterns: Vec<UrlPattern>,
}
command!(AddIntercept, "network.addIntercept", AddInterceptResult);

#[derive(Debug, Clone, Deserialize)]
pub struct AddInterceptResult {
    pub intercept: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoveIntercept {
    pub intercept: String,
}
command!(RemoveIntercept, "network.removeIntercept", Empty);

#[derive(Debug, Clone, Serialize)]
pub struct ContinueRequest {
    pub request: String,
}
command!(ContinueRequest, "network.continueRequest", Empty);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvideResponse {
    pub request: String,
    pub status_code: u16,
    pub reason_phrase: String,
    pub headers: Vec<Header>,
    pub body: BytesValue,
}
command!(ProvideResponse, "network.provideResponse", Empty);

#[derive(Debug, Clone, Serialize)]
pub struct SetExtraHeaders {
    pub headers: Vec<Header>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contexts: Option<Vec<String>>,
}
command!(SetExtraHeaders, "network.setExtraHeaders", Empty);

#[derive(Debug, Clone, Deserialize)]
pub struct Cookie {
    pub name: String,
    pub value: BytesValue,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RequestData {
    /// The request's ID.
    pub request: String,
    pub url: String,
    pub method: String,
    pub headers: Vec<Header>,
    pub cookies: Vec<Cookie>,
    /// What the request is for, e.g. `script` or `document`.
    pub destination: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BeforeRequestSentParams {
    pub context: Option<String>,
    pub is_blocked: bool,
    pub navigation: Option<String>,
    pub request: RequestData,
}
event!(
    BeforeRequestSent,
    "network.beforeRequestSent",
    BeforeRequestSentParams
);
