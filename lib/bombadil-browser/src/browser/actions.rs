use std::hash::Hash;
use std::ops::RangeInclusive;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use bombadil::driver::{ActionTemplate, FromGeneratedAction};
use bombadil::specification::generators::{StringGenerator, range_contains};
use bombadil_schema::browser::{Fingerprint, KeyModifiers};
use cdp_protocol::cdp::browser_protocol::target::SessionId;
use cdp_protocol::cdp::browser_protocol::{dom, emulation, input, page};
use cdp_protocol::cdp::js_protocol::runtime::{
    CallArgument, CallFunctionOnParamsBuilder,
};
use serde::{Deserialize, Serialize};
use serde_json as json;

use crate::browser::screenshots::FrameControl;
use crate::geometry::Point;
use crate::js_action::JsAction;
use bombadil_browser_keys::{key_code, key_name, key_text};

#[derive(Clone, Debug)]
pub struct ActionOptions {
    pub device_scale_factor: f64,
    pub frame_control: Option<FrameControl>,
}

/// Scroll with a single wheel event.
fn mouse_wheel(
    connection: &cdp::Connection,
    session_id: &SessionId,
    options: &ActionOptions,
    origin: Point,
    delta: Point,
) -> Result<()> {
    mouse_event(
        connection,
        session_id,
        options,
        input::DispatchMouseEventParams::builder()
            .r#type(input::DispatchMouseEventType::MouseWheel)
            .x(origin.x)
            .y(origin.y)
            .delta_x(delta.x)
            .delta_y(delta.y)
            .build()
            .map_err(|err| anyhow!(err))?,
    )
}

fn mouse_event(
    connection: &cdp::Connection,
    session_id: &SessionId,
    options: &ActionOptions,
    params: input::DispatchMouseEventParams,
) -> Result<()> {
    mouse_event_wait(connection.request(params, Some(session_id))?, options)
}

/// When we do explicit frame control we request new frames until the event
/// request is finished, or its deadline passes.
fn mouse_event_wait(
    pending: cdp::PendingResponse<input::DispatchMouseEventParams>,
    options: &ActionOptions,
) -> Result<()> {
    if let Some(frame_control) = &options.frame_control {
        while Instant::now() < pending.deadline() {
            frame_control.frame()?;
            if pending
                .wait_deadline(Instant::now() + Duration::from_millis(1))
                .context("mouse event response failed")?
                .is_some()
            {
                return Ok(());
            }
        }
    }
    // Reports a timeout, unless the response arrived in time.
    pending.wait()?;
    Ok(())
}

