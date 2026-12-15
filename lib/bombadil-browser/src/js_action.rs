use std::convert::TryInto;
use std::ops::RangeInclusive;

use anyhow::ensure;
use bombadil::specification::js::{JsRange, JsStringGenerator};
use bombadil_schema::{
    Rect,
    browser::{Fingerprint, KeyModifiers},
};
use serde::{Deserialize, Serialize};
use serde_json as json;

use crate::browser::actions::{BrowserAction, BrowserActionTemplate};
use crate::geometry::Point;

/// TypeScript-friendly action representation with camelCase and f64 for numbers.
/// This matches the JSON that comes from the JavaScript specification layer.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum JsAction<Text = JsStringGenerator> {
    Back,
    Forward,
    #[serde(rename_all = "camelCase")]
    Click {
        fingerprint: JsFingerprint,
        point: JsPoint,
    },
    #[serde(rename_all = "camelCase")]
    DoubleClick {
        fingerprint: JsFingerprint,
        point: JsPoint,
        #[deprecated]
        #[serde(skip_serializing_if = "Option::is_none")]
        delay_millis: Option<JsRange>,
    },
    #[serde(rename_all = "camelCase")]
    Hover {
        fingerprint: JsFingerprint,
        point: JsPoint,
    },
    #[serde(rename_all = "camelCase")]
    TypeText {
        text: Text,
        #[deprecated]
        #[serde(skip_serializing_if = "Option::is_none")]
        delay_millis: Option<JsRange>,
    },
    PressKey(JsPressKey),
    #[serde(rename_all = "camelCase")]
    Scroll {
        origin: JsPoint,
        delta: JsPoint,
    },
    /// Use `Scroll`.
    #[serde(rename_all = "camelCase")]
    ScrollUp {
        origin: JsPoint,
        distance: JsRange,
    },
    /// Use `Scroll`.
    #[serde(rename_all = "camelCase")]
    ScrollDown {
        origin: JsPoint,
        distance: JsRange,
    },
    Reload,
    Wait,
    #[serde(rename_all = "camelCase")]
    SetFileInputFiles {
        selector: String,
        files: Vec<String>,
    },
    #[serde(rename_all = "camelCase")]
    MouseDrag {
        from: JsPoint,
        to: JsPoint,
        steps: JsRange,
        delay_millis: JsRange,
    },
    #[serde(rename_all = "camelCase")]
    SetViewport {
        width: JsRange,
        height: JsRange,
    },
    Custom {
        name: String,
        // Must be named "args" and not "arguments" due to JS keyword.
        args: Vec<json::Value>,
    },
}

impl TryInto<BrowserActionTemplate> for JsAction {
    type Error = anyhow::Error;

