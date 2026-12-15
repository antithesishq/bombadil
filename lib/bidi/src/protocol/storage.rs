use serde::Serialize;

use crate::Empty;
use crate::protocol::network::BytesValue;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialCookie {
    pub name: String,
    pub value: BytesValue,
    pub domain: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub http_only: bool,
    pub secure: bool,
}

#[derive(Debug, Serialize)]
pub struct SetCookie {
    pub cookie: PartialCookie,
}
command!(SetCookie, "storage.setCookie", Empty);
