use crate::specification::domain::Snapshot;
use crate::specification::js::{
    json_parse_accept_lone_surrogates, to_json_lossy, to_string_lossy,
};
use anyhow::{Result, anyhow};
use boa_engine::{
    Context, JsError, JsObject, JsValue, NativeFunction, Source,
    context::ContextBuilder, js_string, object::builtins::JsArray,
};
use bombadil_schema::Time;
use serde_json as json;

/// Runs a specification's extractors over driver states, in a JS
/// context of its own, to produce the snapshots its properties read.
pub struct SnapshotExtractor {
    context: Context,
    runtime: JsObject,
    run_extractors: JsObject,
}

impl SnapshotExtractor {
    pub fn initialize(bundle_code: &str) -> Result<Self> {
        let mut context = ContextBuilder::default()
            .build()
            .map_err(|e| anyhow!("Boa build: {e}"))?;
        json_parse_accept_lone_surrogates(&mut context)
            .map_err(from_js_error)?;

        let console_obj =
            boa_engine::object::ObjectInitializer::new(&mut context)
                .function(
                    NativeFunction::from_copy_closure(
                        |_this, args, _context| {
                            log::info!("{}", format_console_args(args));
                            Ok(JsValue::undefined())
                        },
                    ),
                    js_string!("log"),
                    0,
                )
                .function(
                    NativeFunction::from_copy_closure(
                        |_this, args, _context| {
                            log::warn!("{}", format_console_args(args));
                            Ok(JsValue::undefined())
                        },
                    ),
                    js_string!("warn"),
                    0,
                )
                .function(
                    NativeFunction::from_copy_closure(
                        |_this, args, _context| {
                            log::error!("{}", format_console_args(args));
                            Ok(JsValue::undefined())
                        },
                    ),
                    js_string!("error"),
                    0,
                )
                .build();
        context
            .register_global_property(
                js_string!("console"),
                console_obj,
                boa_engine::property::Attribute::all(),
            )
            .map_err(from_js_error)?;

        context
            .eval(Source::from_bytes(bundle_code))
            .map_err(|e| anyhow!("bundle eval failed: {e}"))?;

        let require_fn = context
            .global_object()
            .get(js_string!("__bombadilRequire"), &mut context)
            .map_err(from_js_error)?
            .as_callable()
            .ok_or(anyhow!("__bombadilRequire is not callable"))?;

        let module_value = require_fn
            .call(
                &JsValue::undefined(),
                &[js_string!("@antithesishq/bombadil").into()],
                &mut context,
            )
            .map_err(from_js_error)?;
        let module_obj = module_value
            .as_object()
            .ok_or(anyhow!("runtime module is not an object"))?
            .clone();
        let runtime = module_obj
            .get(js_string!("runtime"), &mut context)
            .map_err(from_js_error)?
            .as_object()
            .ok_or(anyhow!("runtime is not an object"))?
            .clone();

        let run_extractors = runtime
            .get(js_string!("runExtractors"), &mut context)
            .map_err(from_js_error)?
            .as_callable()
            .ok_or(anyhow!("runExtractors is not callable"))?;

        Ok(SnapshotExtractor {
            context,
            runtime,
            run_extractors,
        })
    }

    /// Extracts snapshots at `time` from the state that `to_js` builds
    /// in this extractor's JS context.
    #[hotpath::measure]
    pub fn run(
        &mut self,
        time: Time,
        to_js: impl FnOnce(&mut Context) -> Result<JsValue>,
    ) -> Result<Vec<Snapshot>> {
        let state_value = to_js(&mut self.context)?;
        let result = hotpath::measure_block!("extract::run_extractors_js", {
            self.run_extractors
                .call(
                    &JsValue::from(self.runtime.clone()),
                    &[state_value],
                    &mut self.context,
                )
                .map_err(from_js_error)?
        });

        hotpath::measure_block!("extract::to_snapshots", {
            if result.is_undefined() {
                return Err(anyhow!("runExtractors returned undefined"));
            }
            let array_obj = result
                .as_object()
                .ok_or(anyhow!("runExtractors did not return an array"))?;
            let array =
                JsArray::from_object(array_obj).map_err(from_js_error)?;
            let length =
                array.length(&mut self.context).map_err(from_js_error)?;
            let mut snapshots = Vec::with_capacity(length as usize);

            let key_index = js_string!("index");
            let key_name = js_string!("name");
            let key_value = js_string!("value");
            let key_excluded = js_string!("excluded");

            for i in 0..length {
                let item = array
                    .at(i as i64, &mut self.context)
                    .map_err(from_js_error)?
                    .as_object()
                    .ok_or(anyhow!("extractor result is not an object"))?;

                let index_val = item
                    .get(key_index.clone(), &mut self.context)
                    .map_err(from_js_error)?;
                let index = index_val
                    .as_number()
                    .filter(|n| n.is_finite() && *n >= 0.0 && n.fract() == 0.0)
                    .ok_or(anyhow!(
                        "extractor result `index` is not a non-negative integer"
                    ))? as usize;

                let name_val = item
                    .get(key_name.clone(), &mut self.context)
                    .map_err(from_js_error)?;
                let name = if name_val.is_null_or_undefined() {
                    None
                } else {
                    let s = name_val.as_string().ok_or(anyhow!(
                        "extractor result `name` is not a string"
                    ))?;
                    Some(to_string_lossy(&s))
                };

                let excluded = item
                    .get(key_excluded.clone(), &mut self.context)
                    .map_err(from_js_error)?
                    .as_boolean()
                    .ok_or(anyhow!(
                        "extractor result `excluded` is not a boolean"
                    ))?;

                let js_value = item
                    .get(key_value.clone(), &mut self.context)
                    .map_err(from_js_error)?;
                let value = to_json_lossy(&js_value, &mut self.context)
                    .map_err(from_js_error)?
                    .unwrap_or(json::Value::Null);

                snapshots.push(Snapshot {
                    index,
                    name,
                    value,
                    time,
                    excluded,
                });
            }

            Ok(snapshots)
        })
    }
}

fn format_console_args(args: &[JsValue]) -> String {
    args.iter()
        .map(|v| match v.as_string() {
            Some(s) => to_string_lossy(&s),
            None => v.display().to_string(),
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn from_js_error(error: JsError) -> anyhow::Error {
    anyhow!("{}", error)
}
