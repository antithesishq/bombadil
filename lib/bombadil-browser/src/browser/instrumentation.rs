use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use cdp_protocol::cdp::browser_protocol::fetch;
use cdp_protocol::cdp::browser_protocol::io;
use cdp_protocol::cdp::browser_protocol::network;
use cdp_protocol::cdp::browser_protocol::page;
use cdp_protocol::cdp::browser_protocol::target::SessionId;
use crossbeam_channel as mpmc;
use log;
use oxc::span::SourceType;
use std::collections::HashMap;
use std::thread;
use url::Url;

use crate::instrumentation;
use crate::instrumentation::InstrumentationConfig;
use crate::instrumentation::source_id::SourceId;
use crate::instrumentation::source_map::{
    self, Location, SourceMap, source_mapping_url,
};
use crate::instrumentation::{BlockRegistry, ScriptKey};
use crate::match_pattern::MatchPattern;

pub fn instrument_js_coverage(
    connection: cdp::Connection,
    session_id: &SessionId,
    frame_id_main: page::FrameId,
    config: InstrumentationConfig,
    allow_urls: Vec<MatchPattern>,
    blocks: BlockRegistry,
    origin: Url,
) -> Result<mpmc::Receiver<anyhow::Error>> {
    if !config.instrument_files && !config.instrument_inline {
        bail!("instrument_js_coverage called with instrumentation disabled");
    }
    // Navigations are paused before they are sent, so that ones to disallowed
    // URLs can be blocked.
    let mut enable_builder = fetch::EnableParams::builder().pattern(
        fetch::RequestPattern::builder()
            .request_stage(fetch::RequestStage::Request)
            .resource_type(network::ResourceType::Document)
            .build(),
    );
    if config.instrument_files {
        enable_builder = enable_builder.pattern(
            fetch::RequestPattern::builder()
                .request_stage(fetch::RequestStage::Response)
                .resource_type(network::ResourceType::Script)
                .build(),
        );
    }
    if config.instrument_inline {
        enable_builder = enable_builder.pattern(
            fetch::RequestPattern::builder()
                .request_stage(fetch::RequestStage::Response)
                .resource_type(network::ResourceType::Document)
                .build(),
        );
    }
    connection
        .send(enable_builder.build(), Some(session_id))
        .context("failed enabling request interception")?;

    // A service worker answers requests before Fetch interception sees them, so
    // its scripts would run uninstrumented.
    connection
        .send(
            network::SetBypassServiceWorkerParams::new(true),
            Some(session_id),
        )
        .context("failed bypassing service workers")?;

    let events = connection.events.subscribe::<fetch::EventRequestPaused>();

    // Scripts wait for their source maps on a separate thread, one at a time,
    // so requests without a map aren't held up.
    let (source_map_jobs, source_map_jobs_rx) =
        mpmc::unbounded::<SourceMapJob>();
    let mut source_map_resolver = SourceMapResolver {
        connection: connection.clone(),
        session_id: session_id.clone(),
        frame_id: frame_id_main.clone(),
        allow_urls: allow_urls.clone(),
        blocks: blocks.clone(),
        source_maps: SourceMaps::new(SOURCE_MAPS_BYTES_MAX),
    };
    thread::spawn(move || {
        for job in source_map_jobs_rx {
            source_map_resolver.finish(job);
        }
    });

    let session_id = session_id.clone();
    let cleanup_connection = connection.clone();
    let cleanup_session_id = session_id.clone();
    let (error_tx, error_rx) = mpmc::bounded(1);
    let worker = thread::spawn(move || -> Result<()> {
        let continue_request =
            |event: &fetch::EventRequestPaused| -> Result<()> {
                continue_request(&connection, &session_id, event)
            };
        let intercept = |event: &fetch::EventRequestPaused| -> Result<
            Option<ScriptAwaitingMap>,
        > {
            let url = Url::parse(&event.request.url)
                .context("request URL does not parse")?;
            let is_document =
                event.resource_type == network::ResourceType::Document;
            let interception = Interception::of(
                &allow_urls,
                &url,
                is_document && event.frame_id == frame_id_main,
            );

            // Only documents are paused before they are requested.
            if event.response_status_code.is_none()
                && event.response_error_reason.is_none()
            {
                if interception != Interception::Block {
                    return continue_request(event).map(|()| None);
                }
                log::info!("blocked navigation to disallowed URL: {url}");
                // The browser shows its error page and the test strategy
                // navigates back. If the request can't be failed, we leave it
                // paused rather than let it through.
                if let Err(error) = connection.send(
                    fetch::FailRequestParams::new(
                        event.request_id.clone(),
                        network::ErrorReason::BlockedByClient,
                    ),
                    Some(&session_id),
                ) {
                    log::warn!(
                        "failed blocking navigation to {url}: {error:#}"
                    );
                }
                return Ok(None);
            }

            if interception != Interception::Instrument {
                log::debug!(
                    "passing through request to a disallowed URL: {url}"
                );
                return continue_request(event).map(|()| None);
            }

            // Any non-200 upstream response is forwarded as-is.
            if let Some(status) = event.response_status_code
                && status != 200
            {
                return continue_request(event).map(|()| None);
            }

            let source_id = blocks.source_id(&url, &origin);
            let original_etag = event
                .response_headers
                .iter()
                .flatten()
                .find(|h| h.name.eq_ignore_ascii_case("etag"))
                .map(|h| h.value.as_str());
            let authorized = event
                .request
                .headers
                .inner()
                .as_object()
                .is_some_and(|headers| {
                    headers
                        .keys()
                        .any(|name| name.eq_ignore_ascii_case("authorization"))
                });
            let pinned = if event.resource_type == network::ResourceType::Script
            {
                event.response_headers.as_deref().and_then(|headers| {
                    pinned_content(&event.request.url, authorized, headers)
                })
            } else {
                None
            };
            let key = |content: &[u8]| ScriptKey {
                source_id: source_id.clone(),
                content: stdx::hash::fnv1a64(content.iter().copied()),
            };
            // Only scripts and HTML documents are instrumented, so a script
            // found here is one of them.
            let fulfill_instrumented = |content: &[u8]| -> Result<bool> {
                let Some(encoded) = blocks.instrumented(&key(content)) else {
                    return Ok(false);
                };
                let etag = content_etag(original_etag, content);
                fulfill_request(&connection, &session_id, event, &encoded, etag)?;
                Ok(true)
            };
            if let Some(pinned) = &pinned
                && fulfill_instrumented(pinned.as_bytes())?
            {
                log::debug!("fulfilled {url} without reading its body");
                return Ok(None);
            }

            let body_response = connection
                .send(
                    fetch::GetResponseBodyParams::builder()
                        .request_id(event.request_id.clone())
                        .build()
                        .map_err(|error| {
                            anyhow!(
                                "failed building GetResponseBodyParams: {}",
                                error
                            )
                        })?,
                    Some(&session_id),
                )
                .context("failed getting response body")?;
            let raw_body = body_response.body.as_bytes();
            let content = pinned.as_deref().map_or(raw_body, str::as_bytes);
            if pinned.is_none() && fulfill_instrumented(content)? {
                return Ok(None);
            }
            let etag = content_etag(original_etag, content);
            let key = key(content);

            let body = if body_response.base64_encoded {
                String::from_utf8(BASE64_STANDARD.decode(raw_body)?)?
            } else {
                body_response.body.clone()
            };

            let is_html_document = is_document
                && event
                    .response_headers
                    .as_ref()
                    .and_then(|headers| {
                        headers.iter().find(|h| {
                            h.name.eq_ignore_ascii_case("content-type")
                        })
                    })
                    .map(|h| is_html_content_type(&h.value))
                    .unwrap_or_else(|| !body.trim_start().starts_with("<?xml"));

            let encoded = if event.resource_type == network::ResourceType::Script
            {
                // Block IDs depend on the map, so wait for the map before
                // instrumenting.
                if source_mapping_url(&body).is_some() {
                    return Ok(Some(ScriptAwaitingMap {
                        url,
                        key,
                        text: body,
                        etag,
                    }));
                }
                blocks.instrument(key, || {
                    instrument_script(source_id, &body, None)
                })?
            } else if is_html_document {
                blocks.instrument(key, || {
                    instrumentation::html::instrument_inline_scripts(
                        source_id, &body,
                    )
                })?
            } else if is_document {
                // Non-HTML documents (XML, PDF, etc.) are passed
                // through without instrumentation.
                BASE64_STANDARD.encode(&body).into()
            } else {
                bail!(
                    "should only intercept script and document resources, but got {:?}",
                    event.resource_type
                );
            };

            fulfill_request(
                &connection,
                &session_id,
                event,
                &encoded,
                etag,
            )?;
            Ok(None)
        };

        while let Some(event) = events.next()? {
            match intercept(&event) {
                Ok(None) => {}
                Ok(Some(script)) => {
                    let job = SourceMapJob { event, script };
                    if let Err(mpmc::SendError(job)) = source_map_jobs.send(job)
                    {
                        finish_script(
                            &connection,
                            &session_id,
                            &blocks,
                            job,
                            None,
                        );
                    }
                }
                Err(error) => continue_after_failure(
                    &connection,
                    &session_id,
                    &event,
                    error,
                ),
            }
        }

        Ok(())
    });

    thread::spawn(move || {
        let error = match worker.join() {
            Ok(Ok(())) => return,
            Ok(Err(error)) => format!("{error:#}"),
            Err(_) => "worker panicked".to_string(),
        };
        log::error!("Fetch instrumentation worker failed: {error}");
        let cleanup_error = cleanup_connection
            .send(fetch::DisableParams::default(), Some(&cleanup_session_id))
            .err()
            .map(|error| {
                log::error!(
                    "disabling Fetch after worker failure failed: {error:#}"
                );
                format!("; disabling Fetch also failed: {error:#}")
            })
            .unwrap_or_default();
        let _ = error_tx.send(anyhow!(
            "Fetch instrumentation worker failed: {error}{cleanup_error}"
        ));
    });

    Ok(error_rx)
}

