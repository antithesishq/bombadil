//! Session creation over WebDriver's HTTP interface, for browsers whose
//! BiDi socket is only reachable through a driver, like chromedriver.

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use serde_json as json;
use url::Url;

const SESSION_NEW_TIMEOUT: Duration = Duration::from_secs(30);
const SESSION_DELETE_TIMEOUT: Duration = Duration::from_secs(5);
const ERROR_BODY_SNIPPET_MAX: usize = 256;

#[derive(Debug)]
pub struct Session {
    pub session_id: String,
    pub web_socket_url: String,
}

fn client(timeout: Duration) -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .connect_timeout(timeout)
        .timeout(timeout)
        .build()
        .context("failed to build WebDriver HTTP client")
}

fn response_value(
    response: reqwest::blocking::Response,
) -> Result<json::Value> {
    #[derive(serde::Deserialize)]
    struct Response {
        value: json::Value,
    }

    let status = response.status();
    let body = response.text().with_context(|| {
        format!("failed to read WebDriver response (HTTP {status})")
    })?;
    let body = body.trim();
    let snippet = &body[..body.floor_char_boundary(ERROR_BODY_SNIPPET_MAX)];
    let Response { value } = json::from_str(body).with_context(|| {
        format!("invalid WebDriver response (HTTP {status}): {snippet}")
    })?;
    if let Some(error) = value["error"].as_str() {
        let message = value["message"].as_str().unwrap_or_default();
        bail!("WebDriver returned {error} (HTTP {status}): {message}");
    }
    if !status.is_success() {
        bail!("WebDriver returned HTTP {status}: {snippet}");
    }
    Ok(value)
}

/// Create a session and return the address of its BiDi socket. The session is
/// already started, so `session.new` must not be sent on the socket.
#[hotpath::measure]
pub fn session_new(
    web_driver: &Url,
    mut capabilities_always_match: json::Map<String, json::Value>,
) -> Result<Session> {
    capabilities_always_match.insert("webSocketUrl".into(), true.into());
    let http_response = client(SESSION_NEW_TIMEOUT)?
        .post(endpoint(web_driver, &["session"])?)
        .json(&json::json!({
            "capabilities": {"alwaysMatch": capabilities_always_match}
        }))
        .send()
        .context("failed to create a WebDriver session")?;
    let value = response_value(http_response)?;
    let session_id = value["sessionId"]
        .as_str()
        .context("WebDriver session has no ID")?;
    let Some(web_socket_url) = value["capabilities"]["webSocketUrl"].as_str()
    else {
        let _ = session_delete(web_driver, session_id);
        bail!("the WebDriver session does not support WebDriver BiDi");
    };
    Ok(Session {
        web_socket_url: web_socket_url.to_string(),
        session_id: session_id.to_owned(),
    })
}

/// End a session, which closes its browser.
#[hotpath::measure]
pub fn session_delete(web_driver: &Url, session_id: &str) -> Result<()> {
    let response = client(SESSION_DELETE_TIMEOUT)?
        .delete(endpoint(web_driver, &["session", session_id])?)
        .send()
        .context("failed to delete the WebDriver session")?;
    if !response.status().is_success() {
        response_value(response)?;
    }
    Ok(())
}

fn endpoint(web_driver: &Url, segments: &[&str]) -> Result<Url> {
    let mut url = web_driver.clone();
    {
        let mut path = url.path_segments_mut().map_err(|()| {
            anyhow!("WebDriver URL cannot be a base: {web_driver}")
        })?;
        path.pop_if_empty();
        for segment in segments {
            path.push(segment);
        }
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    fn serve_once(status: &'static str, body: &'static str) -> Url {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        format!("http://{addr}").parse().unwrap()
    }

    #[test]
    fn endpoint_keeps_base_path_query_and_escapes_segments() {
        for base in ["http://h:1/wd/hub", "http://h:1/wd/hub/"] {
            let url = endpoint(&base.parse().unwrap(), &["session"]).unwrap();
            assert_eq!(url.as_str(), "http://h:1/wd/hub/session");
        }
        let url =
            endpoint(&"http://h:1".parse().unwrap(), &["session"]).unwrap();
        assert_eq!(url.as_str(), "http://h:1/session");

        let with_query = endpoint(
            &"http://h:1/wd/hub?token=abc".parse().unwrap(),
            &["session"],
        )
        .unwrap();
        assert_eq!(with_query.as_str(), "http://h:1/wd/hub/session?token=abc");

        let traversed = endpoint(
            &"http://h:1/wd/hub".parse().unwrap(),
            &["session", "../status?x=1"],
        )
        .unwrap();
        assert_eq!(
            traversed.as_str(),
            "http://h:1/wd/hub/session/..%2Fstatus%3Fx=1"
        );
    }

    #[test]
    fn session_delete_fails_on_non_2xx_status() {
        let ok_url = serve_once("200 OK", r#"{"value":null}"#);
        session_delete(&ok_url, "s1").unwrap();

        let err_url = serve_once(
            "500 Internal Server Error",
            r#"{"value":{"error":"unknown error","message":"boom"}}"#,
        );
        let error = session_delete(&err_url, "s1").unwrap_err().to_string();
        assert!(error.contains("500"), "{error}");
        assert!(error.contains("boom"), "{error}");
    }

    #[test]
    fn session_new_reports_status_and_body_on_non_json_error() {
        let err_url = serve_once("404 Not Found", "not found");
        let error = session_new(&err_url, json::Map::new())
            .unwrap_err()
            .to_string();
        assert!(error.contains("404"), "{error}");
        assert!(error.contains("not found"), "{error}");
    }
}