fn mouse_click(
    connection: &cdp::Connection,
    session_id: &SessionId,
    options: &ActionOptions,
    point: Point,
    click_count: i64,
) -> Result<()> {
    let button = input::DispatchMouseEventParams::builder()
        .x(point.x)
        .y(point.y)
        .button(input::MouseButton::Left)
        .click_count(click_count);
    let press = button
        .clone()
        .r#type(input::DispatchMouseEventType::MousePressed)
        .build()
        .map_err(|err| anyhow!(err))?;
    let release = button
        .r#type(input::DispatchMouseEventType::MouseReleased)
        .build()
        .map_err(|err| anyhow!(err))?;
    // Requests are written to the socket in call order, so all three events
    // can be sent before the first response is awaited.
    let moved = connection.request(
        input::DispatchMouseEventParams::new(
            input::DispatchMouseEventType::MouseMoved,
            point.x,
            point.y,
        ),
        Some(session_id),
    )?;
    let pressed = connection.request(press, Some(session_id))?;
    let released = connection.request(release, Some(session_id))?;
    let moved = mouse_event_wait(moved, options);
    let pressed = pressed.wait();
    let released = released.wait();
    moved?;
    pressed?;
    released?;
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[cfg_attr(test, derive(stdx_derive::VariantCount))]
pub enum BrowserAction<U8 = u8, U16 = u16, U64 = u64, F64 = f64, Text = String>
{
    Back,
    Forward,
    Click {
        fingerprint: Fingerprint,
        point: Point<F64>,
    },
    DoubleClick {
        fingerprint: Fingerprint,
        point: Point<F64>,
    },
    Hover {
        fingerprint: Fingerprint,
        point: Point<F64>,
    },
    TypeText {
        text: Text,
    },
    PressKey {
        code: u8,
        #[serde(flatten)]
        modifiers: KeyModifiers,
    },
    Scroll {
        origin: Point<F64>,
        delta: Point<F64>,
    },
    Reload,
    Wait,
    SetFileInputFiles {
        selector: String,
        files: Vec<String>,
    },
    MouseDrag {
        from: Point<F64>,
        to: Point<F64>,
        steps: U8,
        delay_millis: U64,
    },
    SetViewport {
        width: U16,
        height: U16,
    },
    Custom {
        name: String,
        arguments: Vec<json::Value>,
    },
}

pub type BrowserActionTemplate = BrowserAction<
    RangeInclusive<u8>,
    RangeInclusive<u16>,
    RangeInclusive<u64>,
    RangeInclusive<f64>,
    StringGenerator,
>;

impl FromGeneratedAction for BrowserActionTemplate {
    fn from_generated(value: json::Value) -> Result<Self> {
        let js_action: JsAction = json::from_value(value)?;
        js_action.try_into()
    }
}

impl BrowserAction {
    #[hotpath::measure]
    pub fn apply(
        &self,
        connection: &cdp::Connection,
        session_id: &SessionId,
        unique_context_id: Option<String>,
        options: ActionOptions,
    ) -> Result<()> {
        match self {
            BrowserAction::Back => {
                let history = connection.send(
                    page::GetNavigationHistoryParams {},
                    Some(session_id),
                )?;
                if history.current_index == 0 {
                    bail!("can't go back from first navigation entry");
                }
                let last: page::NavigationEntry = history.entries
                    [(history.current_index - 1) as usize]
                    .clone();
                connection.send(
                    page::NavigateToHistoryEntryParams::builder()
                        .entry_id(last.id)
                        .build()
                        .map_err(|err| anyhow!(err))?,
                    Some(session_id),
                )?;
            }
            BrowserAction::Forward => {
                let history = connection.send(
                    page::GetNavigationHistoryParams {},
                    Some(session_id),
                )?;
                let next_index = (history.current_index + 1) as usize;
                if next_index >= history.entries.len() {
                    bail!("can't go forward from last navigation entry");
                }
                let next: page::NavigationEntry =
                    history.entries[next_index].clone();
                connection.send(
                    page::NavigateToHistoryEntryParams::builder()
                        .entry_id(next.id)
                        .build()
                        .map_err(|err| anyhow!(err))?,
                    Some(session_id),
                )?;
            }
            BrowserAction::Reload => {
                connection
                    .post(page::ReloadParams::default(), Some(session_id))?;
            }
            BrowserAction::Wait => {}
            BrowserAction::Scroll { origin, delta } => {
                mouse_wheel(connection, session_id, &options, *origin, *delta)?;
            }
            BrowserAction::Click { point, .. } => {
                mouse_click(connection, session_id, &options, *point, 1)?;
            }
            BrowserAction::DoubleClick { point, .. } => {
                mouse_click(connection, session_id, &options, *point, 2)?;
            }
            BrowserAction::Hover { point, .. } => {
                mouse_event(
                    connection,
                    session_id,
                    &options,
                    input::DispatchMouseEventParams::new(
                        input::DispatchMouseEventType::MouseMoved,
                        point.x,
                        point.y,
                    ),
                )?;
            }
            BrowserAction::TypeText { text } => {
                connection.send(
                    input::InsertTextParams::new(text.as_str()),
                    Some(session_id),
                )?;
            }
            BrowserAction::PressKey { code, modifiers } => {
                let (Some(physical), Some(name)) =
                    (key_code(*code), key_name(*code, modifiers.shift))
                else {
                    bail!("unknown key with code: {:?}", code);
                };
                let text = if modifiers.alt || modifiers.ctrl || modifiers.meta
                {
                    None
                } else {
                    key_text(*code, modifiers.shift)
                };
                let modifier_bits = i64::from(modifiers.alt)
                    | i64::from(modifiers.ctrl) << 1
                    | i64::from(modifiers.meta) << 2
                    | i64::from(modifiers.shift) << 3;
                let build_params = |event_type, text: Option<&str>| {
                    let mut builder = input::DispatchKeyEventParams::builder()
                        .r#type(event_type)
                        .modifiers(modifier_bits)
                        .windows_virtual_key_code(*code as i64)
                        .code(physical)
                        .key(name);
                    if let Some(text) = text {
                        builder = builder.unmodified_text(text).text(text);
                    }
                    builder.build().map_err(|err| anyhow!(err))
                };
                let key_down = connection.request(
                    build_params(
                        input::DispatchKeyEventType::RawKeyDown,
                        None,
                    )?,
                    Some(session_id),
                )?;
                let key_char = if let Some(text) = text {
                    Some(connection.request(
                        build_params(
                            input::DispatchKeyEventType::Char,
                            Some(text),
                        )?,
                        Some(session_id),
                    )?)
                } else {
                    None
                };
                let key_up = connection.request(
                    build_params(input::DispatchKeyEventType::KeyUp, None)?,
                    Some(session_id),
                )?;
                key_down.wait()?;
                if let Some(key_char) = key_char {
                    key_char.wait()?;
                }
                key_up.wait()?;
            }
            BrowserAction::SetFileInputFiles { selector, files } => {
                let document = connection.send(
                    dom::GetDocumentParams::default(),
                    Some(session_id),
                )?;
                let node = connection.send(
                    dom::QuerySelectorParams::builder()
                        .node_id(document.root.node_id)
                        .selector(selector)
                        .build()
                        .map_err(|err| anyhow!(err))?,
                    Some(session_id),
                )?;
                if node.node_id.inner() == &0 {
                    bail!("element not found for selector: {:?}", selector);
                }
                connection.send(
                    dom::SetFileInputFilesParams::builder()
                        .files(files.clone())
                        .node_id(node.node_id)
                        .build()
                        .map_err(|err| anyhow!(err))?,
                    Some(session_id),
                )?;
            }
            BrowserAction::MouseDrag {
                from,
                to,
                steps,
                delay_millis,
            } => {
                let dispatch = |event_type, point: Point, buttons: i64| {
                    input::DispatchMouseEventParams::builder()
                        .r#type(event_type)
                        .x(point.x)
                        .y(point.y)
                        .button(input::MouseButton::Left)
                        .buttons(buttons)
                        .click_count(1)
                        .build()
                        .map_err(|err| anyhow!(err))
                };
                connection.send(
                    dispatch(
                        input::DispatchMouseEventType::MousePressed,
                        *from,
                        1,
                    )?,
                    Some(session_id),
                )?;
                let delay = Duration::from_millis(*delay_millis);
                let steps = (*steps).max(1);
                for step in 1..=steps {
                    let progress = step as f64 / steps as f64;
                    let point = Point {
                        x: from.x + (to.x - from.x) * progress,
                        y: from.y + (to.y - from.y) * progress,
                    };
                    if !delay.is_zero() {
                        thread::sleep(delay);
                    }
                    mouse_event(
                        connection,
                        session_id,
                        &options,
                        dispatch(
                            input::DispatchMouseEventType::MouseMoved,
                            point,
                            1,
                        )?,
                    )?;
                }
                connection.send(
                    dispatch(
                        input::DispatchMouseEventType::MouseReleased,
                        *to,
                        0,
                    )?,
                    Some(session_id),
                )?;
            }
            BrowserAction::SetViewport { width, height } => {
                connection.send(
                    emulation::SetDeviceMetricsOverrideParams::builder()
                        .width(u32::from(*width))
                        .height(u32::from(*height))
                        .device_scale_factor(options.device_scale_factor)
                        .mobile(false)
                        .scale(1)
                        .build()
                        .map_err(|err| anyhow!(err))?,
                    Some(session_id),
                )?;
            }
            BrowserAction::Custom { name, arguments } => {
                let call = CallFunctionOnParamsBuilder::default().function_declaration(
                    r#"async (name, args) => {
                        try {
                            await __bombadilRequire('@antithesishq/bombadil').runtime.runCustomAction(name, args);
                        } catch (err) {
                            throw new Error(`Error executing custom action ${JSON.stringify(name)}(${args.join(", ")}): ${err}`);
                        }
                    }"#
                )
                    .argument(CallArgument::builder().value(json::json!(name)).build())
                    .argument(CallArgument::builder().value(arguments.clone()).build())
                    .await_promise(true)
                    .return_by_value(true)
                    .unique_context_id(unique_context_id.ok_or(anyhow!("no unique_context_id available, can't apply custom action"))?)
                .build().map_err(|err| anyhow!(err))?;
                let result = connection.send(call, Some(session_id))?;
                if let Some(exception) = result.exception_details {
                    bail!("{}", exception)
                }
            }
        };
        Ok(())
    }
}