fn continue_request(
    connection: &cdp::Connection,
    session_id: &SessionId,
    event: &fetch::EventRequestPaused,
) -> Result<()> {
    connection
        .send(
            fetch::ContinueRequestParams::builder()
                .request_id(event.request_id.clone())
                .build()
                .map_err(|error| {
                    anyhow!("failed building ContinueRequestParams: {}", error)
                })?,
            Some(session_id),
        )
        .map(|_| ())
        .context("failed continuing request")
}

fn continue_after_failure(
    connection: &cdp::Connection,
    session_id: &SessionId,
    event: &fetch::EventRequestPaused,
    error: anyhow::Error,
) {
    let error_debug = format!("{error:?}");
    if error_debug.contains("Invalid InterceptionId") {
        log::debug!(
            "interception invalidated (likely due to navigation): {}",
            event.request.url
        );
        return;
    }

    log::warn!(
        "failed handling request to {}, continuing it as is: {error:#}",
        event.request.url
    );
    if let Err(error) = continue_request(connection, session_id, event) {
        log::warn!(
            "failed continuing request after handling it failed: {error:#}"
        );
    }
}

fn fulfill_request(
    connection: &cdp::Connection,
    session_id: &SessionId,
    event: &fetch::EventRequestPaused,
    body_encoded: &str,
    etag: String,
) -> Result<()> {
    let mut builder = fetch::FulfillRequestParams::builder()
        .request_id(event.request_id.clone())
        .body(body_encoded.to_string())
        .response_code(200)
        .response_header(fetch::HeaderEntry {
            name: "etag".to_string(),
            value: etag,
        });

    if let Some(headers) = &event.response_headers {
        for header in headers {
            if !is_excluded_response_header(&header.name, true) {
                builder = builder.response_header(fetch::HeaderEntry {
                    name: header.name.clone(),
                    value: header.value.clone(),
                });
            }
        }
    }

    connection
        .send(
            builder.build().map_err(|error| {
                anyhow!("failed building FulfillRequestParams: {}", error)
            })?,
            Some(session_id),
        )
        .context("failed fulfilling request")?;
    log::debug!(
        "intercepted and instrumented request: {}",
        event.request.url
    );
    Ok(())
}

