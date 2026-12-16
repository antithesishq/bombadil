use std::time::Duration;

use anyhow::{Result, anyhow};
use bidi::Connection;
use bidi::protocol::{browsing_context, input, script};
use bombadil_browser::browser::actions::BrowserAction;
use bombadil_browser::geometry::Point;
use bombadil_browser_keys::key_name;

use crate::browser::DEVICE_PIXEL_RATIO;
use crate::state::success;

/// How long a custom action may run.
const CUSTOM_ACTION_TIMEOUT: Duration = Duration::from_secs(5);

const MOUSE: &str = "mouse";

fn pointer(
    connection: &Connection,
    context: &str,
    actions: Vec<input::PointerAction>,
) -> Result<()> {
    connection.send(input::PerformActions {
        context: context.to_string(),
        actions: vec![input::SourceActions::Pointer { id: MOUSE, actions }],
    })?;
    Ok(())
}

fn click(
    connection: &Connection,
    context: &str,
    point: Point,
    count: usize,
) -> Result<()> {
    let mut actions = vec![input::PointerAction::PointerMove {
        x: point.x,
        y: point.y,
    }];
    for _ in 0..count {
        actions.push(input::PointerAction::PointerDown { button: 0 });
        actions.push(input::PointerAction::PointerUp { button: 0 });
    }
    pointer(connection, context, actions)
}

fn wheel(
    connection: &Connection,
    context: &str,
    origin: Point,
    delta: Point,
) -> Result<()> {
    let coordinate = |value: f64| {
        value
            .round()
            .clamp(-9_007_199_254_740_991.0, 9_007_199_254_740_991.0)
            as i64
    };

    connection.post(script::Evaluate {
        expression: "globalThis.__bombadilBidi?.expectScroll()".into(),
        target: script::Target {
            context: context.to_string(),
        },
        await_promise: false,
        user_activation: false,
    })?;
    connection.send(input::PerformActions {
        context: context.to_string(),
        actions: vec![input::SourceActions::Wheel {
            id: "wheel",
            actions: vec![input::WheelAction::Scroll {
                x: coordinate(origin.x),
                y: coordinate(origin.y),
                delta_x: coordinate(delta.x),
                delta_y: coordinate(delta.y),
            }],
        }],
    })?;
    Ok(())
}

#[derive(Debug)]
pub(crate) enum UnsupportedAction {
    Key(u8),
    CrossOriginText,
}

impl std::fmt::Display for UnsupportedAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match *self {
            Self::Key(code) => match key_name(code, false) {
                Some(name) => {
                    write!(f, "cannot press {name} (code {code}) without CDP")
                }
                None => write!(f, "unknown key code {code}"),
            },
            Self::CrossOriginText => {
                write!(
                    f,
                    "cannot insert text into a cross-origin iframe without CDP"
                )
            }
        }
    }
}

impl std::error::Error for UnsupportedAction {}

fn key_value(name: &str) -> Option<&str> {
    Some(match name {
        "Backspace" => "\u{E003}",
        "Tab" => "\u{E004}",
        "Enter" => "\u{E006}",
        "Shift" => "\u{E008}",
        "Control" => "\u{E009}",
        "Alt" => "\u{E00A}",
        "Pause" => "\u{E00B}",
        "Escape" => "\u{E00C}",
        "PageUp" => "\u{E00E}",
        "PageDown" => "\u{E00F}",
        "End" => "\u{E010}",
        "Home" => "\u{E011}",
        "ArrowLeft" => "\u{E012}",
        "ArrowUp" => "\u{E013}",
        "ArrowRight" => "\u{E014}",
        "ArrowDown" => "\u{E015}",
        "Insert" => "\u{E016}",
        "Delete" => "\u{E017}",
        "F1" => "\u{E031}",
        "F2" => "\u{E032}",
        "F3" => "\u{E033}",
        "F4" => "\u{E034}",
        "F5" => "\u{E035}",
        "F6" => "\u{E036}",
        "F7" => "\u{E037}",
        "F8" => "\u{E038}",
        "F9" => "\u{E039}",
        "F10" => "\u{E03A}",
        "F11" => "\u{E03B}",
        "F12" => "\u{E03C}",
        "Meta" => "\u{E03D}",
        _ if name.chars().count() == 1 => name,
        _ => return None,
    })
}

