use serde::{Deserialize, Serialize};
use serde_json as json;

use crate::Empty;

#[derive(Debug, Clone, Serialize)]
pub struct New {
    pub capabilities: json::Value,
}
command!(New, "session.new", NewResult);

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NewResult {
    pub session_id: String,
    pub capabilities: json::Value,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct End {}
command!(End, "session.end", Empty);

#[derive(Debug, Clone, Serialize)]
pub struct Subscribe {
    pub events: Vec<&'static str>,
}
command!(Subscribe, "session.subscribe", Empty);