fn instrument_script(
    source_id: SourceId,
    text: &str,
    source_map: Option<&SourceMap>,
) -> Result<instrumentation::Instrumented> {
    Ok(instrumentation::js::instrument_source_code(
        source_id,
        text,
        // As we can't know if the script is an ES module or a regular script,
        // we use this source type to let the parser decide.
        SourceType::unambiguous(),
        source_map,
    )?)
}

struct ScriptAwaitingMap {
    url: Url,
    key: ScriptKey,
    text: String,
    etag: String,
}

struct SourceMapJob {
    event: fetch::EventRequestPaused,
    script: ScriptAwaitingMap,
}

fn finish_script(
    connection: &cdp::Connection,
    session_id: &SessionId,
    blocks: &BlockRegistry,
    SourceMapJob { event, script }: SourceMapJob,
    source_map: Option<&SourceMap>,
) {
    let source_id = script.key.source_id.clone();
    let fulfilled = blocks
        .instrument(script.key, || {
            instrument_script(source_id, &script.text, source_map)
        })
        .and_then(|encoded| {
            fulfill_request(
                connection,
                session_id,
                &event,
                &encoded,
                script.etag,
            )
        });
    if let Err(error) = fulfilled {
        continue_after_failure(connection, session_id, &event, error);
    }
}

