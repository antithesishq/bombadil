use std::time::Duration;

use anyhow::{Result, anyhow, bail};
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

/// Typing scrolls the text field's content into view when it is outside the
/// viewport, which inserting text from a script does not.
const INSERT_TEXT_FUNCTION: &str = r#"(text) => {
    document.execCommand("insertText", false, text);
    const field = document.activeElement;
    if (!(field instanceof HTMLInputElement
        || field instanceof HTMLTextAreaElement)) return;
    const box = field.getBoundingClientRect();
    const style = getComputedStyle(field);
    const top = box.top
        + parseFloat(style.borderTopWidth) + parseFloat(style.paddingTop);
    const bottom = box.bottom
        - parseFloat(style.borderBottomWidth) - parseFloat(style.paddingBottom);
    // The caret is as tall as the font and centered in the field.
    const canvas = document.createElement("canvas").getContext("2d");
    canvas.font = style.font;
    const metrics = canvas.measureText("");
    const caret =
        metrics.fontBoundingBoxAscent + metrics.fontBoundingBoxDescent;
    const inset = Math.max(0, (bottom - top - caret) / 2);
    if (top + inset < 0) {
        window.scrollBy(0, Math.floor(top + inset));
    } else if (bottom - inset > window.innerHeight) {
        window.scrollBy(0, Math.floor(bottom - inset - window.innerHeight));
    }
}"#;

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
    delta_y: f64,
) -> Result<()> {
    connection.send(input::PerformActions {
        context: context.to_string(),
        actions: vec![input::SourceActions::Wheel {
            id: "wheel",
            actions: vec![input::WheelAction::Scroll {
                x: origin.x as i64,
                y: origin.y as i64,
                delta_x: 0,
                delta_y: delta_y as i64,
            }],
        }],
    })?;
    Ok(())
}

/// WebDriver's code point for a key that produces no text.
fn key_value(name: &str) -> Option<&'static str> {
    Some(match name {
        "Backspace" => "\u{E003}",
        "Tab" => "\u{E004}",
        "Enter" => "\u{E007}",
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
        _ => return None,
    })
}

#[hotpath::measure]
pub fn apply(
    action: &BrowserAction,
    connection: &Connection,
    context: &str,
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
                serialization_options: None,
                user_activation: true,
            },
            CUSTOM_ACTION_TIMEOUT,
        )
    };
    match action {
        BrowserAction::Back => {
            connection.send(browsing_context::TraverseHistory {
                context: context.to_string(),
                delta: -1,
            })?;
        }
        BrowserAction::Forward => {
            connection.send(browsing_context::TraverseHistory {
                context: context.to_string(),
                delta: 1,
            })?;
        }
        BrowserAction::Reload => {
            connection.post(browsing_context::Reload {
                context: context.to_string(),
                wait: browsing_context::ReadinessState::None,
            })?;
        }
        BrowserAction::Wait => {}
        BrowserAction::ScrollUp { origin, distance } => {
            wheel(connection, context, *origin, -distance)?;
        }
        BrowserAction::ScrollDown { origin, distance } => {
            wheel(connection, context, *origin, *distance)?;
        }
        BrowserAction::Click { point, .. } => {
            click(connection, context, *point, 1)?;
        }
        BrowserAction::DoubleClick { point, .. } => {
            click(connection, context, *point, 2)?;
        }
        // Inserts into the focused element without key events, like a paste.
        BrowserAction::TypeText { text } => {
            success(call(
                INSERT_TEXT_FUNCTION,
                vec![script::LocalValue::String(text.clone())],
                false,
            )?)?;
        }
        BrowserAction::PressKey { code } => {
            let Some(name) = key_name(*code) else {
                bail!("unknown key with code: {code:?}");
            };
            let value = match key_value(name) {
                Some(value) => value,
                None if name.chars().count() == 1 => name,
                None => bail!("key {name:?} is not supported over BiDi"),
            };
            connection.send(input::PerformActions {
                context: context.to_string(),
                actions: vec![input::SourceActions::Key {
                    id: "keyboard",
                    actions: vec![
                        input::KeyAction::KeyDown {
                            value: value.to_string(),
                        },
                        input::KeyAction::KeyUp {
                            value: value.to_string(),
                        },
                    ],
                }],
            })?;
        }
        BrowserAction::SetFileInputFiles { selector, files } => {
            let located = connection.send(browsing_context::LocateNodes {
                context: context.to_string(),
                locator: browsing_context::Locator::Css {
                    value: selector.clone(),
                },
                max_node_count: Some(1),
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
                viewport: Some(browsing_context::Viewport {
                    width: u32::from(*width),
                    height: u32::from(*height),
                }),
                device_pixel_ratio: Some(DEVICE_PIXEL_RATIO),
            })?;
        }
        BrowserAction::Custom { name, arguments } => {
            success(call(
                r#"async (name, args) => {
                    args = JSON.parse(args);
                    try {
                        await __bombadilRequire('@antithesishq/bombadil').runtime.runCustomAction(name, args);
                    } catch (err) {
                        throw new Error(`Error executing custom action ${JSON.stringify(name)}(${args.join(", ")}): ${err}`);
                    }
                }"#,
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
