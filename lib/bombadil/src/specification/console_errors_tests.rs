use std::io::Write as _;
use std::sync::OnceLock;

use boa_engine::{Context, JsValue, Source};
use hegel::TestCase;
use hegel::generators::{Generator, booleans, integers, text, vecs};
use serde_json::{self as json, json};
use tempfile::NamedTempFile;

use crate::specification::bundler::bundle;

/// Runs the two console error cells of the browser defaults on `console`.
fn console_error_cells(console: &json::Value) -> json::Value {
    static BUNDLE: OnceLock<String> = OnceLock::new();
    let bundle_code = BUNDLE.get_or_init(|| {
        let mut specification_file = NamedTempFile::with_suffix(".ts").unwrap();
        specification_file
            .write_all(
                br#"export { noConsoleErrors } from "@antithesishq/bombadil/browser/defaults/properties";"#,
            )
            .unwrap();
        bundle(".", &specification_file.path().display().to_string()).unwrap()
    });

    let mut context = Context::default();
    context.eval(Source::from_bytes(bundle_code)).unwrap();
    let run = context
        .eval(Source::from_bytes(
            r#"(console) => Object.fromEntries(
                __bombadilRequire("@antithesishq/bombadil").runtime.extractors
                    .filter((extractor) => extractor.name?.startsWith("consoleError"))
                    .map((extractor) => [extractor.name, extractor.run({ console })]))"#,
        ))
        .unwrap();
    let console = JsValue::from_json(console, &mut context).unwrap();
    run.as_callable()
        .unwrap()
        .call(&JsValue::undefined(), &[console], &mut context)
        .unwrap()
        .to_json(&mut context)
        .unwrap()
        .unwrap()
}

#[hegel::composite]
fn entry(tc: &TestCase) -> json::Value {
    let level = if tc.draw(booleans()) {
        "error"
    } else {
        "warning"
    };
    let lines = tc.draw(vecs(text()).max_size(3));
    let frame = json!({ "name": "f", "line": 1, "column": 2, "url": "a.js" });
    json!({
        "timestamp": 1.0,
        "level": level,
        "args": [lines.join("\n"), tc.draw(integers::<i32>()), { "lines": lines }],
        "stackTrace": if tc.draw(booleans()) { json!([frame]) } else { json!(null) },
    })
}

#[hegel::test]
fn console_error_cells_have_one_item_for_each_error(tc: TestCase) {
    let console = tc.draw(vecs(entry()).max_size(5).print_as_debug());
    let errors = console
        .iter()
        .filter(|entry| entry["level"] == "error")
        .count();

    let cells = console_error_cells(&json::Value::Array(console));
    let entries = cells["consoleErrorEntries"].as_array().unwrap();
    let abstracted = cells["consoleErrors"].as_array().unwrap();

    assert_eq!(entries.len(), errors);
    assert!(entries.iter().all(|entry| entry["level"] == "error"));
    assert_eq!(abstracted.len(), errors);
    assert!(
        abstracted
            .iter()
            .all(|error| !error["message"].as_str().unwrap().contains('\n'))
    );
}
