use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use cdp_protocol::cdp::browser_protocol::fetch;
use cdp_protocol::cdp::browser_protocol::network;
use cdp_protocol::cdp::browser_protocol::target::SessionId;
use crossbeam_channel as mpmc;
use log;
use oxc::span::SourceType;
use std::thread;
use url::Url;

use crate::instrumentation;
use crate::instrumentation::{
    BlockRegistry, InstrumentationCacheKey, InstrumentationConfig,
};

pub fn instrument_js_coverage(
    connection: cdp::Connection,
    session_id: &SessionId,
    config: InstrumentationConfig,
    blocks: BlockRegistry,
    origin: Url,
) -> Result<mpmc::Receiver<anyhow::Error>> {
    if !config.instrument_files && !config.instrument_inline {
        bail!("instrument_js_coverage called with instrumentation disabled");
    }
    let mut enable_builder = fetch::EnableParams::builder();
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

    let events = connection.events.subscribe::<fetch::EventRequestPaused>();

    let session_id = session_id.clone();
    let cleanup_connection = connection.clone();
    let cleanup_session_id = session_id.clone();
    let (error_tx, error_rx) = mpmc::bounded(1);
    let worker = thread::spawn(move || -> Result<()> {
        let intercept = |event: &fetch::EventRequestPaused| -> Result<()> {
            // Any non-200 upstream response is forwarded as-is.
            if let Some(status) = event.response_status_code
                && status != 200
            {
                return connection
                    .send(
                        fetch::ContinueRequestParams::builder()
                            .request_id(event.request_id.clone())
                            .build()
                            .map_err(|error| {
                                anyhow!(
                                    "failed building ContinueRequestParams: {}",
                                    error
                                )
                            })?,
                        Some(&session_id),
                    )
                    .map(|_| ())
                    .context("failed continuing request");
            }

            // Fast path: if this is an HTTP-cacheable script (server sent a
            // strong ETag or public long-lived Cache-Control) and we already
            // instrumented it, skip Fetch.getResponseBody entirely.
            let has_authorization = event
                .request
                .headers
                .inner()
                .as_object()
                .is_some_and(|map| {
                    map.keys().any(|k| k.eq_ignore_ascii_case("authorization"))
                });
            let http_cache_key =
                if event.resource_type == network::ResourceType::Script {
                    http_script_cache_key(
                        &event.request.url,
                        event.response_headers.as_deref(),
                        has_authorization,
                    )
                } else {
                    None
                };

            let (encoded_body, etag) = if let Some(ref cache_key) =
                http_cache_key
                && let Some((cached_body, cached_etag)) =
                    blocks.get_http_cached(cache_key)
            {
                (cached_body.to_string(), cached_etag)
            } else {
                let body_response = hotpath::measure_block!(
                    "inst::get_response_body",
                    connection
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
                        .context("failed getting response body")
                )?;

                let decode_body = || -> Result<String> {
                    hotpath::measure_block!(
                        "inst::decode_body",
                        if body_response.base64_encoded {
                            let bytes = body_response.body.as_bytes();
                            Ok(String::from_utf8(
                                BASE64_STANDARD.decode(bytes)?,
                            )?)
                        } else {
                            Ok(body_response.body.clone())
                        }
                    )
                };

                let source_id = blocks.source_id(
                    &Url::parse(&event.request.url)
                        .context("request URL does not parse")?,
                    &origin,
                );
                let raw_body_hash =
                    stdx::hash::fnv1a64(body_response.body.bytes());
                let etag = event
                    .request
                    .headers
                    .inner()
                    .get("etag")
                    .and_then(|value| value.as_str())
                    .map(|etag| {
                        format!("{}", stdx::hash::fnv1a64(etag.bytes()))
                    })
                    .unwrap_or_else(|| format!("{raw_body_hash}"));

                let encoded_body: String = if event.resource_type
                    == network::ResourceType::Script
                {
                    let key = InstrumentationCacheKey {
                        source_id: source_id.0.clone(),
                        is_html: false,
                        body_len: body_response.body.len(),
                        body_hash: raw_body_hash,
                    };
                    let cached =
                        blocks.get_or_instrument(key, || -> Result<_> {
                            let body = decode_body()?;
                            let instrumented = hotpath::measure_block!(
                                "inst::instrument_js",
                                instrumentation::js::instrument_source_code(
                                    source_id,
                                    &body,
                                    // As we can't know if the script is an ES module or a regular script,
                                    // we use this source type to let the parser decide.
                                    SourceType::unambiguous(),
                                )
                            )?;
                            Ok((instrumented.text, instrumented.blocks))
                        })?;
                    if let Some(cache_key) = http_cache_key {
                        blocks.put_http_cached(
                            cache_key,
                            cached.clone(),
                            etag.clone(),
                        );
                    }
                    cached.to_string()
                } else if event.resource_type == network::ResourceType::Document
                {
                    let content_type_is_html = event
                        .response_headers
                        .as_ref()
                        .and_then(|headers| {
                            headers.iter().find(|h| {
                                h.name.eq_ignore_ascii_case("content-type")
                            })
                        })
                        .map(|h| h.value.starts_with("text/html"));

                    if content_type_is_html == Some(false) {
                        // Non-HTML documents (XML, PDF, etc.) are passed
                        // through without instrumentation.
                        if body_response.base64_encoded {
                            body_response.body.clone()
                        } else {
                            BASE64_STANDARD.encode(&body_response.body)
                        }
                    } else {
                        let key = InstrumentationCacheKey {
                            source_id: source_id.0.clone(),
                            is_html: true,
                            body_len: body_response.body.len(),
                            body_hash: raw_body_hash,
                        };
                        let cached =
                            blocks.get_or_instrument(key, || -> Result<_> {
                                let body = decode_body()?;
                                if content_type_is_html.is_none()
                                    && body.trim_start().starts_with("<?xml")
                                {
                                    return Ok((body, Vec::new()));
                                }
                                let instrumented =
                                    instrumentation::html::instrument_inline_scripts(
                                        source_id, &body,
                                    )?;
                                Ok((instrumented.text, instrumented.blocks))
                            })?;
                        cached.to_string()
                    }
                } else {
                    bail!(
                        "should only intercept script and document resources, but got {:?}",
                        event.resource_type
                    );
                };
                (encoded_body, etag)
            };

            // Exclude headers that are invalidated by instrumentation
            // or connection-specific (hop-by-hop headers per HTTP
            // specification)
            let excluded_headers = [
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

            let mut builder = fetch::FulfillRequestParams::builder()
                .request_id(event.request_id.clone())
                .body(encoded_body)
                .response_code(200)
                .response_header(fetch::HeaderEntry {
                    name: "etag".to_string(),
                    value: etag,
                });

            if let Some(headers) = &event.response_headers {
                for header in headers {
                    let name_lower = header.name.to_lowercase();
                    if !excluded_headers.contains(&name_lower.as_str()) {
                        builder = builder.response_header(fetch::HeaderEntry {
                            name: header.name.clone(),
                            value: header.value.clone(),
                        });
                    }
                }
            }

            hotpath::measure_block!(
                "inst::fulfill_request",
                connection
                    .send(
                        builder.build().map_err(|error| {
                            anyhow!(
                                "failed building FulfillRequestParams: {}",
                                error
                            )
                        })?,
                        Some(&session_id),
                    )
                    .context("failed fulfilling request")
            )?;
            log::debug!(
                "intercepted and instrumented request: {}",
                event.request.url
            );
            Ok(())
        };

        while let Some(event) = events.next()? {
            if let Err(error) = intercept(&event) {
                let error_debug = format!("{error:?}");
                if error_debug.contains("Invalid InterceptionId") {
                    log::debug!(
                        "interception invalidated (likely due to navigation): {}",
                        event.request.url
                    );
                    continue;
                }

                log::warn!("failed to instrument requested script: {error}");
                if let Err(error) = {
                    let params = fetch::ContinueRequestParams::builder()
                        .request_id(event.request_id.clone())
                        .build()
                        .map_err(|error| anyhow!("{error}"))?;
                    connection
                        .send(params, Some(&session_id))
                        .map(|_| ())
                        .map_err(|error| anyhow!("{error}"))
                } {
                    log::warn!(
                        "failed continuing request after instrumentation failed: {error}"
                    );
                }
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

/// Returns a cache key when the server's response headers guarantee the script
/// is safely cacheable across sessions (strong `ETag` or public long-lived
/// `Cache-Control`), allowing subsequent intercepts to skip
/// `Fetch.getResponseBody`.
fn http_script_cache_key(
    url: &str,
    response_headers: Option<&[fetch::HeaderEntry]>,
    has_authorization: bool,
) -> Option<String> {
    let headers = response_headers?;
    if let Some(vary) = headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("vary"))
        .map(|h| h.value.to_ascii_lowercase())
        && (vary.contains('*')
            || vary.contains("cookie")
            || vary.contains("authorization"))
    {
        return None;
    }
    let cc = headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("cache-control"))
        .map(|h| h.value.to_ascii_lowercase())
        .unwrap_or_default();
    if cc.contains("no-store")
        || cc.contains("no-cache")
        || cc.contains("private")
    {
        return None;
    }
    let is_public = cc.contains("public");
    if has_authorization && !is_public {
        return None;
    }
    let content_length = headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("content-length"))
        .map(|h| h.value.trim())
        .unwrap_or("");
    if let Some(etag) = headers
        .iter()
        .find(|h| h.name.eq_ignore_ascii_case("etag"))
        .map(|h| h.value.trim())
        .filter(|v| !v.is_empty() && !v.starts_with("W/"))
    {
        return Some(format!("{url}\0etag:{etag}\0len:{content_length}"));
    }
    if cc.contains("immutable") {
        return Some(format!("{url}\0immutable\0len:{content_length}"));
    }
    if is_public {
        for part in cc.split(',') {
            let part = part.trim();
            if let Some(secs_str) = part.strip_prefix("max-age=")
                && let Ok(secs) = secs_str.trim().parse::<u64>()
                && secs >= 3600
            {
                return Some(format!("{url}\0max-age\0len:{content_length}"));
            }
        }
    }
    None
}