/// Which way the deltas in a range scroll along one axis.
fn direction(delta: &RangeInclusive<f64>) -> &'static str {
    let backward = *delta.start() < 0.0;
    let forward = *delta.end() > 0.0;
    if backward && forward {
        "both"
    } else if backward {
        "backward"
    } else if forward {
        "forward"
    } else {
        "none"
    }
}

impl ActionTemplate<BrowserAction> for BrowserActionTemplate {
    fn generate<Rng: rand::TryRng + rand::RngExt>(
        &self,
        rng: &mut Rng,
    ) -> BrowserAction {
        match self {
            BrowserAction::Back => BrowserAction::Back,
            BrowserAction::Forward => BrowserAction::Forward,
            BrowserAction::Click { fingerprint, point } => {
                BrowserAction::Click {
                    fingerprint: fingerprint.clone(),
                    point: point.generate(rng),
                }
            }
            BrowserAction::DoubleClick { fingerprint, point } => {
                BrowserAction::DoubleClick {
                    fingerprint: fingerprint.clone(),
                    point: point.generate(rng),
                }
            }
            BrowserAction::Hover { fingerprint, point } => {
                BrowserAction::Hover {
                    fingerprint: fingerprint.clone(),
                    point: point.generate(rng),
                }
            }
            BrowserAction::TypeText { text } => BrowserAction::TypeText {
                text: text.generate(rng),
            },
            BrowserAction::PressKey { code, modifiers } => {
                BrowserAction::PressKey {
                    code: *code,
                    modifiers: *modifiers,
                }
            }
            BrowserAction::Scroll { origin, delta } => BrowserAction::Scroll {
                origin: origin.generate(rng),
                delta: delta.generate(rng),
            },
            BrowserAction::Reload => BrowserAction::Reload,
            BrowserAction::Wait => BrowserAction::Wait,
            BrowserAction::SetFileInputFiles { selector, files } => {
                BrowserAction::SetFileInputFiles {
                    selector: selector.clone(),
                    files: files.clone(),
                }
            }
            BrowserAction::MouseDrag {
                from,
                to,
                steps,
                delay_millis,
            } => BrowserAction::MouseDrag {
                from: from.generate(rng),
                to: to.generate(rng),
                steps: rng.random_range(steps.clone()),
                delay_millis: rng.random_range(delay_millis.clone()),
            },
            BrowserAction::SetViewport { width, height } => {
                BrowserAction::SetViewport {
                    width: rng.random_range(width.clone()),
                    height: rng.random_range(height.clone()),
                }
            }
            BrowserAction::Custom {
                name,
                arguments: options,
            } => BrowserAction::Custom {
                name: name.clone(),
                arguments: options.clone(),
            },
        }
    }

