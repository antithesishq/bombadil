use serde::Serialize;

use crate::Empty;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SetDownloadBehavior {
    pub download_behavior: Option<DownloadBehavior>,
}
command!(SetDownloadBehavior, "browser.setDownloadBehavior", Empty);

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum DownloadBehavior {
    #[serde(rename_all = "camelCase")]
    Allowed { destination_folder: String },
}
