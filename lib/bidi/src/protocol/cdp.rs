//! Chromium's passage to the Chrome DevTools Protocol. It is not part of the
//! specification, and other browsers answer `unknown command`.

use serde::{Deserialize, Serialize};
use serde_json as json;

#[derive(Debug, Serialize)]
pub struct GetSession {
    pub context: String,
}

#[derive(Debug, Deserialize)]
pub struct GetSessionResult {
    pub session: Option<String>,
}
command!(GetSession, "goog:cdp.getSession", GetSessionResult);

#[derive(Debug, Serialize)]
pub struct SendCommand {
    pub method: &'static str,
    pub params: json::Value,
    pub session: String,
}

#[derive(Debug, Deserialize)]
pub struct SendCommandResult {
    pub result: json::Value,
}
command!(SendCommand, "goog:cdp.sendCommand", SendCommandResult);