#[hotpath::measure]
pub fn apply(
    action: &BrowserAction,
    connection: &Connection,
    context: &str,
    cdp_session: Option<&str>,
) -> Result<()> {
    let call = |function_declaration: &str,
                arguments: Vec<script::LocalValue>,
                await_promise: bool| {
        connection.send_timeout(
            script::CallFunction {
                function_declaration: function_declaration.to_string(),
                target: script::Target {
                    context: context.to_string(),
                },
                arguments,
                await_promise,
                user_activation: true,
            },
            CUSTOM_ACTION_TIMEOUT,
        )
    };
    match action {
        BrowserAction::Back => {
            connection.send_timeout(
                browsing_context::TraverseHistory {
                    context: context.to_string(),
                    delta: -1,
                },
                crate::browser::NAVIGATION_TIMEOUT,
            )?;
        }
        BrowserAction::Forward => {
            connection.send_timeout(
                browsing_context::TraverseHistory {
                    context: context.to_string(),
                    delta: 1,
                },
                crate::browser::NAVIGATION_TIMEOUT,
            )?;
        }
        BrowserAction::Reload => {
            connection.post(browsing_context::Reload {
                context: context.to_string(),
                wait: browsing_context::ReadinessState::None,
            })?;
        }
        BrowserAction::Wait => {}
        BrowserAction::Scroll { origin, delta } => {
            wheel(connection, context, *origin, *delta)?;
        }
        BrowserAction::Hover { point, .. } => {
            pointer(
                connection,
                context,
                vec![input::PointerAction::PointerMove {
                    x: point.x,
                    y: point.y,
                }],
            )?;
        }
        BrowserAction::Click { point, .. } => {
            click(connection, context, *point, 1)?;
        }
        BrowserAction::DoubleClick { point, .. } => {
            click(connection, context, *point, 2)?;
        }
        // Inserts into the focused element without key events, like a paste.
        BrowserAction::TypeText { text } => {
            if let Some(session) = cdp_session {
                connection.send(bidi::protocol::cdp::SendCommand {
                    method: "Input.insertText",
                    params: serde_json::json!({"text": text}),
                    session: session.to_owned(),
                })?;
            } else {
                let inserted = success(call(
                    "text => globalThis.__bombadilBidi.insertText(text)",
                    vec![script::LocalValue::String(text.clone())],
                    false,
                )?)?;
                if inserted["value"] == false {
                    return Err(UnsupportedAction::CrossOriginText.into());
                }
            }
        }
        BrowserAction::PressKey { code, modifiers } => {
            let name = key_name(*code, modifiers.shift)
                .ok_or(UnsupportedAction::Key(*code))?;
            let value = key_value(name);
            if let Some(session) = cdp_session
                && (value.is_none()
                    || modifiers.meta
                    || modifiers.ctrl
                    || modifiers.alt)
            {
                for event in bombadil_browser::browser::actions::key_events(
                    *code, *modifiers,
                )? {
                    connection.send(bidi::protocol::cdp::SendCommand {
                        method: "Input.dispatchKeyEvent",
                        params: serde_json::to_value(event)?,
                        session: session.to_owned(),
                    })?;
                }
                return Ok(());
            }
            let value = value.ok_or(UnsupportedAction::Key(*code))?;

            let keys = [
                (modifiers.ctrl, "Control"),
                (modifiers.alt, "Alt"),
                (modifiers.shift, "Shift"),
                (modifiers.meta, "Meta"),
            ]
            .into_iter()
            .filter(|(held, key)| *held && *key != name)
            .filter_map(|(_, key)| key_value(key))
            .chain([value]);
            let actions = keys
                .clone()
                .map(|value| input::KeyAction::KeyDown {
                    value: value.into(),
                })
                .chain(keys.rev().map(|value| input::KeyAction::KeyUp {
                    value: value.into(),
                }))
                .collect();
            connection.send(input::PerformActions {
                context: context.to_string(),
                actions: vec![input::SourceActions::Key {
                    id: "keyboard",
                    actions,
                }],
            })?;
        }
        BrowserAction::SetFileInputFiles { selector, files } => {
            let located = connection.send(browsing_context::LocateNodes {
                context: context.to_string(),
                locator: browsing_context::Locator::Css {
                    value: selector.clone(),
                },
                max_node_count: 1,
            })?;
            let element =
                located.nodes.into_iter().next().ok_or_else(|| {
                    anyhow!("element not found for selector: {selector:?}")
                })?;
            connection.send(input::SetFiles {
                context: context.to_string(),
                element,
                files: files.clone(),
            })?;
        }
        BrowserAction::MouseDrag {
            from,
            to,
            steps,
            delay_millis,
        } => {
            let steps = (*steps).max(1);
            let mut actions = vec![
                input::PointerAction::PointerMove {
                    x: from.x,
                    y: from.y,
                },
                input::PointerAction::PointerDown { button: 0 },
            ];
            for step in 1..=steps {
                let progress = f64::from(step) / f64::from(steps);
                if *delay_millis > 0 {
                    actions.push(input::PointerAction::Pause {
                        duration: *delay_millis,
                    });
                }
                actions.push(input::PointerAction::PointerMove {
                    x: from.x + (to.x - from.x) * progress,
                    y: from.y + (to.y - from.y) * progress,
                });
            }
            actions.push(input::PointerAction::PointerUp { button: 0 });
            let total = Duration::from_millis(*delay_millis)
                .saturating_mul(u32::from(steps));
            connection.send_timeout(
                input::PerformActions {
                    context: context.to_string(),
                    actions: vec![input::SourceActions::Pointer {
                        id: MOUSE,
                        actions,
                    }],
                },
                total.saturating_add(bidi::conn::RESPONSE_TIMEOUT),
            )?;
        }
        BrowserAction::SetViewport { width, height } => {
            connection.send(browsing_context::SetViewport {
                context: context.to_string(),
                viewport: browsing_context::Viewport {
                    width: *width,
                    height: *height,
                },
                device_pixel_ratio: DEVICE_PIXEL_RATIO,
            })?;
        }
        BrowserAction::Custom { name, arguments } => {
            success(call(
                "(name, args) => globalThis.__bombadilBidi.custom(name, args)",
                vec![
                    script::LocalValue::String(name.clone()),
                    script::LocalValue::String(serde_json::to_string(
                        arguments,
                    )?),
                ],
                true,
            )?)?;
        }
    }
    Ok(())
}
