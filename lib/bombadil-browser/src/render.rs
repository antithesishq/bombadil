use std::fmt::Formatter;

use bombadil::{
    render::{Format, Formatted},
    styled,
};
use bombadil_browser_keys::key_label;

use bombadil_schema::browser::Fingerprint;

use crate::browser::actions::BrowserAction;
use crate::geometry::Point;

fn format_pointer_action<F64: Format>(
    f: &mut Formatter,
    verb: &str,
    fingerprint: &Fingerprint,
    point: &Point<F64>,
) -> Result<(), std::fmt::Error> {
    write!(
        f,
        "{} <{}> (x: {}, y: {}",
        styled::bold(verb),
        fingerprint.tag,
        styled::blue(Formatted(&point.x)),
        styled::blue(Formatted(&point.y)),
    )?;
    if let Some(content) = &fingerprint.text_content {
        write!(
            f,
            ", content: {}",
            styled::blue(format_args!("{content:?}"))
        )?;
    }
    write!(f, ")")
}

impl<U8: Format, U16: Format, U64: Format, F64: Format, Text: Format> Format
    for BrowserAction<U8, U16, U64, F64, Text>
{
    fn format(&self, f: &mut Formatter) -> Result<(), std::fmt::Error> {
        match self {
            BrowserAction::Back => {
                write!(f, "{}", styled::bold("Going back"))
            }
            BrowserAction::Forward => {
                write!(f, "{}", styled::bold("Going forward"))
            }
            BrowserAction::Reload => {
                write!(f, "{}", styled::bold("Reloading page"))
            }
            BrowserAction::Wait => {
                write!(f, "{}", styled::bold("Waiting"))
            }
            BrowserAction::Click { fingerprint, point } => {
                format_pointer_action(f, "Clicking", fingerprint, point)
            }
            BrowserAction::DoubleClick { fingerprint, point } => {
                format_pointer_action(f, "Double-clicking", fingerprint, point)
            }
            BrowserAction::Hover { fingerprint, point } => {
                format_pointer_action(f, "Hovering", fingerprint, point)
            }
            BrowserAction::TypeText { text } => {
                write!(
                    f,
                    "{} {}",
                    styled::bold("Typing"),
                    styled::blue(Formatted(text)),
                )
            }
            BrowserAction::PressKey { code, modifiers } => {
                let key = key_label(*code).unwrap_or("Unknown");
                write!(
                    f,
                    "{} {modifiers}{key} (code: {})",
                    styled::bold("Pressing"),
                    styled::blue(code)
                )
            }
            BrowserAction::Scroll { origin, delta } => {
                write!(
                    f,
                    "{} (x: {}, y: {}, delta x: {}, delta y: {})",
                    styled::bold("Scrolling"),
                    styled::blue(Formatted(&origin.x)),
                    styled::blue(Formatted(&origin.y)),
                    styled::blue(format_args!("{}px", Formatted(&delta.x))),
                    styled::blue(format_args!("{}px", Formatted(&delta.y)))
                )
            }
            BrowserAction::SetFileInputFiles { selector, files } => {
                write!(
                    f,
                    "{} {} with {} file(s)",
                    styled::bold("Setting file input"),
                    styled::blue(format_args!("{:?}", selector)),
                    styled::blue(files.len())
                )
            }
            BrowserAction::MouseDrag {
                from,
                to,
                steps,
                delay_millis,
            } => {
                write!(
                    f,
                    "{} from (x: {}, y: {}) to (x: {}, y: {}) ({} steps, delay: {})",
                    styled::bold("Dragging"),
                    styled::blue(Formatted(&from.x)),
                    styled::blue(Formatted(&from.y)),
                    styled::blue(Formatted(&to.x)),
                    styled::blue(Formatted(&to.y)),
                    styled::blue(Formatted(steps)),
                    styled::blue(format_args!("{}ms", Formatted(delay_millis)))
                )
            }
            BrowserAction::SetViewport { width, height } => {
                write!(
                    f,
                    "{} to {}x{}",
                    styled::bold("Setting viewport"),
                    styled::blue(Formatted(width)),
                    styled::blue(Formatted(height))
                )
            }
            BrowserAction::Custom { name, arguments } => {
                write!(
                    f,
                    "{}({})",
                    styled::bold(name),
                    arguments
                        .iter()
                        .map(|argument| format!("{argument}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bombadil_schema::browser::KeyModifiers;

    fn render_press_key(code: u8, modifiers: KeyModifiers) -> String {
        let action: BrowserAction = BrowserAction::PressKey { code, modifiers };
        Formatted(&action).to_string()
    }

    #[test]
    fn press_key_renders_modifiers_with_unshifted_key() {
        let shift = KeyModifiers {
            shift: true,
            ..KeyModifiers::default()
        };
        let rendered = render_press_key(49, shift);
        assert!(rendered.contains(" Shift+1 (code: "), "{rendered:?}");

        let ctrl_shift = KeyModifiers {
            ctrl: true,
            shift: true,
            ..KeyModifiers::default()
        };
        let rendered = render_press_key(77, ctrl_shift);
        assert!(rendered.contains(" Ctrl+Shift+m (code: "), "{rendered:?}");
    }

    #[test]
    fn press_key_renders_plain_key_without_modifiers() {
        let rendered = render_press_key(13, KeyModifiers::default());
        assert!(rendered.contains(" Enter (code: "), "{rendered:?}");

        let rendered = render_press_key(32, KeyModifiers::default());
        assert!(rendered.contains(" Space (code: "), "{rendered:?}");
    }
}
