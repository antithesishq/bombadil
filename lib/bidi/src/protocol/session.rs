use serde::Serialize;
use serde_json as json;

use crate::Empty;

#[derive(Debug, Serialize)]
pub struct New {
    pub capabilities: json::Value,
}
command!(New, "session.new", Empty);

#[derive(Debug, Default, Serialize)]
pub struct End {}
command!(End, "session.end", Empty);

#[derive(Debug, Serialize)]
pub struct Subscribe {
    pub events: Vec<&'static str>,
}
command!(Subscribe, "session.subscribe", Empty);
