//! BiDi can only replace a response before the request is sent, and has no
//! way to read a response that is on its way to the page. So requests for
//! scripts and documents are answered here: we fetch them ourselves, with
//! the headers the browser would have sent, and hand back the instrumented
//! body.

use crate::browser::InnerEvent;
use reqwest::header::{HeaderMap, HeaderValue};
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use bidi::protocol::{network, session};
use bidi::{Connection, Event};
use bombadil_browser::browser::instrumentation::Interception;
use bombadil_browser::browser_options::BrowserOptions;
use bombadil_browser::instrumentation::source_map::{
    self, Location, SourceMap,
};
use bombadil_browser::instrumentation::{
    self, BlockRegistry, InstrumentationConfig,
};
use bombadil_browser::match_pattern::MatchPattern;
use url::Url;

const FETCH_TIMEOUT: Duration = Duration::from_secs(30);

const MAX_BODY: u64 = 16 * 1024 * 1024;

fn read_bounded(reader: impl Read) -> std::io::Result<Option<Vec<u8>>> {
    let mut body = Vec::new();
    reader.take(MAX_BODY + 1).read_to_end(&mut body)?;
    Ok((body.len() as u64 <= MAX_BODY).then_some(body))
}

fn decode(value: &network::BytesValue) -> Result<Vec<u8>> {
    Ok(match value {
        network::BytesValue::String(text) => text.as_bytes().to_vec(),
        network::BytesValue::Base64(text) => BASE64_STANDARD.decode(text)?,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Script,
    Document,
}

struct Instrumenter {
    connection: Connection,
    context: String,
    allow_urls: Vec<MatchPattern>,
    config: InstrumentationConfig,
    blocks: BlockRegistry,
    origin: Url,
    client: reqwest::blocking::Client,
}

struct Fetched {
    status: u16,
    headers: HeaderMap,
    body: Vec<u8>,
}

/// Start answering the page's requests for scripts and documents with
/// instrumented ones.
#[hotpath::measure]
pub(crate) fn instrument_js_coverage(
    connection: &Connection,
    context: &str,
    options: &BrowserOptions,
    blocks: BlockRegistry,
    origin: Url,
    events_tx: crossbeam_channel::Sender<InnerEvent>,
    terminated: Arc<AtomicBool>,
) -> Result<String> {
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(FETCH_TIMEOUT)
        .build()?;
    let events = connection
        .events
        .methods([network::BeforeRequestSent::METHOD]);
    connection.send(session::Subscribe {
        events: vec![network::BeforeRequestSent::METHOD],
    })?;
    let schemes: &[&str] = if origin.scheme() == "file" {
        &["http", "https", "file"]
    } else {
        &["http", "https"]
    };
    let intercept = connection
        .send(network::AddIntercept {
            phases: vec![network::InterceptPhase::BeforeRequestSent],
            contexts: vec![context.to_string()],
            // Chromium never reports an intercepted WebSocket handshake, so
            // it would hang.
            url_patterns: schemes
                .iter()
                .map(|scheme| network::UrlPattern::Pattern {
                    protocol: scheme.to_string(),
                })
                .collect(),
        })
        .context("failed to intercept requests")?
        .intercept;

    let instrumenter = Arc::new(Instrumenter {
        connection: connection.clone(),
        context: context.to_owned(),
        allow_urls: options.allow_urls.clone(),
        config: options.instrumentation.clone(),
        blocks,
        origin,
        client,
    });
    for _ in 0..4 {
        let events = events.clone();
        let instrumenter = instrumenter.clone();
        let stopped = terminated.clone();
        let events_tx = events_tx.clone();
        let intercept = intercept.clone();
        thread::spawn(move || {
            let result = std::panic::catch_unwind(
                std::panic::AssertUnwindSafe(|| -> Result<()> {
                    for event in events {
                        if stopped.load(Ordering::Relaxed) {
                            return Ok(());
                        }
                        let Some(network::BeforeRequestSent(request)) =
                            event.parse()?
                        else {
                            continue;
                        };
                        if request.is_blocked {
                            instrumenter.handle(request)?;
                        }
                    }
                    Ok(())
                }),
            );
            if !stopped.load(Ordering::SeqCst) {
                let message = match result {
                    Ok(Err(error)) => Some(format!("{error:#}")),
                    Ok(Ok(())) => instrumenter
                        .connection
                        .events
                        .close_error()
                        .map(|error| format!("connection closed: {error}")),
                    Err(_) => Some("worker panicked".into()),
                };
                if let Some(message) = message {
                    let _ = instrumenter
                        .connection
                        .post(network::RemoveIntercept { intercept });
                    let _ = events_tx.send(InnerEvent::Fatal(format!(
                        "interception stopped: {message}"
                    )));
                }
            }
        });
    }
    Ok(intercept)
}

impl Instrumenter {
    fn handle(&self, event: network::BeforeRequestSentParams) -> Result<()> {
        let url = Url::parse(&event.request.url)?;
        let main = event.navigation.is_some()
            && event.context.as_ref() == Some(&self.context);
        let request = &event.request.request;
        let fail = || {
            self.connection
                .send(network::FailRequest {
                    request: request.clone(),
                })
                .map(|_| ())
        };
        let result = match Interception::of(&self.allow_urls, &url, main) {
            Interception::Block => fail(),
            Interception::PassThrough => self.resume(request),
            Interception::Instrument => {
                let Some(kind) = self.kind(&event) else {
                    return self.resume(request);
                };
                match self.fetch(kind, &event.request, &url) {
                    Ok(Some(fetched)) => {
                        self.answer(request, kind, &url, fetched)
                    }
                    Ok(None) => self.resume(request),
                    Err(error) if url.scheme() == "file" => {
                        log::warn!("failed to read {url}: {error:#}");
                        self.resume(request)
                    }
                    Err(error)
                        if error.is::<reqwest::Error>()
                            || error.is::<std::io::Error>() =>
                    {
                        log::warn!("failed to fetch {url}: {error:#}");
                        fail()
                    }
                    Err(error) => {
                        let _ = fail();
                        return Err(error);
                    }
                }
            }
        };
        if let Err(error) = &result
            && error.downcast_ref::<bidi::CommandError>().is_some_and(|e| {
                matches!(e.error.as_str(), "no such request" | "no such frame")
            })
        {
            return Ok(());
        }
        result
    }

    /// What to instrument the request as, if at all.
    fn kind(&self, request: &network::BeforeRequestSentParams) -> Option<Kind> {
        let data = &request.request;
        // BiDi does not expose the request body.
        if data.method != "GET"
            || data.headers.iter().any(|h| {
                ["range", "if-range", "if-match", "if-unmodified-since"]
                    .iter()
                    .any(|name| h.name.eq_ignore_ascii_case(name))
            })
        {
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
    fn resume(&self, request: &str) -> Result<()> {
        self.connection.post(network::ContinueRequest {
            request: request.to_string(),
        })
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
                    if !extension.is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("html")
                            || ext.eq_ignore_ascii_case("htm")
                    }) {
                        return Ok(None);
                    }
                    "text/html"
                }
            };
            let mut headers = HeaderMap::new();
            headers
                .insert("content-type", HeaderValue::from_static(content_type));
            return Self::read_body(200, headers, std::fs::File::open(path)?);
        }

        let mut fetch = self.client.get(url.clone());
        let mut cookie_sent = false;
        for header in &request.headers {
            let name = &header.name;
            if [
                "accept-encoding",
                "host",
                "if-none-match",
                "if-modified-since",
            ]
            .iter()
            .any(|key| name.eq_ignore_ascii_case(key))
                || instrumentation::is_excluded_response_header(name, false)
            {
                continue;
            }
            cookie_sent |= name.eq_ignore_ascii_case("cookie");
            fetch = fetch.header(name, decode(&header.value)?);
        }
        if !cookie_sent && !request.cookies.is_empty() {
            let mut cookies = vec![];
            for cookie in &request.cookies {
                if !cookies.is_empty() {
                    cookies.extend_from_slice(b"; ");
                }
                cookies.extend_from_slice(cookie.name.as_bytes());
                cookies.push(b'=');
                cookies.extend(decode(&cookie.value)?);
            }
            fetch = fetch.header("cookie", cookies);
        }
        let mut response =
            fetch.header("accept-encoding", "identity").send()?;
        let status = response.status().as_u16();
        let too_large =
            response.content_length().is_some_and(|len| len > MAX_BODY);
        let headers = std::mem::take(response.headers_mut());
        if headers
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| {
                s.split(';')
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .eq_ignore_ascii_case("text/event-stream")
            })
        {
            anyhow::bail!("BiDi cannot buffer the event stream from {url}.");
        }
        // Continuing the intercepted request here would send the GET twice.
        let fetched = if too_large {
            None
        } else {
            Self::read_body(status, headers, response)?
        };
        let fetched = fetched.with_context(|| format!(
            "The response from {url} exceeds the BiDi interception limit of {MAX_BODY} bytes."
        ))?;
        Ok(Some(fetched))
    }

    fn read_body(
        status: u16,
        mut headers: HeaderMap,
        reader: impl Read,
    ) -> Result<Option<Fetched>> {
        let Some(mut body) = read_bounded(reader)? else {
            return Ok(None);
        };
        let mut encodings = headers.get_all("content-encoding").iter();
        if status == 200
            && !is_attachment(&headers)
            && let (Some(value), None) = (encodings.next(), encodings.next())
        {
            let encoding = value.as_bytes();
            let input = body.as_slice();
            let decoded = if encoding.eq_ignore_ascii_case(b"gzip") {
                read_bounded(flate2::read::MultiGzDecoder::new(input))
            } else if encoding.eq_ignore_ascii_case(b"br") {
                read_bounded(brotli_decompressor::Decompressor::new(
                    input, 4096,
                ))
            } else if encoding.eq_ignore_ascii_case(b"deflate") {
                read_bounded(flate2::read::ZlibDecoder::new(input))
            } else {
                if encoding.eq_ignore_ascii_case(b"identity") {
                    headers.remove("content-encoding");
                }
                Ok(None)
            };
            if let Ok(Some(decoded)) = decoded {
                body = decoded;
                for name in instrumentation::BODY_DEPENDENT_HEADERS {
                    headers.remove(*name);
                }
            }
        }
        Ok(Some(Fetched {
            status,
            headers,
            body,
        }))
    }

    fn source_map(&self, url: &Url, text: &str) -> Result<Option<SourceMap>> {
        let Some(path) = source_map::source_mapping_url(text) else {
            return Ok(None);
        };
        let json = match source_map::locate(url, path)? {
            Location::Inline(json) => json,
            Location::Remote(map) => {
                if !matches!(map.scheme(), "http" | "https")
                    || Interception::of(&self.allow_urls, &map, false)
                        != Interception::Instrument
                {
                    return Ok(None);
                }
                let response =
                    self.client.get(map).send()?.error_for_status()?;
                String::from_utf8(
                    read_bounded(response)?.context("source map too large")?,
                )?
            }
        };
        Ok(Some(SourceMap::parse(&json)?))
    }

    #[hotpath::measure]
    fn answer(
        &self,
        request: &str,
        kind: Kind,
        url: &Url,
        fetched: Fetched,
    ) -> Result<()> {
        let header = |name: &str| {
            fetched.headers.get(name).and_then(|v| v.to_str().ok())
        };

        // Anything but a successful response in text is passed on as it is.
        let text = (fetched.status == 200
            && !is_attachment(&fetched.headers)
            && !fetched.headers.contains_key("content-encoding"))
        .then(|| std::str::from_utf8(&fetched.body).ok())
        .flatten();
        let instrumented = hotpath::measure_block!(
            "bombadil_bidi::instrumentation::transform",
            match (kind, text) {
                (_, None) => None,
                (Kind::Script, Some(text)) => {
                    let source_id = self.blocks.source_id(url, &self.origin);
                    let map =
                        self.source_map(url, text).unwrap_or_else(|error| {
                            log::debug!("no source map for {url}: {error:#}");
                            None
                        });
                    instrumentation::js::instrument_source_code(
                        source_id,
                        text,
                        // We can't know if the script is a module or a regular
                        // script, so the parser decides.
                        oxc::span::SourceType::unambiguous(),
                        map.as_ref(),
                    )
                    .inspect_err(|e| log::warn!("cannot instrument {url}: {e}"))
                    .ok()
                }
                (Kind::Document, Some(text)) => {
                    let is_html = header("content-type").map_or_else(
                        || !text.trim_start().starts_with("<?xml"),
                        instrumentation::is_html_content_type,
                    );
                    if is_html {
                        let source_id =
                            self.blocks.source_id(url, &self.origin);
                        instrumentation::html::instrument_inline_scripts(
                            source_id, text,
                        )
                        .inspect_err(|e| {
                            log::warn!("cannot instrument {url}: {e}")
                        })
                        .ok()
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
                !instrumentation::is_excluded_response_header(
                    name.as_str(),
                    instrumented.is_some(),
                )
            })
            .map(|(name, value)| network::Header {
                name: name.to_string(),
                value: match value.to_str() {
                    Ok(text) => network::BytesValue::String(text.to_owned()),
                    Err(_) => network::BytesValue::Base64(
                        BASE64_STANDARD.encode(value.as_bytes()),
                    ),
                },
            })
            .collect();
        let was_instrumented = instrumented.is_some();
        let body = match instrumented {
            Some(instrumented) => {
                self.blocks.register(instrumented.blocks);
                headers.push(network::Header {
                    name: "etag".into(),
                    value: network::BytesValue::String(
                        instrumentation::content_etag(
                            header("etag"),
                            &fetched.body,
                        ),
                    ),
                });
                instrumented.text.into_bytes()
            }
            None => fetched.body,
        };

        self.connection
            .send(network::ProvideResponse {
                request: request.to_owned(),
                status_code: fetched.status,
                reason_phrase: reqwest::StatusCode::from_u16(fetched.status)
                    .ok()
                    .and_then(|status| status.canonical_reason())
                    .unwrap_or("OK")
                    .to_string(),
                headers,
                body: (!matches!(fetched.status, 204 | 205 | 304)).then(|| {
                    network::BytesValue::Base64(BASE64_STANDARD.encode(body))
                }),
            })
            .context("failed to provide the response")?;
        if was_instrumented {
            log::debug!("instrumented {url}");
        } else {
            log::trace!("passed through {url}");
        }
        Ok(())
    }
}

fn is_attachment(headers: &HeaderMap) -> bool {
    headers.get("content-disposition").is_some_and(|value| {
        value
            .as_bytes()
            .split(|&b| b == b';')
            .next()
            .unwrap_or_default()
            .trim_ascii()
            .eq_ignore_ascii_case(b"attachment")
    })
}