    fn accepts(&self, original: &BrowserAction) -> bool {
        match (self, original) {
            (BrowserAction::Back, BrowserAction::Back) => true,
            (BrowserAction::Forward, BrowserAction::Forward) => true,
            (
                BrowserAction::Click {
                    fingerprint: candidate_fingerprint,
                    ..
                },
                BrowserAction::Click {
                    fingerprint: original_fingerprint,
                    ..
                },
            ) => candidate_fingerprint.matches(original_fingerprint),
            (
                BrowserAction::DoubleClick {
                    fingerprint: candidate_fingerprint,
                    ..
                },
                BrowserAction::DoubleClick {
                    fingerprint: original_fingerprint,
                    ..
                },
            )
            | (
                BrowserAction::Hover {
                    fingerprint: candidate_fingerprint,
                    ..
                },
                BrowserAction::Hover {
                    fingerprint: original_fingerprint,
                    ..
                },
            ) => candidate_fingerprint.matches(original_fingerprint),
            (
                BrowserAction::TypeText { text: generator },
                BrowserAction::TypeText { text: original },
            ) => generator.accepts(original),
            (
                BrowserAction::PressKey {
                    code: code_candidate,
                    modifiers: modifiers_candidate,
                },
                BrowserAction::PressKey {
                    code: code_original,
                    modifiers: modifiers_original,
                },
            ) => {
                code_candidate == code_original
                    && modifiers_candidate == modifiers_original
            }
            (
                BrowserAction::Scroll {
                    origin: origin_candidate,
                    delta: delta_candidate,
                },
                BrowserAction::Scroll {
                    origin: origin_original,
                    delta: delta_original,
                },
            ) => {
                origin_candidate.accepts(origin_original)
                    && delta_candidate.accepts(delta_original)
            }
            (BrowserAction::Reload, BrowserAction::Reload) => true,
            (BrowserAction::Wait, BrowserAction::Wait) => true,
            (
                BrowserAction::SetFileInputFiles {
                    selector: candidate_selector,
                    ..
                },
                BrowserAction::SetFileInputFiles {
                    selector: original_selector,
                    ..
                },
            ) => candidate_selector == original_selector,
            (
                BrowserAction::MouseDrag {
                    from,
                    to,
                    steps,
                    delay_millis,
                },
                BrowserAction::MouseDrag {
                    from: original_from,
                    to: original_to,
                    steps: original_steps,
                    delay_millis: original_delay,
                },
            ) => {
                from.accepts(original_from)
                    && to.accepts(original_to)
                    && steps.contains(original_steps)
                    && delay_millis.contains(original_delay)
            }
            (
                BrowserAction::SetViewport { width, height },
                BrowserAction::SetViewport {
                    width: original_width,
                    height: original_height,
                },
            ) => {
                width.contains(original_width)
                    && height.contains(original_height)
            }
            (
                BrowserAction::Custom { name, arguments },
                BrowserAction::Custom {
                    name: original_name,
                    arguments: original_arguments,
                },
            ) => name == original_name && arguments == original_arguments,
            _ => false,
        }
    }

    fn category_hash<H: std::hash::Hasher>(&self, hasher: &mut H) {
        match self {
            BrowserAction::Back => "Back".hash(hasher),
            BrowserAction::Forward => "Forward".hash(hasher),
            BrowserAction::Click { fingerprint, .. } => {
                ("Click", fingerprint).hash(hasher);
            }
            BrowserAction::DoubleClick { fingerprint, .. } => {
                ("DoubleClick", fingerprint).hash(hasher);
            }
            BrowserAction::Hover { fingerprint, .. } => {
                ("Hover", fingerprint).hash(hasher);
            }
            BrowserAction::TypeText { text } => {
                ("TypeText", text).hash(hasher);
            }
            BrowserAction::PressKey { code, modifiers } => {
                ("PressKey", code).hash(hasher);
                // Named fields, so reordering them in `KeyModifiers` keeps
                // the keys recorded in traces.
                let KeyModifiers {
                    alt,
                    ctrl,
                    meta,
                    shift,
                } = *modifiers;
                if alt || ctrl || meta || shift {
                    (alt, ctrl, meta, shift).hash(hasher);
                }
            }
            BrowserAction::Scroll { delta, .. } => {
                // Scrolls in different directions are different actions.
                ("Scroll", direction(&delta.x), direction(&delta.y))
                    .hash(hasher);
            }
            BrowserAction::Reload => {
                "Reload".hash(hasher);
            }
            BrowserAction::Wait => {
                "Wait".hash(hasher);
            }
            BrowserAction::SetFileInputFiles { selector, .. } => {
                ("SetFileInputFiles", selector).hash(hasher);
            }
            BrowserAction::MouseDrag { .. } => {
                "MouseDrag".hash(hasher);
            }
            BrowserAction::SetViewport { width, height } => {
                ("SetViewport", width, height).hash(hasher);
            }
            BrowserAction::Custom { name, .. } => {
                ("Custom", name).hash(hasher);
            }
        }
    }