struct SourceMapResolver {
    connection: cdp::Connection,
    session_id: SessionId,
    frame_id: page::FrameId,
    allow_urls: Vec<MatchPattern>,
    blocks: BlockRegistry,
    source_maps: SourceMaps<SourceMap>,
}

/// A dev server can serve a module under a new URL on every reload, each with
/// its own small map. The map of a single large bundle can be tens of
/// megabytes.
const SOURCE_MAPS_BYTES_MAX: usize = 64 << 20;

/// The parsed map of each script. Emptied before a map that would take it over
/// `bytes_max`, so only a single map can be over.
struct SourceMaps<M> {
    bytes_max: usize,
    bytes: usize,
    maps: HashMap<SourceId, CachedMap<M>>,
}

struct CachedMap<M> {
    etag: String,
    source_map: M,
    bytes: usize,
}

impl<M> SourceMaps<M> {
    fn new(bytes_max: usize) -> Self {
        SourceMaps {
            bytes_max,
            bytes: 0,
            maps: HashMap::new(),
        }
    }

    fn get(&self, source_id: &SourceId, etag: &str) -> Option<&M> {
        let cached = self.maps.get(source_id)?;
        (cached.etag == etag).then_some(&cached.source_map)
    }

    fn put(
        &mut self,
        source_id: SourceId,
        etag: String,
        source_map: M,
        bytes: usize,
    ) {
        if let Some(replaced) = self.maps.remove(&source_id) {
            self.bytes -= replaced.bytes;
        }
        if self.bytes + bytes > self.bytes_max {
            self.maps.clear();
            self.bytes = 0;
        }
        let cached = CachedMap {
            etag,
            source_map,
            bytes,
        };
        self.maps.insert(source_id, cached);
        self.bytes += bytes;
    }
}

impl SourceMapResolver {
    fn finish(&mut self, job: SourceMapJob) {
        let script = &job.script;
        if self
            .source_maps
            .get(&script.key.source_id, &script.etag)
            .is_none()
        {
            match self.source_map(script) {
                Ok((source_map, bytes)) => self.source_maps.put(
                    script.key.source_id.clone(),
                    script.etag.clone(),
                    source_map,
                    bytes,
                ),
                Err(error) => {
                    log::debug!("no source map for {}: {error:#}", script.url);
                }
            }
        }
        let source_map =
            self.source_maps.get(&script.key.source_id, &script.etag);
        finish_script(
            &self.connection,
            &self.session_id,
            &self.blocks,
            job,
            source_map,
        );
    }

    /// The script's map and the size of its JSON.
    fn source_map(
        &self,
        script: &ScriptAwaitingMap,
    ) -> Result<(SourceMap, usize)> {
        let map_url = source_mapping_url(&script.text)
            .context("the script names no map")?;
        let json = match source_map::locate(&script.url, map_url)? {
            Location::Inline(json) => json,
            Location::Remote(url) => {
                if Interception::of(&self.allow_urls, &url, false)
                    != Interception::Instrument
                {
                    bail!("the map is at a disallowed URL: {url}");
                }
                self.load(&url)?
            }
        };
        Ok((SourceMap::parse(&json)?, json.len()))
    }

    /// Loads `url` the way the page would, with its cookies and through the
    /// browser's proxy.
    fn load(&self, url: &Url) -> Result<String> {
        let resource = self
            .connection
            .send(
                network::LoadNetworkResourceParams {
                    frame_id: Some(self.frame_id.clone()),
                    url: url.to_string(),
                    options: network::LoadNetworkResourceOptions::new(
                        false, true,
                    ),
                },
                Some(&self.session_id),
            )
            .context("failed loading the map")?
            .resource;
        let stream = match resource.stream {
            Some(stream) if resource.success => stream,
            _ => bail!(
                "failed loading the map: {} (HTTP status {:?})",
                resource.net_error_name.as_deref().unwrap_or("no error"),
                resource.http_status_code,
            ),
        };
        let json = self.read(url, stream).context("failed reading the map")?;
        String::from_utf8(json).context("the map is not UTF-8")
    }

