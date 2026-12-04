//! BiDi can only replace a response before the request is sent, and has no
//! way to read a response that is on its way to the page. So requests for
//! scripts and documents are answered here: we fetch them ourselves, with
//! the headers the browser would have sent, and hand back the instrumented
//! body.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use bidi::protocol::{network, session};
use bidi::{Connection, Event};
use bombadil_browser::instrumentation::{
    self, BlockRegistry, InstrumentationConfig,
};
use url::Url;

const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Headers that no longer hold once the body has changed, or that belong to
/// the connection we fetched over.
const EXCLUDED_HEADERS: &[&str] = &[
    "content-length",
    "content-encoding",
    "transfer-encoding",
    "content-md5",
    "digest",
    "content-range",
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "upgrade",
    "etag",
];

/// How browsers say that a request, or the frame that made it, is no more.
const GONE: &[&str] = &[
    "Invalid InterceptionId",
    "Session with given id not found",
    "no such request",
    "no such frame",
];

/// The schemes we can fetch from.
const SCHEMES: &[&str] = &["http", "https", "file"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Script,
    Document,
}

struct Instrumenter {
    connection: Connection,
    config: InstrumentationConfig,
    blocks: BlockRegistry,
    origin: Url,
    client: reqwest::blocking::Client,
}

struct Fetched {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// Start answering the page's requests for scripts and documents with
/// instrumented ones.
#[hotpath::measure]
pub fn instrument_js_coverage(
    connection: &Connection,
    context: &str,
    config: InstrumentationConfig,
    blocks: BlockRegistry,
    origin: Url,
) -> Result<()> {
    let events = connection
        .events
        .methods([network::BeforeRequestSent::METHOD]);
    connection.send(session::Subscribe {
        events: vec![network::BeforeRequestSent::METHOD],
    })?;
    connection
        .send(network::AddIntercept {
            phases: vec![network::InterceptPhase::BeforeRequestSent],
            contexts: Some(vec![context.to_string()]),
            // Chromium never reports an intercepted WebSocket handshake, so
            // it would hang.
            url_patterns: SCHEMES
                .iter()
                .map(|scheme| network::UrlPattern::Pattern {
                    protocol: Some(scheme.to_string()),
                })
                .collect(),
        })
        .context("failed to intercept requests")?;

    let instrumenter = Arc::new(Instrumenter {
        connection: connection.clone(),
        config,
        blocks,
        origin,
        client: reqwest::blocking::Client::builder()
            // The browser follows redirects itself, so that the page sees
            // the final URL.
            .redirect(reqwest::redirect::Policy::none())
            .timeout(FETCH_TIMEOUT)
            .build()?,
    });
    thread::spawn(move || {
        for event in events {
            let request = match event.parse::<network::BeforeRequestSent>() {
                Ok(Some(network::BeforeRequestSent(request))) => request,
                Ok(None) => continue,
                Err(error) => {
                    log::error!("failed to decode request: {error:#}");
                    continue;
                }
            };
            log::trace!(
                "request {} ({:?}), blocked: {}",
                request.request.url,
                request.request.destination,
                request.is_blocked
            );
            if !request.is_blocked {
                continue;
            }
            let Some(kind) = instrumenter.kind(&request) else {
                instrumenter.resume(&request.request.request);
                continue;
            };
            // Fetching takes a while, and other requests must not wait.
            let instrumenter = instrumenter.clone();
            thread::spawn(move || {
                let request = request.request;
                match instrumenter.answer(kind, &request) {
                    Ok(true) => {}
                    Ok(false) => instrumenter.resume(&request.request),
                    Err(error) => {
                        let message = format!("{error:#}");
                        // The page moved on while we were fetching.
                        if GONE.iter().any(|gone| message.contains(gone)) {
                            log::debug!(
                                "request for {} is gone: {message}",
                                request.url
                            );
                            return;
                        }
                        log::warn!(
                            "failed to instrument {}: {message}",
                            request.url
                        );
                        instrumenter.resume(&request.request);
                    }
                }
            });
        }
    });
    Ok(())
}

impl Instrumenter {
    /// What to instrument the request as, if at all.
    fn kind(&self, request: &network::BeforeRequestSentParams) -> Option<Kind> {
        let data = &request.request;
        // A request's body is not available to us, so only requests without
        // one can be repeated.
        if data.method != "GET" {
            return None;
        }
        match data.destination.as_deref() {
            Some("script") if self.config.instrument_files => {
                Some(Kind::Script)
            }
            Some("document" | "iframe" | "frame")
                if self.config.instrument_inline =>
            {
                Some(Kind::Document)
            }
            // Not every browser names the destination of a navigation.
            Some("") | None
                if request.navigation.is_some()
                    && self.config.instrument_inline =>
            {
                Some(Kind::Document)
            }
            _ => None,
        }
    }

    /// Let the browser make the request itself.
    #[hotpath::measure]
    fn resume(&self, request: &str) {
        let resumed = self.connection.post(network::ContinueRequest {
            request: request.to_string(),
        });
        if let Err(error) = resumed {
            log::debug!("failed to continue request: {error:#}");
        }
    }

