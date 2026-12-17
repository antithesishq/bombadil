use serde::{Deserialize, Serialize};

use crate::Empty;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum BytesValue {
    String(String),
    Base64(String),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Header {
    pub name: String,
    pub value: BytesValue,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum InterceptPhase {
    BeforeRequestSent,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum UrlPattern {
    Pattern { protocol: String },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddIntercept {
    pub phases: Vec<InterceptPhase>,
    pub contexts: Vec<String>,
    /// Without patterns, every request is intercepted.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub url_patterns: Vec<UrlPattern>,
}
command!(AddIntercept, "network.addIntercept", AddInterceptResult);

#[derive(Debug, Deserialize)]
pub struct AddInterceptResult {
    pub intercept: String,
}

#[derive(Debug, Serialize)]
pub struct RemoveIntercept {
    pub intercept: String,
}
command!(RemoveIntercept, "network.removeIntercept", Empty);

#[derive(Debug, Serialize)]
pub struct ContinueRequest {
    pub request: String,
}
command!(ContinueRequest, "network.continueRequest", Empty);

#[derive(Debug, Serialize)]
pub struct FailRequest {
    pub request: String,
}
command!(FailRequest, "network.failRequest", Empty);

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProvideResponse {
    pub request: String,
    pub status_code: u16,
    pub reason_phrase: String,
    pub headers: Vec<Header>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<BytesValue>,
}
command!(ProvideResponse, "network.provideResponse", Empty);

#[derive(Debug, Serialize)]
pub struct SetExtraHeaders {
    pub headers: Vec<Header>,
    pub contexts: Vec<String>,
}
command!(SetExtraHeaders, "network.setExtraHeaders", Empty);

#[derive(Debug, Deserialize)]
pub struct Cookie {
    pub name: String,
    pub value: BytesValue,
}

#[derive(Debug, Deserialize)]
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

#[derive(Debug, Deserialize)]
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
