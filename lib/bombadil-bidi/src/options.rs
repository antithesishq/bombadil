use std::path::PathBuf;

use bombadil_browser::cookie::BrowserCookie;
use bombadil_browser::header::HeaderValue;
use bombadil_browser::instrumentation::InstrumentationConfig;

#[derive(Debug, Clone)]
pub struct BidiOptions {
    pub width: u16,
    pub height: u16,
    /// Whether to open a new tab and navigate it to the origin.
    pub create_target: bool,
    pub downloads_directory: PathBuf,
    pub grant_permissions: Vec<String>,
    pub extra_headers: Vec<(String, HeaderValue)>,
    pub cookies: Vec<BrowserCookie>,
    pub instrumentation: InstrumentationConfig,
    /// Whether to capture a screenshot of every state.
    pub screenshots: bool,
}