    fn try_into(self) -> Result<BrowserActionTemplate, Self::Error> {
        use anyhow::bail;

        Ok(match self {
            JsAction::Back => BrowserAction::Back,
            JsAction::Forward => BrowserAction::Forward,
            JsAction::Reload => BrowserAction::Reload,
            JsAction::Click { fingerprint, point } => BrowserAction::Click {
                fingerprint: fingerprint.try_into()?,
                point: point.try_into()?,
            },
            JsAction::DoubleClick {
                fingerprint,
                point,
                #[allow(deprecated)]
                delay_millis,
            } => {
                if delay_millis.is_some() {
                    log::warn!(
                        "`delay_millis` on a `DoubleClick` action is deprecated and has no effect, and will be removed in a future version"
                    );
                }
                BrowserAction::DoubleClick {
                    fingerprint: fingerprint.try_into()?,
                    point: point.try_into()?,
                }
            }
            JsAction::Hover { fingerprint, point } => BrowserAction::Hover {
                fingerprint: fingerprint.try_into()?,
                point: point.try_into()?,
            },
            JsAction::TypeText {
                text,
                #[allow(deprecated)]
                delay_millis,
            } => {
                if delay_millis.is_some() {
                    log::warn!(
                        "`delay_millis` on a `TypeText` action is deprecated and has no effect, and will be removed in a future version"
                    );
                }
                BrowserAction::TypeText {
                    text: text.try_into()?,
                }
            }
            JsAction::PressKey(JsPressKey {
                code,
                alt,
                ctrl,
                meta,
                shift,
            }) => {
                if !code.is_finite()
                    || !(0.0..=255.0).contains(&code)
                    || code.fract() != 0.0
                {
                    bail!(
                        "code must be an integer between 0 and 255, got {}",
                        code
                    );
                }
                BrowserAction::PressKey {
                    code: code as u8,
                    modifiers: KeyModifiers {
                        alt,
                        ctrl,
                        meta,
                        shift,
                    },
                }
            }
            JsAction::Scroll { origin, delta } => BrowserAction::Scroll {
                origin: origin.try_into()?,
                delta: Point {
                    x: delta_range(delta.x)?,
                    y: delta_range(delta.y)?,
                },
            },
            JsAction::ScrollUp { origin, distance } => {
                log::warn!(
                    "the `ScrollUp` action is deprecated and will be removed in a future version, use `Scroll` with a negative `delta.y`"
                );
                let distance: RangeInclusive<f64> = distance.try_into()?;
                BrowserAction::Scroll {
                    origin: origin.try_into()?,
                    delta: Point {
                        x: 0.0..=0.0,
                        y: -distance.end()..=-distance.start(),
                    },
                }
            }
            JsAction::ScrollDown { origin, distance } => {
                log::warn!(
                    "the `ScrollDown` action is deprecated and will be removed in a future version, use `Scroll` with a positive `delta.y`"
                );
                BrowserAction::Scroll {
                    origin: origin.try_into()?,
                    delta: Point {
                        x: 0.0..=0.0,
                        y: distance.try_into()?,
                    },
                }
            }
            JsAction::Wait => BrowserAction::Wait,
            JsAction::SetFileInputFiles { selector, files } => {
                BrowserAction::SetFileInputFiles { selector, files }
            }
            JsAction::MouseDrag {
                from,
                to,
                steps,
                delay_millis,
            } => {
                let steps: RangeInclusive<u8> = steps.try_into()?;
                ensure!(
                    *steps.start() > 0,
                    "steps start must be greater than 0, got {:?}",
                    steps
                );
                let delay_millis: RangeInclusive<u64> =
                    delay_millis.try_into()?;
                ensure!(
                    *delay_millis.end() <= 1000,
                    "delayMillis end must be at most 1000, got {:?}",
                    delay_millis
                );
                BrowserAction::MouseDrag {
                    from: from.try_into()?,
                    to: to.try_into()?,
                    steps,
                    delay_millis,
                }
            }
            JsAction::SetViewport { width, height } => {
                let width: RangeInclusive<u16> = width.try_into()?;
                let height: RangeInclusive<u16> = height.try_into()?;
                for (name, value) in [("width", &width), ("height", &height)] {
                    if *value.start() == 0 || *value.end() > 10000 {
                        bail!(
                            "{} must be an integer range within 1..=10000, got {:?}",
                            name,
                            value
                        );
                    }
                }
                BrowserAction::SetViewport { width, height }
            }
            JsAction::Custom {
                name,
                args: arguments,
            } => BrowserAction::Custom { name, arguments },
        })
    }
}

/// The spec-facing `PressKey` input. Kept separate from the trace schema's
/// `KeyModifiers` so the JS API and the trace format can change independently,
/// and strict so a misspelled modifier is an error rather than a plain key.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct JsPressKey {
    code: f64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    alt: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ctrl: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    meta: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    shift: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct JsFingerprint {
    // Universal strong identifiers
    test_id: Option<String>,
    id: Option<String>,
    role: Option<String>,
    accessible_name: Option<String>,
    tag: String,

    // Type-specific weak identifiers
    href: Option<String>,
    name_attr: Option<String>,
    placeholder: Option<String>,
    input_type: Option<String>,

    // Fallbacks
    text_content: Option<String>,
    structural_path: Option<String>,
}

impl From<&Fingerprint> for JsFingerprint {
    fn from(fingerprint: &Fingerprint) -> Self {
        JsFingerprint {
            test_id: fingerprint.test_id.clone(),
            id: fingerprint.id.clone(),
            role: fingerprint.role.clone(),
            accessible_name: fingerprint.accessible_name.clone(),
            tag: fingerprint.tag.clone(),
            href: fingerprint.href.clone(),
            name_attr: fingerprint.name_attr.clone(),
            placeholder: fingerprint.placeholder.clone(),
            input_type: fingerprint.input_type.clone(),
            text_content: fingerprint.text_content.clone(),
            structural_path: fingerprint.structural_path.clone(),
        }
    }
}