    /// `None` when the browser should make the request itself.
    #[hotpath::measure]
    fn fetch(
        &self,
        kind: Kind,
        request: &network::RequestData,
        url: &Url,
    ) -> Result<Option<Fetched>> {
        if url.scheme() == "file" {
            let path = url
                .to_file_path()
                .map_err(|()| anyhow!("not a file path: {url}"))?;
            // A file has no headers, and the browser would not guess the
            // type of a response we provide.
            let content_type = match kind {
                Kind::Script => "text/javascript",
                Kind::Document => {
                    let extension = path
                        .extension()
                        .and_then(|extension| extension.to_str());
                    if !matches!(extension, Some("html" | "htm")) {
                        return Ok(None);
                    }
                    "text/html"
                }
            };
            return Ok(Some(Fetched {
                status: 200,
                headers: vec![(
                    "content-type".to_string(),
                    content_type.to_string(),
                )],
                body: std::fs::read(path)?,
            }));
        }

        let mut fetch = self.client.get(url.clone());
        let mut cookie_sent = false;
        for header in &request.headers {
            let name = header.name.to_ascii_lowercase();
            // We do not decompress, so ask for the body as it is.
            if name == "accept-encoding" || name == "host" {
                continue;
            }
            cookie_sent |= name == "cookie";
            if let network::BytesValue::String(value) = &header.value {
                fetch = fetch.header(&header.name, value);
            }
        }
        if !cookie_sent && !request.cookies.is_empty() {
            let cookies: Vec<String> = request
                .cookies
                .iter()
                .filter_map(|cookie| match &cookie.value {
                    network::BytesValue::String(value) => {
                        Some(format!("{}={value}", cookie.name))
                    }
                    network::BytesValue::Base64(_) => None,
                })
                .collect();
            fetch = fetch.header("cookie", cookies.join("; "));
        }
        let response = fetch.header("accept-encoding", "identity").send()?;
        Ok(Some(Fetched {
            status: response.status().as_u16(),
            headers: response
                .headers()
                .iter()
                .filter_map(|(name, value)| {
                    Some((name.to_string(), value.to_str().ok()?.to_string()))
                })
                .collect(),
            body: response.bytes()?.to_vec(),
        }))
    }

    /// Whether the request was answered.
    #[hotpath::measure]
    fn answer(
        &self,
        kind: Kind,
        request: &network::RequestData,
    ) -> Result<bool> {
        let url = Url::parse(&request.url).context("URL does not parse")?;
        let Some(fetched) = self.fetch(kind, request, &url)? else {
            return Ok(false);
        };
        let header = |name: &str| {
            fetched
                .headers
                .iter()
                .find(|(header, _)| header.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };

        // Anything but a successful response in text is passed on as it is.
        let text = (fetched.status == 200)
            .then(|| std::str::from_utf8(&fetched.body).ok())
            .flatten();
        let instrumented = hotpath::measure_block!(
            "bombadil_bidi::instrumentation::transform",
            match (kind, text) {
                (_, None) => None,
                (Kind::Script, Some(text)) => {
                    let source_id = self.blocks.source_id(&url, &self.origin);
                    Some(instrumentation::js::instrument_source_code(
                        source_id,
                        text,
                        // We can't know if the script is a module or a regular
                        // script, so the parser decides.
                        oxc::span::SourceType::unambiguous(),
                    )?)
                }
                (Kind::Document, Some(text)) => {
                    let is_html = header("content-type").map_or_else(
                        || !text.trim_start().starts_with("<?xml"),
                        |content_type| content_type.starts_with("text/html"),
                    );
                    if is_html {
                        let source_id =
                            self.blocks.source_id(&url, &self.origin);
                        Some(instrumentation::html::instrument_inline_scripts(
                            source_id, text,
                        )?)
                    } else {
                        None
                    }
                }
            }
        );

        let mut headers: Vec<network::Header> = fetched
            .headers
            .iter()
            .filter(|(name, _)| {
                !EXCLUDED_HEADERS.contains(&name.to_ascii_lowercase().as_str())
            })
            .map(|(name, value)| network::Header {
                name: name.clone(),
                value: network::BytesValue::String(value.clone()),
            })
            .collect();
        let body = match instrumented {
            Some(instrumented) => {
                self.blocks.register(instrumented.blocks);
                // A hash of the original ETag, or of the body when there is
                // none, so the browser revalidates when content changes.
                let content =
                    header("etag").map_or(&fetched.body[..], str::as_bytes);
                headers.push(network::Header {
                    name: "etag".to_string(),
                    value: network::BytesValue::String(
                        stdx::hash::fnv1a64(content.iter().copied())
                            .to_string(),
                    ),
                });
                instrumented.text.into_bytes()
            }
            None => fetched.body,
        };

        self.connection
            .send(network::ProvideResponse {
                request: request.request.clone(),
                status_code: fetched.status,
                reason_phrase: reqwest::StatusCode::from_u16(fetched.status)
                    .ok()
                    .and_then(|status| status.canonical_reason())
                    .unwrap_or("OK")
                    .to_string(),
                headers,
                body: network::BytesValue::Base64(BASE64_STANDARD.encode(body)),
            })
            .context("failed to provide the response")?;
        log::debug!("instrumented {url}");
        Ok(true)
    }
}
