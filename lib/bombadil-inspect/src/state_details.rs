use std::cell::RefCell;
use std::rc::Rc;

use bombadil_schema::Time;
use bombadil_schema::browser;
use gloo_timers::callback::Timeout;
use serde_json as json;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use yew::component;
use yew::prelude::*;

use crate::container_size::use_container_size;
use crate::render::{markup_to_html, render_violation};

const COPY_FEEDBACK_DURATION_MILLIS: u32 = 2_000;

#[derive(PartialEq, Properties)]
pub struct StateDetailsProps {
    pub entry: Rc<browser::BrowserTraceEntry>,
    pub test_start: Time,
}

#[component]
pub fn StateDetails(props: &StateDetailsProps) -> Html {
    let (container_ref, container_size) = use_container_size();
    html!(
        <>
            <details open={true} ref={container_ref} class={if props.entry.violations.is_empty() {""} else {"has-violations"}}>
                {
                    if !props.entry.violations.is_empty() && let Some((width, height)) = container_size {
                        html!(
                            <svg class="background" xmlns="http://www.w3.org/2000/svg">
                                <rect width={width.to_string()} height={height.to_string()} fill="url(#violation)" />
                            </svg>
                        )
                    } else {
                        html!()
                    }
                }
                <summary>
                {format!("Violations ({})", props.entry.violations.len())}
                </summary>
                {if props.entry.violations.is_empty() {
                    html!()
                } else {
                    html!(<CopyDetailsButton entry={props.entry.clone()} />)
                }}
                <ol>
                {
                    props
                        .entry
                        .violations
                        .iter()
                        .map(|violation| {
                            let markup = render_violation(violation);
                            html!(<li>
                                <div class="violation-entry">
                                    <div class="violation-name">{&violation.name}{":"}</div>
                                    {markup_to_html(&markup, props.test_start)}
                                </div>
                            </li>)
                        })
                        .collect::<Html>()
                }
                </ol>
            </details>
            <details>
                <summary>{"Snapshots"}</summary>
                <dl class="snapshots">
                {
                    {
                        let options = JsonRenderOptions {
                            literal_strings: true,
                        };
                        props
                            .entry
                            .snapshots
                            .iter()
                            .map(|snapshot| {
                                let class =
                                    if is_json_inline(&snapshot.value) {
                                        "json-entry inline"
                                    } else {
                                        "json-entry"
                                    };
                                html!(
                                    <div class={class}>
                                        <dt>{snapshot.name.as_deref().unwrap_or("<unnamed>")}</dt>
                                        <dd>{render_json(&snapshot.value, options)}</dd>
                                    </div>
                                )
                            })
                            .collect::<Html>()
                    }
                }
                </dl>
            </details>
        </>
    )
}

#[derive(PartialEq, Properties)]
struct CopyDetailsButtonProps {
    entry: Rc<browser::BrowserTraceEntry>,
}

#[component]
fn CopyDetailsButton(props: &CopyDetailsButtonProps) -> Html {
    let copy_status = use_state_eq(|| CopyStatus::Idle);
    let timer = use_mut_ref(CopyTimer::default);

    {
        let copy_status = copy_status.clone();
        let timer = timer.clone();
        use_effect_with(props.entry.clone(), move |_| {
            timer.borrow_mut().reset();
            copy_status.set(CopyStatus::Idle);
            move || {
                timer.borrow_mut().reset();
            }
        });
    }

    let on_click = {
        let entry = props.entry.clone();
        let copy_status = copy_status.clone();
        let timer = timer.clone();
        Callback::from(move |_: MouseEvent| {
            let generation = timer.borrow_mut().reset();

            let Some((clipboard, copy_text)) =
                browser_clipboard().and_then(|clipboard| {
                    let copy_text = json::to_string_pretty(&json::json!({
                        "violations": &entry.violations,
                        "snapshots": &entry.snapshots,
                    }))
                    .ok()?;
                    Some((clipboard, copy_text))
                })
            else {
                set_temporary_copy_status(
                    CopyStatus::Failed,
                    generation,
                    &copy_status,
                    &timer,
                );
                return;
            };

            let promise = clipboard.write_text(&copy_text);
            let copy_status = copy_status.clone();
            let timer = timer.clone();
            spawn_local(async move {
                let status = if JsFuture::from(promise).await.is_ok() {
                    CopyStatus::Copied
                } else {
                    CopyStatus::Failed
                };
                set_temporary_copy_status(
                    status,
                    generation,
                    &copy_status,
                    &timer,
                );
            });
        })
    };

    let status = *copy_status;
    let label = status.label();

    html!(
        <>
            <button
                type="button"
                class="copy-details"
                onclick={on_click}
                aria-label={label}
                title={label}
            >
                {match status {
                    CopyStatus::Copied => html!(<svg viewBox="0 0 16 16" aria-hidden="true">
                        <path d="m3 8.5 3 3 7-7" />
                    </svg>),
                    CopyStatus::Failed => html!(<svg viewBox="0 0 16 16" aria-hidden="true">
                        <path d="m4 4 8 8M12 4l-8 8" />
                    </svg>),
                    CopyStatus::Idle => html!(<svg viewBox="0 0 16 16" aria-hidden="true">
                        <rect x="5.5" y="5.5" width="8" height="8" rx="1" />
                        <path d="M10.5 5.5V3.5a1 1 0 0 0-1-1h-6a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2" />
                    </svg>),
                }}
            </button>
            <span class="visually-hidden" role="status">
                {status.announcement()}
            </span>
        </>
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CopyStatus {
    Idle,
    Copied,
    Failed,
}

impl CopyStatus {
    fn label(self) -> &'static str {
        match self {
            Self::Idle => "Copy violations and snapshots",
            Self::Copied => "Copied violations and snapshots",
            Self::Failed => "Failed to copy violations and snapshots",
        }
    }

    fn announcement(self) -> &'static str {
        match self {
            Self::Idle => "",
            Self::Copied | Self::Failed => self.label(),
        }
    }
}

