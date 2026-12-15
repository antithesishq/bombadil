//! Exercises the protocol types against a real browser.
//!
//! Firefox: `firefox --headless --remote-debugging-port=9222`, then
//! `cargo run -p bidi --example bidi-basic -- ws://127.0.0.1:9222/session`.
//!
//! Chromium: `chromedriver --port=9515`, then
//! `cargo run -p bidi --example bidi-basic -- http://127.0.0.1:9515 $(which chromium)`.

use std::time::Duration;

use anyhow::{Result, bail};
use bidi::protocol::{browsing_context, input, log, session};
use bidi::{Connection, Event, remote_value, webdriver};
use serde_json as json;

const PAGE: &str = "data:text/html,<title>basic</title>\
    <button onclick=\"console.error('clicked', {n: 1})\" \
    style=\"position:fixed;left:0;top:0;width:100px;height:100px\">b</button>";

fn main() -> Result<()> {
    let mut arguments = std::env::args().skip(1);
    let Some(address) = arguments.next() else {
        bail!("usage: bidi-basic <ws-url | webdriver-url> [browser-binary]");
    };

    let (connection, web_driver_session) = if address.starts_with("ws") {
        let connection = Connection::connect(address)?;
        connection.send(session::New {
            capabilities: json::json!({}),
        })?;
        (connection, None)
    } else {
        let web_driver: url::Url = address.parse()?;
        let mut chrome_options = json::Map::from_iter([(
            "args".to_string(),
            json::json!(["--headless=new", "--no-sandbox"]),
        )]);
        if let Some(binary) = arguments.next() {
            chrome_options.insert("binary".to_string(), binary.into());
        }
        let session = webdriver::session_new(
            &web_driver,
            json::Map::from_iter([(
                "goog:chromeOptions".to_string(),
                json::Value::Object(chrome_options),
            )]),
        )?;
        let connection = Connection::connect(&session.web_socket_url)?;
        (connection, Some((web_driver, session.session_id)))
    };

    let events = connection.events.methods([log::EntryAdded::METHOD]);
    connection.send(session::Subscribe {
        events: vec![log::EntryAdded::METHOD],
    })?;

    let context = connection
        .send(browsing_context::Create {
            r#type: browsing_context::CreateType::Tab,
        })?
        .context;

    let navigated = connection.send_timeout(
        browsing_context::Navigate {
            context: context.clone(),
            url: PAGE.into(),
            wait: browsing_context::ReadinessState::Complete,
        },
        Duration::from_secs(30),
    )?;
    println!("navigated: {:?}", navigated.navigation);

    connection.send(input::PerformActions {
        context: context.clone(),
        actions: vec![input::SourceActions::Pointer {
            id: "mouse",
            actions: vec![
                input::PointerAction::PointerMove { x: 50.5, y: 50.5 },
                input::PointerAction::PointerDown { button: 0 },
                input::PointerAction::Pause { duration: 1 },
                input::PointerAction::PointerUp { button: 0 },
            ],
        }],
    })?;
    let event = events.recv_timeout(Duration::from_secs(5))?;
    if let Some(log::EntryAdded(entry)) = event.parse()? {
        let args: Vec<_> =
            entry.args.iter().map(remote_value::to_json).collect();
        println!("log {:?}: {}", entry.level, json::Value::from(args));
    }

    connection.send(browsing_context::Close { context })?;
    connection.expect_close();
    let _ = connection.send(session::End::default());
    let close_result = connection.close();
    if let Some((web_driver, session_id)) = web_driver_session {
        let _ = webdriver::session_delete(&web_driver, &session_id);
    }
    close_result
}