    fn contains(&self, other: &Self) -> bool {
        use BrowserAction::*;
        match (self, other) {
            (Back, Back)
            | (Forward, Forward)
            | (Reload, Reload)
            | (Wait, Wait) => true,
            (
                Click {
                    fingerprint: a,
                    point: point_a,
                },
                Click {
                    fingerprint: b,
                    point: point_b,
                },
            )
            | (
                DoubleClick {
                    fingerprint: a,
                    point: point_a,
                },
                DoubleClick {
                    fingerprint: b,
                    point: point_b,
                },
            )
            | (
                Hover {
                    fingerprint: a,
                    point: point_a,
                },
                Hover {
                    fingerprint: b,
                    point: point_b,
                },
            ) => a == b && point_a.contains(point_b),
            (TypeText { text: a }, TypeText { text: b }) => a.contains(b),
            (
                PressKey {
                    code: a,
                    modifiers: modifiers_a,
                },
                PressKey {
                    code: b,
                    modifiers: modifiers_b,
                },
            ) => a == b && modifiers_a == modifiers_b,
            (
                Scroll {
                    origin: origin_a,
                    delta: delta_a,
                },
                Scroll {
                    origin: origin_b,
                    delta: delta_b,
                },
            ) => origin_a.contains(origin_b) && delta_a.contains(delta_b),
            (
                SetFileInputFiles {
                    selector: a,
                    files: files_a,
                },
                SetFileInputFiles {
                    selector: b,
                    files: files_b,
                },
            ) => a == b && files_a == files_b,
            (
                MouseDrag {
                    from: from_a,
                    to: to_a,
                    steps: steps_a,
                    delay_millis: delay_a,
                },
                MouseDrag {
                    from: from_b,
                    to: to_b,
                    steps: steps_b,
                    delay_millis: delay_b,
                },
            ) => {
                from_a.contains(from_b)
                    && to_a.contains(to_b)
                    && range_contains(steps_a, steps_b)
                    && range_contains(delay_a, delay_b)
            }
            (
                SetViewport {
                    width: width_a,
                    height: height_a,
                },
                SetViewport {
                    width: width_b,
                    height: height_b,
                },
            ) => {
                range_contains(width_a, width_b)
                    && range_contains(height_a, height_b)
            }
            (
                Custom {
                    name: a,
                    arguments: arguments_a,
                },
                Custom {
                    name: b,
                    arguments: arguments_b,
                },
            ) => a == b && arguments_a == arguments_b,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    use bombadil::model::{
        Picked, TemplateRegistry, action_key, write_template_rows,
    };
    use bombadil::replay::{Recorded, accepting_key};
    use bombadil::specification::generators::{CharSetEntry, Regexp};
    use bombadil::tree::Tree;
    use bombadil_schema::ActionKey;
    use hegel::{
        Generator, TestCase,
        generators::{booleans, integers, text},
    };
    use rand::{SeedableRng, rngs::StdRng};

    fn small_range(tc: &TestCase, minimum: u8) -> RangeInclusive<u8> {
        let start = tc.draw(integers().min_value(minimum).max_value(100));
        let end = tc.draw(integers().min_value(start).max_value(100));
        start..=end
    }

    fn coordinate_range(tc: &TestCase) -> RangeInclusive<f64> {
        let range = small_range(tc, 0);
        f64::from(*range.start())..=f64::from(*range.end())
    }

    fn point(tc: &TestCase) -> Point<RangeInclusive<f64>> {
        Point {
            x: coordinate_range(tc),
            y: coordinate_range(tc),
        }
    }

    fn viewport_range(tc: &TestCase) -> RangeInclusive<u16> {
        let start = tc.draw(integers().min_value(1_u16).max_value(10_000));
        let end = tc.draw(integers().min_value(start).max_value(10_000));
        start..=end
    }

    fn range_within<T: hegel::generators::Integer>(
        tc: &TestCase,
        outer: &RangeInclusive<T>,
    ) -> RangeInclusive<T> {
        let bounds =
            || integers().min_value(*outer.start()).max_value(*outer.end());
        let start = tc.draw_silent(bounds());
        let end = tc.draw_silent(bounds().min_value(start));
        start..=end
    }

    /// The coordinates of generated templates are whole numbers.
    fn point_within(
        tc: &TestCase,
        outer: &Point<RangeInclusive<f64>>,
    ) -> Point<RangeInclusive<f64>> {
        let within = |outer: &RangeInclusive<f64>| {
            let range =
                range_within(tc, &(*outer.start() as u8..=*outer.end() as u8));
            f64::from(*range.start())..=f64::from(*range.end())
        };
        Point {
            x: within(&outer.x),
            y: within(&outer.y),
        }
    }

    fn narrowed(
        tc: &TestCase,
        template: &BrowserActionTemplate,
    ) -> BrowserActionTemplate {
        use BrowserAction::*;
        match template {
            Click { fingerprint, point } => Click {
                fingerprint: fingerprint.clone(),
                point: point_within(tc, point),
            },
            DoubleClick { fingerprint, point } => DoubleClick {
                fingerprint: fingerprint.clone(),
                point: point_within(tc, point),
            },
            Hover { fingerprint, point } => Hover {
                fingerprint: fingerprint.clone(),
                point: point_within(tc, point),
            },
            TypeText {
                text: StringGenerator::Text { length },
            } => TypeText {
                text: StringGenerator::Text {
                    length: range_within(tc, length),
                },
            },
            Scroll { origin, delta } => Scroll {
                origin: point_within(tc, origin),
                delta: point_within(tc, delta),
            },
            MouseDrag {
                from,
                to,
                steps,
                delay_millis,
            } => MouseDrag {
                from: point_within(tc, from),
                to: point_within(tc, to),
                steps: range_within(tc, steps),
                delay_millis: range_within(tc, delay_millis),
            },
            SetViewport { width, height } => SetViewport {
                width: range_within(tc, width),
                height: range_within(tc, height),
            },
            other => other.clone(),
        }
    }

    #[hegel::composite]
    fn action_templates(tc: &TestCase) -> Vec<BrowserActionTemplate> {
        use BrowserAction::*;

        let fingerprint = Fingerprint {
            id: Some(format!(
                "id-{}",
                tc.draw(text().alphabet("abc").max_size(8))
            )),
            tag: "button".into(),
            ..Default::default()
        };
        let length = small_range(tc, 0);
        let drag_delay = small_range(tc, 0);

        vec![
            Back,
            Forward,
            Click {
                fingerprint: fingerprint.clone(),
                point: point(tc),
            },
            DoubleClick {
                fingerprint: fingerprint.clone(),
                point: point(tc),
            },
            Hover {
                fingerprint,
                point: point(tc),
            },
            TypeText {
                text: StringGenerator::Text {
                    length: u16::from(*length.start())
                        ..=u16::from(*length.end()),
                },
            },
            PressKey {
                code: tc.draw(integers().min_value(65).max_value(90)),
                modifiers: KeyModifiers {
                    alt: tc.draw(booleans()),
                    ctrl: tc.draw(booleans()),
                    meta: tc.draw(booleans()),
                    shift: tc.draw(booleans()),
                },
            },
            Scroll {
                origin: point(tc),
                delta: point(tc),
            },
            Reload,
            Wait,
            SetFileInputFiles {
                selector: format!(
                    "input#{}",
                    tc.draw(text().alphabet("abc").min_size(1).max_size(8))
                ),
                files: vec!["/tmp/example.txt".into()],
            },
            MouseDrag {
                from: point(tc),
                to: point(tc),
                steps: small_range(tc, 1),
                delay_millis: u64::from(*drag_delay.start())
                    ..=u64::from(*drag_delay.end()),
            },
            SetViewport {
                width: viewport_range(tc),
                height: viewport_range(tc),
            },
            Custom {
                name: format!(
                    "action-{}",
                    tc.draw(text().alphabet("abc").max_size(8))
                ),
                arguments: vec![json::json!(tc.draw(text().max_size(16)))],
            },
        ]
    }

    // Replay invariant: for every valid template T and RNG state r,
    // T.accepts(&T.generate(r)) == true.
    #[hegel::test]
    fn templates_accept_their_generated_actions(tc: TestCase) {
        let seed = tc.draw(integers());
        let templates = tc.draw(action_templates().print_as_debug());
        let variants: HashSet<_> =
            templates.iter().map(std::mem::discriminant).collect();
        assert_eq!(
            variants.len(),
            BrowserActionTemplate::VARIANT_COUNT,
            "template generator must cover every BrowserAction variant"
        );
        for template in templates {
            let mut rng = StdRng::seed_from_u64(seed);
            let action = template.generate(&mut rng);
            assert!(
                template.accepts(&action),
                "template {template:?} rejected {action:?} with seed {seed}"
            );
        }
    }

    #[hegel::test]
    fn templates_accept_the_actions_of_the_templates_they_contain(
        tc: TestCase,
    ) {
        let seed = tc.draw(integers());
        let containing = tc.draw(action_templates().print_as_debug());
        let contained = if tc.draw(hegel::generators::booleans()) {
            containing
                .iter()
                .map(|template| narrowed(&tc, template))
                .collect()
        } else {
            tc.draw(action_templates().print_as_debug())
        };
        for (containing, contained) in containing.iter().zip(&contained) {
            if containing.contains(contained) {
                let action =
                    contained.generate(&mut StdRng::seed_from_u64(seed));
                assert!(
                    containing.accepts(&action),
                    "{containing:?} contains {contained:?}, action {action:?}"
                );
            }
        }
    }

    #[hegel::test]
    fn templates_contain_their_narrowings(tc: TestCase) {
        for template in tc.draw(action_templates().print_as_debug()) {
            assert!(template.contains(&template), "{template:?}");
            let narrowed = narrowed(&tc, &template);
            assert!(
                template.contains(&narrowed),
                "{template:?} does not contain {narrowed:?}"
            );
        }
    }

    #[hegel::test]
    fn templates_parse_back_from_their_json(tc: TestCase) {
        for template in tc.draw(action_templates().print_as_debug()) {
            let json = json::to_value(&template).unwrap();
            let parsed: BrowserActionTemplate = json::from_value(json).unwrap();
            assert_eq!(parsed, template);
        }
    }

    #[hegel::test]
    fn templates_reject_actions_of_other_variants(tc: TestCase) {
        let seed = tc.draw(integers());
        let templates = tc.draw(action_templates().print_as_debug());
        for template in &templates {
            let action = template.generate(&mut StdRng::seed_from_u64(seed));
            for other in &templates {
                if std::mem::discriminant(other)
                    != std::mem::discriminant(template)
                {
                    assert!(
                        !other.accepts(&action),
                        "template {other:?}, action {action:?}, seed {seed}"
                    );
                }
            }
        }
    }

    fn template_table(templates: Vec<BrowserActionTemplate>) -> String {
        let tree = Tree::Branch {
            branches: templates
                .into_iter()
                .map(|value| (1, Tree::Leaf { value }))
                .collect(),
        };
        let (registry, rows_new) = TemplateRegistry::with_channel();
        registry.record(&tree.leaves()).unwrap();
        registry.close();
        let mut table = vec![];
        write_template_rows(rows_new, &mut table).unwrap();
        String::from_utf8(table).unwrap()
    }

    #[hegel::test]
    fn template_table_rows_parse_back_to_their_templates(tc: TestCase) {
        #[derive(Debug, PartialEq, Deserialize)]
        struct Row {
            key: ActionKey,
            template: BrowserActionTemplate,
        }

        let templates = tc.draw(action_templates().print_as_debug());
        let rows: Vec<Row> = template_table(templates.clone())
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let expected: Vec<Row> = templates
            .into_iter()
            .map(|template| Row {
                key: action_key(&template),
                template,
            })
            .collect();
        assert_eq!(rows, expected);
    }

    #[test]
    fn template_table_lines() {
        use BrowserAction::*;

        let point = Point {
            x: 1.0..=2.0,
            y: 3.0..=4.0,
        };
        insta::assert_snapshot!(template_table(vec![
            Back,
            Click {
                fingerprint: Fingerprint {
                    id: Some("save".into()),
                    tag: "button".into(),
                    ..Default::default()
                },
                point,
            },
            TypeText {
                text: StringGenerator::Text { length: 0..=8 },
            },
            SetViewport {
                width: 320..=1920,
                height: 240..=1080,
            },
        ]), @r#"
        {"key":"60e839e3a8241847","template":"Back"}
        {"key":"31d8046783c7bb7e","template":{"Click":{"fingerprint":{"id":"save","tag":"button"},"point":{"x":{"start":1.0,"end":2.0},"y":{"start":3.0,"end":4.0}}}}}
        {"key":"2b79694c55667d99","template":{"TypeText":{"text":{"Text":{"length":{"start":0,"end":8}}}}}}
        {"key":"f0b94cef879752ec","template":{"SetViewport":{"width":{"start":320,"end":1920},"height":{"start":240,"end":1080}}}}
        "#);
    }

    /// [`action_templates`] plus templates that overlap them, shuffled:
    /// click and hover twins with a matching fingerprint, wider viewports,
    /// and text generators that accept each other's output.
    #[hegel::composite]
    fn action_templates_with_overlaps(
        tc: &TestCase,
    ) -> Vec<BrowserActionTemplate> {
        use BrowserAction::*;

        let mut templates = tc.draw_silent(action_templates());
        let twin = |fingerprint: &Fingerprint| Fingerprint {
            text_content: Some("twin".into()),
            ..fingerprint.clone()
        };
        let widened = |range: &RangeInclusive<u16>| {
            range.start().saturating_sub(1)..=range.end().saturating_add(1)
        };
        let letters = |last: char| {
            CharSetEntry::Range(
                (u32::from('a')..=u32::from(last)).try_into().unwrap(),
            )
        };
        let overlapping: Vec<BrowserActionTemplate> = templates
            .iter()
            .flat_map(|template| match template {
                Click { fingerprint, point } => vec![Click {
                    fingerprint: twin(fingerprint),
                    point: point.clone(),
                }],
                DoubleClick { fingerprint, point } => vec![DoubleClick {
                    fingerprint: twin(fingerprint),
                    point: point.clone(),
                }],
                Hover { fingerprint, point } => vec![Hover {
                    fingerprint: twin(fingerprint),
                    point: point.clone(),
                }],
                TypeText { .. } => [
                    // Accepts everything the others generate.
                    StringGenerator::Text { length: 0..=1000 },
                    StringGenerator::Email,
                    StringGenerator::Regexp {
                        regexp: Regexp("[a-c]{1,3}".into()),
                    },
                    StringGenerator::CharSet {
                        entries: vec![letters('c')],
                    },
                    StringGenerator::CharSet {
                        entries: vec![
                            letters('z'),
                            CharSetEntry::Literal("ab".into()),
                        ],
                    },
                ]
                .into_iter()
                .map(|text| TypeText { text })
                .collect(),
                SetViewport { width, height } => vec![SetViewport {
                    width: widened(width),
                    height: widened(height),
                }],
                _ => vec![],
            })
            .collect();
        templates.extend(overlapping);
        for last in (1..templates.len()).rev() {
            let other = tc.draw_silent(integers::<usize>().max_value(last));
            templates.swap(last, other);
        }
        templates
    }

    #[hegel::test]
    fn replayed_action_is_credited_to_the_template_that_generated_it(
        tc: TestCase,
    ) {
        let seed = tc.draw(integers());
        let templates =
            tc.draw(action_templates_with_overlaps().print_as_debug());
        let tree = Tree::Branch {
            branches: templates
                .iter()
                .map(|template| {
                    (
                        1,
                        Tree::Leaf {
                            value: template.clone(),
                        },
                    )
                })
                .collect(),
        };
        let leaves = tree.leaves();
        for template in &templates {
            let picked =
                Picked::generate(template, &mut StdRng::seed_from_u64(seed));
            // What a trace would hold for this step.
            let recorded = Recorded {
                action: picked.action,
                template: Some(picked.template),
                waited: None,
            };
            assert_eq!(
                accepting_key(&leaves, &recorded),
                Some(action_key(template)),
                "{recorded:?} generated by {template:?}"
            );
        }
    }

    #[test]
    fn press_key_templates_reject_other_modifiers() {
        fn press_m<U8, U16, U64, F64, Text>(
            modifiers: KeyModifiers,
        ) -> BrowserAction<U8, U16, U64, F64, Text> {
            BrowserAction::PressKey {
                code: 77,
                modifiers,
            }
        }
        let none = KeyModifiers::default();
        let plain: BrowserActionTemplate = press_m(none);
        for modifiers in [
            KeyModifiers { alt: true, ..none },
            KeyModifiers { ctrl: true, ..none },
            KeyModifiers { meta: true, ..none },
            KeyModifiers {
                shift: true,
                ..none
            },
        ] {
            let modified: BrowserActionTemplate = press_m(modifiers);
            assert!(!plain.accepts(&press_m(modifiers)), "{modifiers:?}");
            assert!(!modified.accepts(&press_m(none)), "{modifiers:?}");
            assert!(!plain.contains(&modified), "{modifiers:?}");
            assert!(!modified.contains(&plain), "{modifiers:?}");
        }
    }

    /// Template tables and weights files store templates, so a key without
    /// modifiers keeps the JSON it had before they existed.
    #[test]
    fn press_key_templates_keep_their_json() {
        let plain: BrowserActionTemplate =
            json::from_str(r#"{"PressKey":{"code":13}}"#).unwrap();
        assert_eq!(
            plain,
            BrowserAction::PressKey {
                code: 13,
                modifiers: KeyModifiers::default(),
            }
        );
        let ctrl_shift: BrowserActionTemplate = BrowserAction::PressKey {
            code: 77,
            modifiers: KeyModifiers {
                ctrl: true,
                shift: true,
                ..KeyModifiers::default()
            },
        };
        assert_eq!(
            json::to_string(&ctrl_shift).unwrap(),
            r#"{"PressKey":{"code":77,"ctrl":true,"shift":true}}"#
        );
    }

    /// Keys are recorded in traces, so a change here invalidates them.
    #[test]
    fn action_keys_are_pinned() {
        use BrowserAction::*;

        let fingerprint = Fingerprint {
            id: Some("submit".into()),
            tag: "button".into(),
            ..Default::default()
        };
        let point = Point {
            x: 0.0..=10.0,
            y: 0.0..=10.0,
        };
        let templates: Vec<BrowserActionTemplate> = vec![
            Back,
            Forward,
            Click {
                fingerprint: fingerprint.clone(),
                point: point.clone(),
            },
            DoubleClick {
                fingerprint: fingerprint.clone(),
                point: point.clone(),
            },
            Hover {
                fingerprint,
                point: point.clone(),
            },
            TypeText {
                text: StringGenerator::Text { length: 1..=8 },
            },
            TypeText {
                text: StringGenerator::Email,
            },
            PressKey {
                code: 13,
                modifiers: KeyModifiers::default(),
            },
            PressKey {
                code: 77,
                modifiers: KeyModifiers {
                    alt: true,
                    ..KeyModifiers::default()
                },
            },
            PressKey {
                code: 77,
                modifiers: KeyModifiers {
                    ctrl: true,
                    ..KeyModifiers::default()
                },
            },
            PressKey {
                code: 77,
                modifiers: KeyModifiers {
                    meta: true,
                    ..KeyModifiers::default()
                },
            },
            PressKey {
                code: 77,
                modifiers: KeyModifiers {
                    shift: true,
                    ..KeyModifiers::default()
                },
            },
            Scroll {
                origin: point.clone(),
                delta: Point {
                    x: 0.0..=0.0,
                    y: -200.0..=-100.0,
                },
            },
            Scroll {
                origin: point.clone(),
                delta: Point {
                    x: 0.0..=0.0,
                    y: 100.0..=200.0,
                },
            },
            Scroll {
                origin: point.clone(),
                delta: Point {
                    x: -200.0..=-100.0,
                    y: 0.0..=0.0,
                },
            },
            Scroll {
                origin: point.clone(),
                delta: Point {
                    x: 100.0..=200.0,
                    y: 0.0..=0.0,
                },
            },
            Reload,
            Wait,
            SetFileInputFiles {
                selector: "input#file".into(),
                files: vec!["/tmp/example.txt".into()],
            },
            MouseDrag {
                from: point.clone(),
                to: point,
                steps: 1..=5,
                delay_millis: 0..=10,
            },
            SetViewport {
                width: 320..=1920,
                height: 240..=1080,
            },
            Custom {
                name: "login".into(),
                arguments: vec![],
            },
        ];
        let keys: Vec<String> = templates
            .iter()
            .map(|template| {
                let name = format!("{template:?}");
                let name = name.split([' ', '{']).next().unwrap_or_default();
                format!("{name} {}", bombadil::model::action_key(template))
            })
            .collect();
        insta::assert_snapshot!(keys.join("\n"), @"
        Back 60e839e3a8241847
        Forward db87399e7f8d9fdf
        Click 72474e52f53e216f
        DoubleClick d1d66493adc47ad6
        Hover e7f01d4949383311
        TypeText 9432d62189972886
        TypeText 70ea82526866c7ea
        PressKey c93bc450d62fd98b
        PressKey 7e68b3c18692f66a
        PressKey 15b9e4c9d7e0b450
        PressKey 1e5ff9c9dcc5cfd2
        PressKey 1e635ec9dcc8b148
        Scroll cdee8087f109c7d2
        Scroll 9425dc150ef7ab26
        Scroll 45059a51f4d853dc
        Scroll 570d54fe23a67ab6
        Reload 5baacf2d68f01b69
        Wait 7a8f94b3770568cd
        SetFileInputFiles 13c1eaddc053ff99
        MouseDrag f2b58b3b656817cb
        SetViewport f0b94cef879752ec
        Custom 1a6b8b2d9c57359d
        ");
    }
}