#[derive(Default)]
struct CopyTimer {
    generation: u64,
    timeout: Option<Timeout>,
}

impl CopyTimer {
    fn reset(&mut self) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.timeout = None;
        self.generation
    }
}

fn browser_clipboard() -> Option<web_sys::Clipboard> {
    let window = web_sys::window()?;
    if !window.is_secure_context() {
        return None;
    }
    let clipboard = window.navigator().clipboard();
    if clipboard.is_undefined() || clipboard.is_null() {
        return None;
    }
    Some(clipboard)
}

fn set_temporary_copy_status(
    status: CopyStatus,
    generation: u64,
    copy_status: &UseStateHandle<CopyStatus>,
    timer: &Rc<RefCell<CopyTimer>>,
) {
    {
        let mut current = timer.borrow_mut();
        if current.generation != generation {
            return;
        }
        let copy_status = copy_status.clone();
        let timer = timer.clone();
        current.timeout =
            Some(Timeout::new(COPY_FEEDBACK_DURATION_MILLIS, move || {
                if timer.borrow().generation == generation {
                    copy_status.set(CopyStatus::Idle);
                }
            }));
    }
    copy_status.set(status);
}

#[derive(Clone, Copy)]
struct JsonRenderOptions {
    literal_strings: bool,
}

fn is_printable(s: &str) -> bool {
    s.chars().all(|c| !c.is_control() || c == '\n' || c == '\t')
}

fn is_json_inline(value: &json::Value) -> bool {
    match value {
        json::Value::Array(items) => items.is_empty(),
        json::Value::Object(map) => map.is_empty(),
        _ => true,
    }
}

fn render_json(value: &json::Value, options: JsonRenderOptions) -> Html {
    match value {
        json::Value::Array(items) if items.is_empty() => {
            html!(<code class="json-literal">{"[]"}</code>)
        }
        json::Value::Array(items) => {
            html!(
                <ul class="json-array">
                    { for items.iter().map(|item| html!(<li>{render_json(item, options)}</li>)) }
                </ul>
            )
        }
        json::Value::Object(map) if map.is_empty() => {
            html!(<code class="json-literal">{"{}"}</code>)
        }
        json::Value::Object(map) => {
            html!(
                <dl class="json-object">
                    { for map.iter().map(|(key, val)| {
                        let class = if is_json_inline(val) {
                            "json-entry inline"
                        } else {
                            "json-entry"
                        };
                        html!(
                            <div class={class}>
                                <dt>{key}</dt>
                                <dd>{render_json(val, options)}</dd>
                            </div>
                        )
                    }) }
                </dl>
            )
        }
        json::Value::String(s)
            if !options.literal_strings && is_printable(s) =>
        {
            html!(<span class="json-string">{s}</span>)
        }
        json::Value::String(s) => {
            let literal = json::Value::String(s.clone()).to_string();
            html!(
                <code class="json-literal" title={s.clone()}>
                    {literal}
                </code>
            )
        }
        other => {
            html!(<code class="json-literal">{other.to_string()}</code>)
        }
    }
}
