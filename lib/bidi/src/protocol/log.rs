use serde::Deserialize;
use serde_json as json;

use crate::protocol::script::StackTrace;

#[derive(Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Deserialize)]
pub struct Source {
    pub context: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    /// `console` for console API calls, `javascript` for uncaught errors.
    pub r#type: String,
    pub level: Level,
    pub source: Source,
    pub text: Option<String>,
    /// Milliseconds since the epoch.
    pub timestamp: u64,
    pub stack_trace: Option<StackTrace>,
    /// Remote values, for console entries.
    #[serde(default)]
    pub args: Vec<json::Value>,
}
event!(EntryAdded, "log.entryAdded", Entry);
