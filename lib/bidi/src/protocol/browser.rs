use serde::Serialize;

use crate::Empty;

#[derive(Debug, Clone, Default, Serialize)]
pub struct Close {}
command!(Close, "browser.close", Empty);

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetDownloadBehavior {
    pub download_behavior: Option<DownloadBehavior>,
}
command!(SetDownloadBehavior, "browser.setDownloadBehavior", Empty);

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum DownloadBehavior {
    #[serde(rename_all = "camelCase")]
    Allowed {
        destination_folder: String,
    },
    Denied,
}
