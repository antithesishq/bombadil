//! Session creation over WebDriver's HTTP interface, for browsers whose
//! BiDi socket is only reachable through a driver, like chromedriver.

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json as json;
use url::Url;

#[derive(Debug, Clone)]
pub struct Session {
    pub session_id: String,
    pub web_socket_url: String,
}

/// Create a session and return the address of its BiDi socket. The session is
/// already started, so `session.new` must not be sent on the socket.
#[hotpath::measure]
pub fn session_new(
    web_driver: &Url,
    mut capabilities_always_match: json::Map<String, json::Value>,
) -> Result<Session> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Value {
        session_id: Option<String>,
        capabilities: Option<json::Value>,
        error: Option<String>,
        message: Option<String>,
    }
    #[derive(Deserialize)]
    struct Response {
        value: Value,
    }

    capabilities_always_match.insert("webSocketUrl".into(), true.into());
    let client = reqwest::blocking::Client::new();
    let response: Response = client
        .post(endpoint(web_driver, "session")?)
        .json(&json::json!({
            "capabilities": {"alwaysMatch": capabilities_always_match}
        }))
        .send()
        .context("failed to create a WebDriver session")?
        .json()
        .context("failed to decode the WebDriver session response")?;

    if let Some(error) = response.value.error {
        bail!(
            "WebDriver session not created: {error}: {}",
            response.value.message.unwrap_or_default()
        );
    }
    let session_id = response
        .value
        .session_id
        .ok_or_else(|| anyhow!("WebDriver session has no ID"))?;
    let web_socket_url = response
        .value
        .capabilities
        .as_ref()
        .and_then(|capabilities| capabilities["webSocketUrl"].as_str());
    let Some(web_socket_url) = web_socket_url else {
        let _ = session_delete(web_driver, &session_id);
        bail!("the WebDriver session does not support WebDriver BiDi");
    };
    Ok(Session {
        web_socket_url: web_socket_url.to_string(),
        session_id,
    })
}

/// End a session, which closes its browser.
#[hotpath::measure]
pub fn session_delete(web_driver: &Url, session_id: &str) -> Result<()> {
    reqwest::blocking::Client::new()
        .delete(endpoint(web_driver, &format!("session/{session_id}"))?)
        .send()
        .context("failed to delete the WebDriver session")?;
    Ok(())
}

// `Url::join` replaces the last path segment unless the base ends in a slash.
fn endpoint(web_driver: &Url, path: &str) -> Result<Url> {
    let mut base = web_driver.clone();
    if !base.path().ends_with('/') {
        base.set_path(&format!("{}/", base.path()));
    }
    Ok(base.join(path)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_keeps_the_base_path() {
        for base in ["http://h:1/wd/hub", "http://h:1/wd/hub/"] {
            let url = endpoint(&base.parse().unwrap(), "session").unwrap();
            assert_eq!(url.as_str(), "http://h:1/wd/hub/session");
        }
        let url = endpoint(&"http://h:1".parse().unwrap(), "session").unwrap();
        assert_eq!(url.as_str(), "http://h:1/session");
    }
}