    fn read(&self, url: &Url, stream: io::StreamHandle) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let read = (|| -> Result<()> {
            loop {
                let chunk = self.connection.send(
                    io::ReadParams::new(stream.clone()),
                    Some(&self.session_id),
                )?;
                if chunk.base64_encoded == Some(true) {
                    BASE64_STANDARD.decode_vec(&chunk.data, &mut bytes)?;
                } else {
                    bytes.extend_from_slice(chunk.data.as_bytes());
                }
                if chunk.eof {
                    return Ok(());
                }
            }
        })();
        if let Err(error) = self
            .connection
            .post(io::CloseParams::new(stream), Some(&self.session_id))
        {
            log::debug!("failed closing the stream of {url}: {error:#}");
        }
        read?;
        Ok(bytes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Interception {
    Instrument,
    PassThrough,
    Block,
}

impl Interception {
    pub fn of(
        allow_urls: &[MatchPattern],
        url: &Url,
        is_document_main: bool,
    ) -> Self {
        // No pattern can describe a blob: or data: URL. Such a URL was created
        // by a page that was itself let through.
        if !MatchPattern::covers_scheme(url)
            || allow_urls.iter().any(|pattern| pattern.matches(url))
        {
            Interception::Instrument
        } else if is_document_main {
            Interception::Block
        } else if url.scheme() == "file" {
            // By default only the one file is allowed for a file origin, but
            // scripts and frames it loads from disk still belong to it.
            Interception::Instrument
        } else {
            Interception::PassThrough
        }
    }
}

const HOP_BY_HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

pub const BODY_DEPENDENT_HEADERS: &[&str] = &[
    "content-length",
    "content-encoding",
    "content-md5",
    "digest",
    "content-range",
    "etag",
];

pub fn is_excluded_response_header(name: &str, body_modified: bool) -> bool {
    let excluded = |list: &[&str]| {
        list.iter().any(|header| name.eq_ignore_ascii_case(header))
    };
    excluded(HOP_BY_HOP_HEADERS)
        || (body_modified && excluded(BODY_DEPENDENT_HEADERS))
}

pub fn is_html_content_type(content_type: &str) -> bool {
    content_type.split(';').next().is_some_and(|media_type| {
        media_type.trim().eq_ignore_ascii_case("text/html")
    })
}

/// What pins a script's body without reading it: its full URL with a strong
/// `ETag`, or with `Cache-Control: immutable`. `None` when the body could
/// differ between requests for the same URL, or the server asks not to reuse
/// it.
fn pinned_content(
    url: &str,
    authorized: bool,
    headers: &[fetch::HeaderEntry],
) -> Option<String> {
    let header = |name: &str| {
        headers
            .iter()
            .find(|header| header.name.eq_ignore_ascii_case(name))
            .map(|header| header.value.trim())
    };
    let vary = header("vary").unwrap_or_default().to_ascii_lowercase();
    if ["*", "cookie", "authorization"]
        .iter()
        .any(|name| vary.contains(name))
    {
        return None;
    }
    let cache_control = header("cache-control")
        .unwrap_or_default()
        .to_ascii_lowercase();
    if ["no-store", "no-cache", "private"]
        .iter()
        .any(|directive| cache_control.contains(directive))
        || (authorized && !cache_control.contains("public"))
    {
        return None;
    }
    if let Some(etag) = header("etag")
        .filter(|etag| !etag.is_empty() && !etag.starts_with("W/"))
    {
        return Some(format!("{url} {etag}"));
    }
    cache_control
        .contains("immutable")
        .then(|| format!("{url} immutable"))
}

/// A hash of the original ETag, or of the body when there is none, so the
/// browser revalidates when content changes.
pub fn content_etag(original_etag: Option<&str>, body: &[u8]) -> String {
    let content = original_etag.map_or(body, str::as_bytes);
    format!("\"{}\"", stdx::hash::fnv1a64(content.iter().copied()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::{
        Generator, TestCase,
        generators::{booleans, integers, optional, sampled_from, text, vecs},
    };

    const HOSTS_UNDER_TEST: &[&str] = &["app.test", "api.app.test"];
    const HOSTS_ELSEWHERE: &[&str] =
        &["cdn.example", "app.test.example", "myapp.test", "test"];

    #[hegel::composite]
    fn paths(tc: &TestCase) -> String {
        tc.draw_silent(text().alphabet("ab/.?=").max_size(6))
    }

    #[hegel::composite]
    fn http_urls(tc: &TestCase, hosts: &'static [&'static str]) -> Url {
        let scheme = tc.draw_silent(sampled_from(["http", "https"].as_slice()));
        let host = tc.draw_silent(sampled_from(hosts));
        let port = tc
            .draw_silent(optional(integers::<u16>().min_value(1024)))
            .map_or_else(String::new, |port| format!(":{port}"));
        let path = tc.draw_silent(paths());
        Url::parse(&format!("{scheme}://{host}{port}/{path}")).unwrap()
    }

    #[hegel::composite]
    fn file_urls(tc: &TestCase, directory: &'static str) -> Url {
        let path = tc.draw_silent(paths());
        Url::parse(&format!("file:///{directory}/{path}")).unwrap()
    }

    #[hegel::composite]
    fn allow_urls(tc: &TestCase) -> Vec<MatchPattern> {
        let raw = sampled_from(
            [
                "*://app.test/*",
                "https://*.app.test/*",
                "http://api.app.test:*/a*",
                "file:///app/*",
            ]
            .as_slice(),
        );
        let mut patterns: Vec<MatchPattern> = tc
            .draw_silent(vecs(raw).max_size(3))
            .into_iter()
            .map(|raw| MatchPattern::parse(raw).unwrap())
            .collect();
        for origin in
            tc.draw_silent(vecs(http_urls(HOSTS_UNDER_TEST)).max_size(2))
        {
            patterns.push(MatchPattern::from_origin(&origin).unwrap());
        }
        patterns
    }

    #[hegel::test]
    fn test_source_maps_keep_the_last_map_and_fit_the_others(tc: TestCase) {
        let bytes_max = tc.draw(integers::<usize>());
        let mut source_maps = SourceMaps::new(bytes_max);
        let puts = tc.draw(integers::<usize>().max_value(20));
        for map in 0..puts {
            let script = tc.draw(sampled_from(vec!["/a.js", "/b.js", "/c.js"]));
            let etag = tc.draw(sampled_from(vec!["1", "2"]));
            let bytes = tc.draw(integers::<usize>().max_value(usize::MAX / 32));
            let source_id = SourceId(script.into());
            source_maps.put(source_id.clone(), etag.to_string(), map, bytes);

            assert_eq!(source_maps.get(&source_id, etag), Some(&map));
            let other = if etag == "1" { "2" } else { "1" };
            assert_eq!(source_maps.get(&source_id, other), None);
            let total: usize =
                source_maps.maps.values().map(|cached| cached.bytes).sum();
            assert_eq!(source_maps.bytes, total);
            assert!(total <= bytes_max || source_maps.maps.len() == 1);
        }
    }

    #[hegel::test]
    fn test_url_under_test_is_instrumented_wherever_it_loads(tc: TestCase) {
        let url = if tc.draw(booleans()) {
            tc.draw(http_urls(HOSTS_UNDER_TEST).print_as_debug())
        } else {
            tc.draw(file_urls("app").print_as_debug())
        };
        let mut patterns = tc.draw(allow_urls().print_as_debug());
        let index = tc.draw(integers::<usize>().max_value(patterns.len()));
        patterns.insert(index, MatchPattern::from_origin(&url).unwrap());
        let is_document_main = tc.draw(booleans());
        assert_eq!(
            Interception::of(&patterns, &url, is_document_main),
            Interception::Instrument
        );
    }

    #[hegel::test]
    fn test_http_url_elsewhere_is_blocked_in_the_main_frame_only(tc: TestCase) {
        let url = tc.draw(http_urls(HOSTS_ELSEWHERE).print_as_debug());
        let patterns = tc.draw(allow_urls().print_as_debug());
        assert_eq!(
            Interception::of(&patterns, &url, true),
            Interception::Block
        );
        assert_eq!(
            Interception::of(&patterns, &url, false),
            Interception::PassThrough
        );
    }

    #[hegel::test]
    fn test_file_elsewhere_is_blocked_in_the_main_frame_only(tc: TestCase) {
        let url = tc.draw(file_urls("elsewhere").print_as_debug());
        let patterns = tc.draw(allow_urls().print_as_debug());
        assert_eq!(
            Interception::of(&patterns, &url, true),
            Interception::Block
        );
        assert_eq!(
            Interception::of(&patterns, &url, false),
            Interception::Instrument
        );
    }

    #[hegel::test]
    fn test_url_no_pattern_describes_is_never_blocked(tc: TestCase) {
        let url = tc.draw(sampled_from(
            [
                "blob:https://cdn.example/0b5e",
                "data:text/javascript,1",
                "about:srcdoc",
                "chrome-error://chromewebdata/",
            ]
            .as_slice(),
        ));
        let patterns = tc.draw(allow_urls().print_as_debug());
        let is_document_main = tc.draw(booleans());
        assert_eq!(
            Interception::of(
                &patterns,
                &Url::parse(url).unwrap(),
                is_document_main
            ),
            Interception::Instrument
        );
    }

    #[derive(Debug)]
    struct ScriptResponse {
        url: &'static str,
        authorized: bool,
        etag: Option<&'static str>,
        cache_control: Vec<&'static str>,
        vary: Option<&'static str>,
    }

    impl ScriptResponse {
        fn headers(&self) -> Vec<fetch::HeaderEntry> {
            let header = |name: &str, value: String| fetch::HeaderEntry {
                name: name.to_string(),
                value,
            };
            let mut headers = Vec::new();
            if let Some(etag) = self.etag {
                headers.push(header("ETag", etag.to_string()));
            }
            if !self.cache_control.is_empty() {
                headers.push(header(
                    "cache-control",
                    self.cache_control.join(", "),
                ));
            }
            if let Some(vary) = self.vary {
                headers.push(header("Vary", vary.to_string()));
            }
            headers
        }

        fn strong_etag(&self) -> Option<&'static str> {
            self.etag.filter(|etag| etag.starts_with('"'))
        }

        fn pinned(&self) -> Option<String> {
            pinned_content(self.url, self.authorized, &self.headers())
        }
    }

    const SCRIPT_URLS: &[&str] =
        &["https://app.test/a.js", "https://app.test/a.js?v=2"];
    const ETAGS: &[&str] = &["\"a\"", "\"b\"", "W/\"a\"", ""];

    #[hegel::composite]
    fn script_responses(tc: &TestCase) -> ScriptResponse {
        let directives = [
            "public",
            "private",
            "immutable",
            "no-cache",
            "no-store",
            "max-age=31536000",
        ];
        let varies = ["Accept-Encoding", "Cookie", "*", "Authorization"];
        ScriptResponse {
            url: tc.draw_silent(sampled_from(SCRIPT_URLS)),
            authorized: tc.draw_silent(booleans()),
            etag: tc.draw_silent(optional(sampled_from(ETAGS))),
            cache_control: tc.draw_silent(
                vecs(sampled_from(directives.as_slice())).max_size(3),
            ),
            vary: tc.draw_silent(optional(sampled_from(varies.as_slice()))),
        }
    }

    #[hegel::test(test_cases = 1000)]
    fn test_responses_with_one_pin_have_one_url_and_etag(tc: TestCase) {
        let first = tc.draw(script_responses().print_as_debug());
        // The same response headers but for the URL and ETag, so that both
        // are often pinned.
        let second = ScriptResponse {
            url: tc.draw(sampled_from(SCRIPT_URLS)),
            etag: tc.draw(optional(sampled_from(ETAGS))),
            cache_control: first.cache_control.clone(),
            ..first
        };
        if let (Some(first_pin), Some(second_pin)) =
            (first.pinned(), second.pinned())
            && first_pin == second_pin
        {
            assert_eq!(first.url, second.url);
            assert_eq!(first.strong_etag(), second.strong_etag());
        }
    }

    #[hegel::test]
    fn test_responses_that_may_differ_are_not_pinned(tc: TestCase) {
        let response = tc.draw(script_responses().print_as_debug());
        let directive = |name| response.cache_control.contains(&name);
        let may_differ = ["Cookie", "*", "Authorization"]
            .iter()
            .any(|vary| response.vary == Some(vary))
            || directive("private")
            || directive("no-cache")
            || directive("no-store")
            || (response.authorized && !directive("public"))
            || (response.strong_etag().is_none() && !directive("immutable"));
        if may_differ {
            assert_eq!(response.pinned(), None);
        }
    }
}
