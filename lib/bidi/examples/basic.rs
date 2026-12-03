//! Exercises the protocol types against a real browser.
//!
//! Firefox: `firefox --headless --remote-debugging-port=9222`, then
//! `cargo run -p bidi --example basic -- ws://127.0.0.1:9222/session`.
//!
//! Chromium: `chromedriver --port=9515`, then
//! `cargo run -p bidi --example basic -- http://127.0.0.1:9515 $(which chromium)`.

use std::time::Duration;

use anyhow::{Result, bail};
use bidi::protocol::{
    browser, browsing_context, input, log, network, permissions, script,
    session, storage,
};
use bidi::{Connection, Event, remote_value, webdriver};
use serde_json as json;

const PAGE: &str = "data:text/html,<title>basic</title>\
    <button onclick=\"console.error('clicked', {n: 1})\" \
    style=\"position:fixed;left:0;top:0;width:100px;height:100px\">b</button>\
    <input type=file id=f>";

fn main() -> Result<()> {
    let mut arguments = std::env::args().skip(1);
    let Some(address) = arguments.next() else {
        bail!("usage: basic <ws-url | webdriver-url> [browser-binary]");
    };

    let connection = if address.starts_with("ws") {
        let connection = Connection::connect(address)?;
        connection.send(session::New {
            capabilities: json::json!({}),
        })?;
        connection
    } else {
        let binary = arguments.next().unwrap_or_default();
        let session = webdriver::session_new(
            &address.parse()?,
            json::Map::from_iter([(
                "goog:chromeOptions".to_string(),
                json::json!({
                    "binary": binary,
                    "args": ["--headless=new", "--no-sandbox"],
                }),
            )]),
        )?;
        Connection::connect(session.web_socket_url)?
    };

    let events = connection.events.methods([
        log::EntryAdded::METHOD,
        browsing_context::Load::METHOD,
        network::BeforeRequestSent::METHOD,
    ]);
    connection.send(session::Subscribe {
        events: vec![
            log::EntryAdded::METHOD,
            browsing_context::Load::METHOD,
            network::BeforeRequestSent::METHOD,
        ],
    })?;

    let context = connection
        .send(browsing_context::Create {
            r#type: browsing_context::CreateType::Tab,
        })?
        .context;
    let tree = connection.send(browsing_context::GetTree::default())?;
    println!("contexts: {}", tree.contexts.len());

    connection.send(browsing_context::SetViewport {
        context: context.clone(),
        viewport: Some(browsing_context::Viewport {
            width: 800,
            height: 600,
        }),
        device_pixel_ratio: Some(2.0),
    })?;
    connection.send(script::AddPreloadScript {
        function_declaration: "() => { window.preloaded = true; }".into(),
        contexts: None,
    })?;
    connection.send(network::SetExtraHeaders {
        headers: vec![network::Header {
            name: "x-basic".into(),
            value: network::BytesValue::String("1".into()),
        }],
        contexts: Some(vec![context.clone()]),
    })?;
    connection.send(storage::SetCookie {
        cookie: storage::PartialCookie {
            name: "basic".into(),
            value: network::BytesValue::String("1".into()),
            domain: "example.com".into(),
            path: Some("/".into()),
            http_only: Some(true),
            secure: Some(false),
            same_site: Some(storage::SameSite::Lax),
            expiry: None,
        },
    })?;
    connection.send(permissions::SetPermission {
        descriptor: permissions::PermissionDescriptor {
            name: "geolocation".into(),
        },
        state: permissions::PermissionState::Granted,
        origin: "https://example.com".into(),
    })?;
    connection.send(browser::SetDownloadBehavior {
        download_behavior: Some(browser::DownloadBehavior::Denied),
    })?;

    let navigated = connection.send_timeout(
        browsing_context::Navigate {
            context: context.clone(),
            url: PAGE.into(),
            wait: browsing_context::ReadinessState::Complete,
        },
        Duration::from_secs(30),
    )?;
    println!("navigated: {:?}", navigated.navigation);

    let target = script::Target {
        context: context.clone(),
    };
    let result = connection.send(script::CallFunction {
        function_declaration:
            "(a, b) => ({sum: a + b, preloaded: window.preloaded, \
             entries: navigation.entries().length})"
                .into(),
        target: target.clone(),
        arguments: vec![
            script::LocalValue::Number(1.0),
            script::LocalValue::Number(2.0),
        ],
        await_promise: false,
        serialization_options: None,
        user_activation: false,
    })?;
    match result {
        script::EvaluateResult::Success { result } => {
            println!("called: {}", remote_value::to_json(&result))
        }
        script::EvaluateResult::Exception { exception_details } => {
            bail!("call failed: {exception_details:?}")
        }
    }
    let thrown = connection.send(script::Evaluate {
        expression: "(() => { throw new Error('boom') })()".into(),
        target,
        await_promise: true,
        serialization_options: None,
        user_activation: false,
    })?;
    match thrown {
        script::EvaluateResult::Exception { exception_details } => {
            println!("thrown: {}", exception_details.text)
        }
        other => bail!("expected an exception: {other:?}"),
    }

    connection.send(input::PerformActions {
        context: context.clone(),
        actions: vec![
            input::SourceActions::Pointer {
                id: "mouse",
                actions: vec![
                    input::PointerAction::PointerMove { x: 50.5, y: 50.5 },
                    input::PointerAction::PointerDown { button: 0 },
                    input::PointerAction::Pause { duration: 1 },
                    input::PointerAction::PointerUp { button: 0 },
                ],
            },
            input::SourceActions::Key {
                id: "keyboard",
                actions: vec![
                    input::KeyAction::KeyDown { value: "a".into() },
                    input::KeyAction::KeyUp { value: "a".into() },
                ],
            },
        ],
    })?;
    connection.send(input::PerformActions {
        context: context.clone(),
        actions: vec![input::SourceActions::Wheel {
            id: "wheel",
            actions: vec![input::WheelAction::Scroll {
                x: 10,
                y: 10,
                delta_x: 0,
                delta_y: 100,
            }],
        }],
    })?;
    connection.send(input::ReleaseActions {
        context: context.clone(),
    })?;

    let nodes = connection.send(browsing_context::LocateNodes {
        context: context.clone(),
        locator: browsing_context::Locator::Css { value: "#f".into() },
        max_node_count: Some(1),
    })?;
    connection.send(input::SetFiles {
        context: context.clone(),
        element: nodes.nodes[0].clone(),
        files: vec!["/etc/hostname".into()],
    })?;

    let screenshot = connection.send(browsing_context::CaptureScreenshot {
        context: context.clone(),
        origin: browsing_context::ScreenshotOrigin::Viewport,
        format: browsing_context::ImageFormat {
            r#type: "image/jpeg",
            quality: Some(0.8),
        },
    })?;
    println!("screenshot: {} base64 bytes", screenshot.data.len());

    let intercept = connection.send(network::AddIntercept {
        phases: vec![network::InterceptPhase::BeforeRequestSent],
        contexts: Some(vec![context.clone()]),
        url_patterns: vec![network::UrlPattern::Pattern {
            protocol: Some("https".into()),
        }],
    })?;
    connection.send(network::RemoveIntercept {
        intercept: intercept.intercept,
    })?;

    connection.send_timeout(
        browsing_context::Reload {
            context: context.clone(),
            wait: browsing_context::ReadinessState::Complete,
        },
        Duration::from_secs(30),
    )?;
    connection.send(browsing_context::TraverseHistory {
        context: context.clone(),
        delta: 0,
    })?;
    connection.send(browsing_context::Activate {
        context: context.clone(),
    })?;

    for event in events.try_iter() {
        if let Some(log::EntryAdded(entry)) = event.parse()? {
            let args: Vec<_> =
                entry.args.iter().map(remote_value::to_json).collect();
            println!("log {:?}: {}", entry.level, json::Value::from(args));
        } else if let Some(browsing_context::Load(info)) = event.parse()? {
            println!("loaded: {:.40}", info.url);
        } else if let Some(network::BeforeRequestSent(request)) =
            event.parse()?
        {
            println!("request: {:.40}", request.request.url);
        }
    }

    connection.send(browsing_context::Close { context })?;
    connection.send(session::End::default())?;
    connection.close()
}