impl From<&BrowserAction> for JsAction<String> {
    fn from(action: &BrowserAction) -> Self {
        match action {
            BrowserAction::Back => JsAction::Back,
            BrowserAction::Forward => JsAction::Forward,
            BrowserAction::Click { fingerprint, point } => JsAction::Click {
                fingerprint: fingerprint.into(),
                point: point.into(),
            },
            BrowserAction::DoubleClick { fingerprint, point } =>
            {
                #[allow(deprecated)]
                JsAction::DoubleClick {
                    fingerprint: fingerprint.into(),
                    point: point.into(),
                    delay_millis: None,
                }
            }
            BrowserAction::Hover { fingerprint, point } => JsAction::Hover {
                fingerprint: fingerprint.into(),
                point: point.into(),
            },
            BrowserAction::TypeText { text } =>
            {
                #[allow(deprecated)]
                JsAction::TypeText {
                    text: text.clone(),
                    delay_millis: None,
                }
            }
            BrowserAction::PressKey { code, modifiers } => {
                JsAction::PressKey(JsPressKey {
                    code: f64::from(*code),
                    alt: modifiers.alt,
                    ctrl: modifiers.ctrl,
                    meta: modifiers.meta,
                    shift: modifiers.shift,
                })
            }
            BrowserAction::Scroll { origin, delta } => JsAction::Scroll {
                origin: origin.into(),
                delta: delta.into(),
            },
            BrowserAction::Reload => JsAction::Reload,
            BrowserAction::Wait => JsAction::Wait,
            BrowserAction::SetFileInputFiles { selector, files } => {
                JsAction::SetFileInputFiles {
                    selector: selector.clone(),
                    files: files.clone(),
                }
            }
            BrowserAction::MouseDrag {
                from,
                to,
                steps,
                delay_millis,
            } => JsAction::MouseDrag {
                from: from.into(),
                to: to.into(),
                steps: JsRange::Fixed(f64::from(*steps)),
                delay_millis: JsRange::Fixed(*delay_millis as f64),
            },
            BrowserAction::SetViewport { width, height } => {
                JsAction::SetViewport {
                    width: JsRange::Fixed(f64::from(*width)),
                    height: JsRange::Fixed(f64::from(*height)),
                }
            }
            BrowserAction::Custom { name, arguments } => JsAction::Custom {
                name: name.clone(),
                args: arguments.clone(),
            },
        }
    }
}

impl TryInto<Fingerprint> for JsFingerprint {
    type Error = anyhow::Error;

