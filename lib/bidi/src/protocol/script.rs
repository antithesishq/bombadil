use serde::{Deserialize, Serialize};
use serde_json as json;

use crate::Empty;

/// Where a script runs: the default realm of a browsing context.
#[derive(Debug, Serialize)]
pub struct Target {
    pub context: String,
}

/// A value passed to a function in the browser.
#[derive(Debug, Serialize)]
#[serde(tag = "type", content = "value", rename_all = "camelCase")]
pub enum LocalValue {
    String(String),
}

/// A reference to a DOM node.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedReference {
    pub shared_id: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Evaluate {
    pub expression: String,
    pub target: Target,
    pub await_promise: bool,
    pub user_activation: bool,
}
command!(Evaluate, "script.evaluate", EvaluateResult);

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CallFunction {
    pub function_declaration: String,
    pub target: Target,
    pub arguments: Vec<LocalValue>,
    pub await_promise: bool,
    pub user_activation: bool,
}
command!(CallFunction, "script.callFunction", EvaluateResult);

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum EvaluateResult {
    /// The result is a remote value, see `remote_value::to_json`.
    Success { result: json::Value },
    #[serde(rename_all = "camelCase")]
    Exception { exception_details: ExceptionDetails },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExceptionDetails {
    pub text: String,
    pub stack_trace: StackTrace,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StackTrace {
    pub call_frames: Vec<StackFrame>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StackFrame {
    pub column_number: u32,
    pub function_name: String,
    pub line_number: u32,
    pub url: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddPreloadScript {
    /// A function expression that is called without arguments in every new
    /// document.
    pub function_declaration: String,
    pub contexts: Vec<String>,
}
command!(AddPreloadScript, "script.addPreloadScript", Empty);