    fn try_into(self) -> Result<Fingerprint, Self::Error> {
        use anyhow::ensure;
        if self.structural_path.is_some() {
            let error_message = "structural_path must not be included when other fingerprint values are present";
            ensure!(self.test_id.is_none(), error_message);
            ensure!(self.id.is_none(), error_message);
            ensure!(self.role.is_none(), error_message);
            ensure!(self.accessible_name.is_none(), error_message);
            ensure!(self.href.is_none(), error_message);
            ensure!(self.name_attr.is_none(), error_message);
            ensure!(self.placeholder.is_none(), error_message);
            ensure!(self.input_type.is_none(), error_message);
            ensure!(self.text_content.is_none(), error_message);
        }
        Ok(Fingerprint {
            test_id: self.test_id.clone(),
            id: self.id.clone(),
            role: self.role.clone(),
            accessible_name: self.accessible_name.clone(),
            tag: self.tag.clone(),
            href: self.href.clone(),
            name_attr: self.name_attr.clone(),
            placeholder: self.placeholder.clone(),
            input_type: self.input_type.clone(),
            text_content: self.text_content.clone(),
            structural_path: self.structural_path.clone(),
        })
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
struct JsRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl TryFrom<JsRect> for Rect {
    type Error = anyhow::Error;

    fn try_from(value: JsRect) -> Result<Self, Self::Error> {
        use anyhow::ensure;

        ensure!(value.x.is_normal());
        ensure!(value.y.is_normal());
        ensure!(value.width.is_normal());
        ensure!(value.height.is_normal());
        ensure!(
            !value.width.is_sign_negative(),
            "width must be non-negative"
        );
        ensure!(
            !value.height.is_sign_negative(),
            "height must be non-negative"
        );
        ensure!(value.width.fract() != 0.0, "width must be an integer");
        ensure!(value.height.fract() != 0.0, "height must be an integer");

        Ok(Rect {
            x: value.x,
            y: value.y,
            width: value.width,
            height: value.height,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JsPoint {
    pub x: JsRange,
    pub y: JsRange,
}

impl From<&Point> for JsPoint {
    fn from(point: &Point) -> Self {
        JsPoint {
            x: JsRange::Fixed(point.x),
            y: JsRange::Fixed(point.y),
        }
    }
}

impl TryFrom<JsPoint> for Point<RangeInclusive<f64>> {
    type Error = anyhow::Error;

    fn try_from(value: JsPoint) -> Result<Self, Self::Error> {
        Ok(Point {
            x: value.x.try_into()?,
            y: value.y.try_into()?,
        })
    }
}

/// Like the other ranges, except that a delta can be negative.
fn delta_range(range: JsRange) -> anyhow::Result<RangeInclusive<f64>> {
    let (start, end) = match range {
        JsRange::Fixed(delta) => (delta, delta),
        JsRange::Range(range) => range,
    };
    ensure!(
        start.is_finite() && end.is_finite(),
        "delta has to be a finite number"
    );
    ensure!(
        start <= end,
        "low part must be less than or equal to high part of delta"
    );
    Ok(start..=end)
}

#[cfg(test)]
mod tests {
    use anyhow::Result;
    use hegel::{
        Generator, TestCase,
        generators::{
            FloatGenerator, booleans, floats, integers, optional, sampled_from,
            text,
        },
    };

    use crate::browser::actions::BrowserAction;

    use super::*;

    type PointTemplate = Point<RangeInclusive<f64>>;

    type JsPointerAction = fn(JsFingerprint, JsPoint) -> JsAction;
    type PointerTemplate =
        fn(Fingerprint, PointTemplate) -> BrowserActionTemplate;

    const POINTER_ACTIONS: [(JsPointerAction, PointerTemplate); 3] = [
        (
            |fingerprint, point| JsAction::Click { fingerprint, point },
            |fingerprint, point| BrowserAction::Click { fingerprint, point },
        ),
        (
            |fingerprint, point| {
                #[allow(deprecated)]
                JsAction::DoubleClick {
                    fingerprint,
                    point,
                    delay_millis: None,
                }
            },
            |fingerprint, point| BrowserAction::DoubleClick {
                fingerprint,
                point,
            },
        ),
        (
            |fingerprint, point| JsAction::Hover { fingerprint, point },
            |fingerprint, point| BrowserAction::Hover { fingerprint, point },
        ),
    ];

    fn js_fingerprint(
        tag: String,
        identifiers: [Option<String>; 9],
        structural_path: Option<String>,
    ) -> JsFingerprint {
        let [
            test_id,
            id,
            role,
            accessible_name,
            href,
            name_attr,
            placeholder,
            input_type,
            text_content,
        ] = identifiers;
        JsFingerprint {
            test_id,
            id,
            role,
            accessible_name,
            tag,
            href,
            name_attr,
            placeholder,
            input_type,
            text_content,
            structural_path,
        }
    }

    #[hegel::composite]
    fn js_fingerprints(tc: &TestCase) -> JsFingerprint {
        let tag = tc.draw(text());
        if tc.draw(booleans()) {
            js_fingerprint(tag, Default::default(), Some(tc.draw(text())))
        } else {
            let identifiers =
                std::array::from_fn(|_| tc.draw(optional(text())));
            js_fingerprint(tag, identifiers, None)
        }
    }

    fn coordinates() -> FloatGenerator<f64> {
        floats::<f64>()
            .min_value(0.0)
            .allow_nan(false)
            .allow_infinity(false)
    }

    #[hegel::composite]
    fn coordinate_ranges(tc: &TestCase) -> RangeInclusive<f64> {
        let start = tc.draw(coordinates());
        let end = tc.draw(coordinates().min_value(start));
        start..=end
    }

    fn js_range(tc: &TestCase, range: &RangeInclusive<f64>) -> JsRange {
        if range.start() == range.end() && tc.draw(booleans()) {
            JsRange::Fixed(*range.start())
        } else {
            JsRange::Range((*range.start(), *range.end()))
        }
    }

    #[hegel::composite]
    fn js_ranges_invalid(tc: &TestCase) -> JsRange {
        let valid = tc.draw(coordinates());
        let invalid = if tc.draw(booleans()) {
            tc.draw(sampled_from(vec![
                f64::NAN,
                f64::INFINITY,
                f64::NEG_INFINITY,
            ]))
        } else {
            tc.draw(
                floats::<f64>()
                    .max_value(-f64::MIN_POSITIVE)
                    .allow_nan(false),
            )
        };
        match tc.draw(integers::<u8>().max_value(3)) {
            0 => JsRange::Fixed(invalid),
            1 => JsRange::Range((invalid, valid)),
            2 => JsRange::Range((valid, invalid)),
            _ => {
                let low = tc.draw(coordinates().max_value(1e9));
                let gap =
                    tc.draw(floats::<f64>().min_value(1.0).max_value(1e9));
                JsRange::Range((low + gap, low))
            }
        }
    }

    #[hegel::test]
    fn pointer_actions_keep_their_fingerprint_and_point(tc: TestCase) {
        let js_fingerprint = tc.draw(js_fingerprints().print_as_debug());
        let fingerprint = Fingerprint {
            test_id: js_fingerprint.test_id.clone(),
            id: js_fingerprint.id.clone(),
            role: js_fingerprint.role.clone(),
            accessible_name: js_fingerprint.accessible_name.clone(),
            tag: js_fingerprint.tag.clone(),
            href: js_fingerprint.href.clone(),
            name_attr: js_fingerprint.name_attr.clone(),
            placeholder: js_fingerprint.placeholder.clone(),
            input_type: js_fingerprint.input_type.clone(),
            text_content: js_fingerprint.text_content.clone(),
            structural_path: js_fingerprint.structural_path.clone(),
        };
        let point = Point {
            x: tc.draw(coordinate_ranges()),
            y: tc.draw(coordinate_ranges()),
        };
        let js_point = JsPoint {
            x: js_range(&tc, &point.x),
            y: js_range(&tc, &point.y),
        };
        for (js_action, template) in POINTER_ACTIONS {
            let converted: BrowserActionTemplate =
                js_action(js_fingerprint.clone(), js_point.clone())
                    .try_into()
                    .unwrap();
            assert_eq!(converted, template(fingerprint.clone(), point.clone()));
        }
    }

    #[hegel::test]
    fn pointer_actions_reject_a_structural_path_beside_an_identifier(
        tc: TestCase,
    ) {
        let mut identifiers: [Option<String>; 9] =
            std::array::from_fn(|_| tc.draw(optional(text())));
        let required = tc.draw(integers::<usize>().max_value(8));
        if identifiers[required].is_none() {
            identifiers[required] = Some(tc.draw(text()));
        }
        let fingerprint =
            js_fingerprint(tc.draw(text()), identifiers, Some(tc.draw(text())));
        let point = JsPoint {
            x: JsRange::Fixed(tc.draw(coordinates())),
            y: JsRange::Fixed(tc.draw(coordinates())),
        };
        for (js_action, _) in POINTER_ACTIONS {
            let result: Result<BrowserActionTemplate> =
                js_action(fingerprint.clone(), point.clone()).try_into();
            let error = result.unwrap_err().to_string();
            assert!(error.contains("structural_path"), "{error}");
        }
    }

    #[hegel::test]
    fn pointer_actions_reject_an_invalid_point(tc: TestCase) {
        let fingerprint = tc.draw(js_fingerprints().print_as_debug());
        let valid = JsRange::Fixed(tc.draw(coordinates()));
        let invalid = tc.draw(js_ranges_invalid().print_as_debug());
        let point = if tc.draw(booleans()) {
            JsPoint {
                x: invalid,
                y: valid,
            }
        } else {
            JsPoint {
                x: valid,
                y: invalid,
            }
        };
        for (js_action, _) in POINTER_ACTIONS {
            let result: Result<BrowserActionTemplate> =
                js_action(fingerprint.clone(), point.clone()).try_into();
            assert!(result.is_err(), "{result:?}");
        }
    }

    #[test]
    fn test_deserialize_js_action_with_float_integers() {
        let json = r#"{"TypeText": {"text": "Email", "delayMillis": 43.0}}"#;
        let action: JsAction = serde_json::from_str(json).unwrap();
        match action {
            #[allow(deprecated)]
            JsAction::TypeText {
                delay_millis,
                text: JsStringGenerator::Email,
            } => {
                assert_eq!(delay_millis, Some(JsRange::Fixed(43.0)));
            }
            _ => panic!("expected TypeText with Email"),
        }

        let json = r#"{"PressKey": {"code": 13.0}}"#;
        let action: JsAction = serde_json::from_str(json).unwrap();
        let template: BrowserActionTemplate = action.try_into().unwrap();
        assert_eq!(
            template,
            BrowserAction::PressKey {
                code: 13,
                modifiers: KeyModifiers::default(),
            }
        );

        let json = r#"{"PressKey": {"code": 77, "shift": true, "meta": true}}"#;
        let action: JsAction = serde_json::from_str(json).unwrap();
        let template: BrowserActionTemplate = action.try_into().unwrap();
        assert_eq!(
            template,
            BrowserAction::PressKey {
                code: 77,
                modifiers: KeyModifiers {
                    meta: true,
                    shift: true,
                    ..KeyModifiers::default()
                },
            }
        );
    }

    #[test]
    fn test_press_key_rejects_unknown_fields() {
        for json in [
            r#"{"PressKey": {"code": 75, "cmd": true}}"#,
            r#"{"PressKey": {"code": 75, "Shift": true}}"#,
        ] {
            let result = serde_json::from_str::<JsAction>(json);
            assert!(
                result.unwrap_err().to_string().contains("unknown field"),
                "{json}"
            );
        }
    }

    /// Specs see the last action as `lastAction`, so its modifiers must reach
    /// them as the same fields a spec writes.
    #[test]
    fn test_press_key_modifiers_survive_last_action() {
        let none = KeyModifiers::default();
        for modifiers in [
            none,
            KeyModifiers { alt: true, ..none },
            KeyModifiers { ctrl: true, ..none },
            KeyModifiers { meta: true, ..none },
            KeyModifiers {
                shift: true,
                ..none
            },
        ] {
            let action = BrowserAction::PressKey {
                code: 77,
                modifiers,
            };
            let json = serde_json::to_string(&JsAction::from(&action)).unwrap();
            let parsed: JsAction = serde_json::from_str(&json).unwrap();
            let template: BrowserActionTemplate = parsed.try_into().unwrap();
            assert_eq!(
                template,
                BrowserAction::PressKey {
                    code: 77,
                    modifiers
                },
                "{json}"
            );
        }
    }

    fn press_key(code: f64) -> JsAction {
        JsAction::PressKey(JsPressKey {
            code,
            alt: false,
            ctrl: false,
            meta: false,
            shift: false,
        })
    }

    fn mouse_drag_with_delay(delay_millis: JsRange) -> JsAction {
        JsAction::MouseDrag {
            from: JsPoint {
                x: JsRange::Fixed(0.0),
                y: JsRange::Fixed(0.0),
            },
            to: JsPoint {
                x: JsRange::Fixed(1.0),
                y: JsRange::Fixed(1.0),
            },
            steps: JsRange::Fixed(1.0),
            delay_millis,
        }
    }

    #[test]
    fn test_to_browser_action_does_not_silently_truncate_floats() {
        let js_action = mouse_drag_with_delay(JsRange::Fixed(43.9));
        let result: Result<BrowserActionTemplate> = js_action.try_into();
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("fractional"));
    }

    #[test]
    fn test_type_text_ignores_deprecated_delay_millis() {
        let json = r#"{"TypeText": {"text": "Email", "delayMillis": 43.9}}"#;
        let action: JsAction = serde_json::from_str(json).unwrap();
        let result: Result<BrowserActionTemplate> = action.try_into();
        assert!(matches!(result, Ok(BrowserAction::TypeText { .. })));

        let json = r#"{"TypeText": {"text": "Email"}}"#;
        let action: JsAction = serde_json::from_str(json).unwrap();
        let result: Result<BrowserActionTemplate> = action.try_into();
        assert!(matches!(result, Ok(BrowserAction::TypeText { .. })));
    }

    #[test]
    fn test_deprecated_scrolls_become_scroll() {
        let deprecated = r#"{"ScrollUp": {"origin": {"x": 1, "y": 2}, "distance": [10, 20]}}"#;
        let current = r#"{"Scroll": {"origin": {"x": 1, "y": 2}, "delta": {"x": 0, "y": [-20, -10]}}}"#;
        let templates = [deprecated, current].map(|json| {
            let action: JsAction = serde_json::from_str(json).unwrap();
            let template: BrowserActionTemplate = action.try_into().unwrap();
            format!("{template:?}")
        });
        assert_eq!(templates[0], templates[1]);
    }

    #[test]
    fn test_to_browser_action_validates_code_range() {
        let js_action = press_key(256.0);
        let result: Result<BrowserActionTemplate> = js_action.try_into();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("between 0 and 255")
        );

        let js_action = press_key(13.5);
        let result: Result<BrowserActionTemplate> = js_action.try_into();
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("integer"));
    }

    #[test]
    fn test_to_browser_action_validates_delay_millis() {
        let js_action = mouse_drag_with_delay(JsRange::Fixed(-10.0));
        let result: Result<BrowserActionTemplate> = js_action.try_into();
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("negative"));

        let js_action = mouse_drag_with_delay(JsRange::Fixed(f64::NAN));
        let result: Result<BrowserActionTemplate> = js_action.try_into();
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("finite"));
    }

    #[test]
    fn test_mouse_drag_round_trip() {
        let json = r#"{"MouseDrag": {"from": {"x": 1.0, "y": [1.0, 2.0]}, "to": {"x": 100.0, "y": [200.0, 300.0]}, "steps": 10.0, "delayMillis": 5.0}}"#;
        let action: JsAction = serde_json::from_str(json).unwrap();
        match action.try_into().unwrap() {
            BrowserAction::MouseDrag {
                from,
                to,
                steps,
                delay_millis,
            } => {
                assert_eq!(from.x.into_inner(), (1.0, 1.0));
                assert_eq!(from.y.into_inner(), (1.0, 2.0));
                assert_eq!(to.x.into_inner(), (100.0, 100.0));
                assert_eq!(to.y.into_inner(), (200.0, 300.0));
                assert_eq!(steps, 10..=10);
                assert_eq!(delay_millis, 5..=5);
            }
            _ => panic!("expected MouseDrag"),
        }
    }

    #[test]
    fn test_mouse_drag_validates_steps() {
        let make = |steps: JsRange| {
            TryInto::<BrowserActionTemplate>::try_into(JsAction::MouseDrag {
                from: JsPoint {
                    x: JsRange::Fixed(0.0),
                    y: JsRange::Fixed(0.0),
                },
                to: JsPoint {
                    x: JsRange::Fixed(1.0),
                    y: JsRange::Fixed(1.0),
                },
                steps,
                delay_millis: JsRange::Fixed(0.0),
            })
        };

        assert!(make(JsRange::Fixed(0.0)).is_err());
        assert!(make(JsRange::Fixed(256.0)).is_err());
        assert!(make(JsRange::Fixed(1.5)).is_err());
        assert!(make(JsRange::Fixed(f64::NAN)).is_err());
    }

    #[test]
    fn test_set_viewport_round_trip() {
        let json = r#"{"SetViewport": {"width": 1024.0, "height": 768.0}}"#;
        let action: JsAction = serde_json::from_str(json).unwrap();
        let browser_action = action.try_into().unwrap();
        match browser_action {
            BrowserAction::SetViewport { width, height } => {
                assert_eq!(width, 1024..=1024);
                assert_eq!(height, 768..=768);
            }
            _ => panic!("expected SetViewport"),
        }
    }

    #[test]
    fn test_set_viewport_validates_dimensions() {
        let make = |width: JsRange, height: JsRange| {
            TryInto::<BrowserActionTemplate>::try_into(JsAction::SetViewport {
                width,
                height,
            })
        };

        assert!(make(JsRange::Fixed(0.0), JsRange::Fixed(600.0)).is_err());
        assert!(make(JsRange::Fixed(800.0), JsRange::Fixed(0.0)).is_err());
        assert!(make(JsRange::Fixed(-1.0), JsRange::Fixed(600.0)).is_err());
        assert!(make(JsRange::Fixed(10_001.0), JsRange::Fixed(600.0)).is_err());
        assert!(make(JsRange::Fixed(800.5), JsRange::Fixed(600.0)).is_err());
        assert!(make(JsRange::Fixed(f64::NAN), JsRange::Fixed(600.0)).is_err());
    }
}
