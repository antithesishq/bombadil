use std::collections::HashMap;

use crate::driver::FromGeneratedAction;
use crate::specification::js::{
    BombadilExports, Extractors, RuntimeFunction,
    json_parse_accept_lone_surrogates, syntax_from_value, to_json_lossy,
    to_string_lossy,
};
use crate::specification::result::{Result, SpecificationError};
use crate::specification::snapshots::with_snapshot_tracking;
use crate::tree::Tree;
use boa_engine::{
    Context, JsString, NativeFunction, Source, context::ContextBuilder,
    js_string, object::builtins::JsArray, property::PropertyKey,
};
use boa_engine::{JsObject, JsValue, value::TryFromJs};
use bombadil_ltl::eval::{self, Evaluator};
use bombadil_ltl::formula::Formula;
use bombadil_ltl::syntax::Syntax;

use crate::specification::domain::{BombadilDomain, Snapshot, UniqueSnapshots};

#[derive(Clone)]
pub struct StepResult<'a, A> {
    properties: &'a HashMap<String, Property>,
    pub actions: Tree<A>,
    pub all_definite: bool,
}

impl<A> StepResult<'_, A> {
    pub fn properties(
        &self,
    ) -> impl Iterator<Item = (&String, &eval::Value<BombadilDomain<RuntimeFunction>>)>
    {
        self.properties
            .values()
            .filter_map(|property| match &property.state {
                PropertyState::Evaluated(value) => {
                    Some((&property.name, value))
                }
                _ => None,
            })
    }
}

pub struct Verifier {
    context: Context,
    bombadil_exports: BombadilExports,
    properties: HashMap<String, Property>,
    action_generators: HashMap<String, ActionGenerator>,
    extractors: Extractors,
}

#[derive(Clone)]
pub struct Specification {
    pub module_specifier: String,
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

impl Verifier {
    pub fn new(bundle_code: &str) -> Result<Self> {
        let mut context = ContextBuilder::default()
            .build()
            .map_err(|error| SpecificationError::JS(error.to_string()))?;
        json_parse_accept_lone_surrogates(&mut context)?;

        // Add console object for compatibility with libraries that use console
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
            .map_err(|e| {
                SpecificationError::JS(format!(
                    "Failed to register console: {}",
                    e
                ))
            })?;

        let specification_exports_value =
            context.eval(Source::from_bytes(bundle_code))?;
        let specification_exports_obj = specification_exports_value
            .as_object()
            .ok_or(SpecificationError::OtherError(
                "specification exports is not an object".to_string(),
            ))?;

        let require_fn = context
            .global_object()
            .get(js_string!("__bombadilRequire"), &mut context)?
            .as_callable()
            .ok_or(SpecificationError::OtherError(
                "__bombadilRequire is not a function".to_string(),
            ))?;

        let bombadil_exports_value = require_fn.call(
            &JsValue::undefined(),
            &[js_string!("@antithesishq/bombadil").into()],
            &mut context,
        )?;
        let bombadil_exports_obj = bombadil_exports_value.as_object().ok_or(
            SpecificationError::OtherError(
                "bombadil exports is not an object".to_string(),
            ),
        )?;

        let bombadil_exports =
            BombadilExports::from_object(&bombadil_exports_obj, &mut context)?;

        let specification_export_keys =
            specification_exports_obj.own_property_keys(&mut context)?;

        let mut properties: HashMap<String, Property> = HashMap::new();
        let mut action_generators: HashMap<String, ActionGenerator> =
            HashMap::new();
        for key in specification_export_keys {
            let value =
                specification_exports_obj.get(key.clone(), &mut context)?;
            if value.instance_of(&bombadil_exports.formula, &mut context)? {
                let syntax =
                    syntax_from_value(&value, &bombadil_exports, &mut context)?;
                let formula = syntax.nnf();
                properties.insert(
                    key.to_string(),
                    Property {
                        name: key.to_string(),
                        state: PropertyState::Initial(formula),
                    },
                );
            } else if value
                .instance_of(&bombadil_exports.action_generator, &mut context)?
            {
                let object = value.as_object().ok_or(
                    SpecificationError::OtherError(format!(
                        "action generator {} is not an object, it is {}",
                        key,
                        value.type_of()
                    )),
                )?;
                let function = object
                    .get(js_string!("generate"), &mut context)
                    .map_err(|error| SpecificationError::JS(error.to_string()))?
                    .as_object()
                    .ok_or(SpecificationError::OtherError(format!(
                        "action {} is not a function, it is {}",
                        key,
                        value.type_of()
                    )))?;
                action_generators.insert(
                    key.to_string(),
                    ActionGenerator {
                        name: key.to_string(),
                        this: value.clone(),
                        function,
                    },
                );
            } else if let PropertyKey::Symbol(ref symbol) = key
                && let Some(description) = symbol.description()
                && IGNORED_SYMBOL_EXPORTS.contains(&description)
            {
                continue;
            } else if IGNORED_STRING_EXPORTS.contains(&key.to_string().as_str())
            {
                continue;
            } else {
                return Err(SpecificationError::OtherError(format!(
                    "export {:?} is of unknown type ({}): {}",
                    key.to_string(),
                    value.type_of(),
                    value.display()
                )));
            }
        }

        if action_generators.is_empty() {
            return Err(SpecificationError::OtherError(
                "specification exports no action generators".to_string(),
            ));
        }

        let mut extractors = Extractors::default();

        let extractors_value = bombadil_exports
            .runtime
            .get(js_string!("extractors"), &mut context)?;
        let extractors_array =
            JsArray::from_object(extractors_value.as_object().ok_or(
                SpecificationError::OtherError(format!(
                    "extractors is not an object, it is {}",
                    extractors_value.type_of()
                )),
            )?)?;
        let length = extractors_array.length(&mut context)?;
        for i in 0..length {
            extractors.register(
                extractors_array
                    .at(i as i64, &mut context)?
                    .as_object()
                    .ok_or(SpecificationError::OtherError(
                        "extractor is not an object".to_string(),
                    ))?,
            );
        }

        Ok(Verifier {
            context,
            properties,
            action_generators,
            bombadil_exports,
            extractors,
        })
    }

    pub fn properties(&self) -> Vec<String> {
        self.properties.keys().cloned().collect()
    }

    #[hotpath::measure]
    pub fn step<A: FromGeneratedAction>(
        &mut self,
        snapshots: &[Snapshot],
        time: bombadil_schema::Time,
    ) -> Result<StepResult<'_, A>> {
        self.extractors
            .update_from_snapshots(snapshots, &mut self.context)?;
        let mut generator_branches: Vec<(u16, Tree<A>)> = Vec::new();

        let context = &mut self.context;
        let mut evaluate_thunk = |function: &RuntimeFunction,
                                  negated: bool|
         -> Result<(
            Formula<BombadilDomain<RuntimeFunction>>,
            UniqueSnapshots,
        )> {
            let (indices, value) = with_snapshot_tracking(
                context,
                &self.bombadil_exports,
                |context| {
                    function
                        .object
                        .call(&JsValue::undefined(), &[], context)
                        .map_err(Into::into)
                },
            )?;
            let accessed_snapshots: UniqueSnapshots = (0..indices
                .length(context)?)
                .map(|i| {
                    let index = usize::try_from_js(
                        &indices.at(i as i64, context)?,
                        context,
                    )?;
                    Ok(snapshots.get(index).cloned().map(|snapshot| {
                        ((snapshot.index, snapshot.time), snapshot)
                    }))
                })
                .filter_map(|result: Result<Option<_>>| result.transpose())
                .collect::<Result<_>>()?;
            let syntax =
                syntax_from_value(&value, &self.bombadil_exports, context)?;
            Ok((
                (if negated {
                    Syntax::Not(Box::new(syntax))
                } else {
                    syntax
                })
                .nnf(),
                accessed_snapshots,
            ))
        };
        let mut evaluator = Evaluator::new(&mut evaluate_thunk);

        hotpath::measure_block!("verifier::eval_properties", {
            for property in self.properties.values_mut() {
                let value = match &property.state {
                    PropertyState::Initial(formula) => {
                        evaluator.evaluate(formula, time)?
                    }
                    PropertyState::Evaluated(
                        eval::Value::Residual(residual)
                        | eval::Value::False(_, Some(residual)),
                    ) => evaluator.step(residual, time)?,
                    PropertyState::Evaluated(_) | PropertyState::Settled => {
                        property.state = PropertyState::Settled;
                        continue;
                    }
                };
                property.state = PropertyState::Evaluated(match value {
                    eval::Value::True(_) => {
                        eval::Value::True(UniqueSnapshots::default())
                    }
                    value => value,
                });
            }
        });

        hotpath::measure_block!("verifier::generate_actions", {
            for action_generator in self.action_generators.values() {
                // All exported generators are weighted equally.
                generator_branches
                    .push((1, action_generator.generate(context)?));
            }
        });

        let action_tree = Tree::Branch {
            branches: generator_branches,
        };

        let all_definite = self.properties.values().all(|p| {
            matches!(
                &p.state,
                PropertyState::Settled
                    | PropertyState::Evaluated(
                        eval::Value::True(_) | eval::Value::False(_, None)
                    )
            )
        });

        Ok(StepResult {
            properties: &self.properties,
            actions: action_tree,
            all_definite,
        })
    }
}

const IGNORED_SYMBOL_EXPORTS: &[JsString] = &[js_string!("Symbol.toStringTag")];
const IGNORED_STRING_EXPORTS: &[&str] = &["__esModule"];

#[derive(Debug, Clone)]
pub struct Property {
    pub name: String,
    state: PropertyState,
}

#[derive(Debug, Clone)]
enum PropertyState {
    Initial(Formula<BombadilDomain<RuntimeFunction>>),
    // Keep the current result here so callers can borrow it without cloning.
    // True and False without a continuation become Settled on the next step,
    // after callers have had a chance to report them.
    Evaluated(eval::Value<BombadilDomain<RuntimeFunction>>),
    // A terminal result from an earlier step; no longer emitted to callers.
    Settled,
}

#[derive(Debug, Clone)]
pub struct ActionGenerator {
    pub name: String,
    this: JsValue,
    function: JsObject,
}

impl ActionGenerator {
    #[hotpath::measure]
    fn generate<A: FromGeneratedAction>(
        &self,
        context: &mut Context,
    ) -> Result<Tree<A>> {
        let value = hotpath::measure_block!("verifier::action_gen::js_call", {
            self.function.call(&self.this, &[], context)?
        });
        if value.is_undefined() {
            return Err(SpecificationError::OtherError(format!(
                "action generator {} returned undefined",
                self.name
            )));
        }
        hotpath::measure_block!("verifier::action_gen::tree_from_js", {
            let mut open = Vec::new();
            let key_value = js_string!("value");
            let key_branches = js_string!("branches");
            tree_from_js(
                &value,
                context,
                &self.name,
                &key_value,
                &key_branches,
                &mut open,
            )
        })
    }
}

fn tree_from_js<A: FromGeneratedAction>(
    value: &JsValue,
    context: &mut Context,
    name: &str,
    key_value: &JsString,
    key_branches: &JsString,
    open: &mut Vec<JsObject>,
) -> Result<Tree<A>> {
    let invalid = |msg: &str| {
        SpecificationError::OtherError(format!(
            "action generator `{name}` returned an invalid action tree: {msg}"
        ))
    };

    let object = value
        .as_object()
        .ok_or_else(|| invalid("expected an object"))?;
    if open
        .iter()
        .any(|ancestor| JsObject::equals(ancestor, &object))
    {
        return Err(invalid("cyclic object value"));
    }
    open.push(object.clone());

    let result = (|| {
        let leaf_val = object.get(key_value.clone(), context)?;
        if !leaf_val.is_null_or_undefined() {
            let leaf_json = to_json_lossy(&leaf_val, context)?
                .ok_or_else(|| invalid("leaf value is undefined"))?;
            let action = A::from_generated(leaf_json).map_err(|error| {
                SpecificationError::OtherError(format!(
                    "failed to convert generated action from `{name}`: {error}",
                ))
            })?;
            return Ok(Tree::Leaf { value: action });
        }

        let branches_val = object.get(key_branches.clone(), context)?;
        if branches_val.is_null_or_undefined() {
            return Err(invalid(
                "expected a tree with either `value` or `branches`",
            ));
        }
        let branches_obj = branches_val
            .as_object()
            .ok_or_else(|| invalid("`branches` is not an array"))?;
        let branches_arr = JsArray::from_object(branches_obj)
            .map_err(|_| invalid("`branches` is not an array"))?;
        let length = branches_arr.length(context)? as usize;
        let mut branches = Vec::with_capacity(length);
        for i in 0..length {
            let pair_val = branches_arr.at(i as i64, context)?;
            let pair_obj = pair_val.as_object().ok_or_else(|| {
                invalid("branch entry is not a [weight, tree] pair")
            })?;
            let pair = JsArray::from_object(pair_obj).map_err(|_| {
                invalid("branch entry is not a [weight, tree] pair")
            })?;
            if pair.length(context)? != 2 {
                return Err(invalid(
                    "branch entry is not a [weight, tree] pair",
                ));
            }
            let weight_val = pair.at(0, context)?;
            let number = weight_val
                .as_number()
                .ok_or_else(|| invalid("branch weight is not a number"))?;
            if number.fract() != 0.0
                || !(0.0..=crate::tree::Weight::MAX as f64).contains(&number)
            {
                return Err(SpecificationError::OtherError(format!(
                    "action generator `{name}` returned an invalid action tree: \
                     invalid weight {number}, expected an integer between 0 and {} inclusive",
                    crate::tree::Weight::MAX
                )));
            }
            let child_val = pair.at(1, context)?;
            let child = tree_from_js(
                &child_val,
                context,
                name,
                key_value,
                key_branches,
                open,
            )?;
            branches.push((number as crate::tree::Weight, child));
        }
        Ok(Tree::Branch { branches })
    })();

    open.pop();
    result
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use bombadil_schema::Time;
    use serde_json as json;
    use tempfile::NamedTempFile;

    use bombadil_ltl::stop::{StopDefault, stop_default};

    use super::*;

    // These tests only exercise property evaluation, never actions, so a
    // pass-through conversion is enough to satisfy the `step` bound.
    impl FromGeneratedAction for Snapshot {
        fn from_generated(value: json::Value) -> anyhow::Result<Self> {
            Ok(json::from_value(value)?)
        }
    }

    fn time_from_millis(millis: u64) -> Time {
        Time::from_system_time(
            std::time::SystemTime::UNIX_EPOCH
                + std::time::Duration::from_millis(millis),
        )
    }

    fn snapshot(index: usize, value: json::Value, time: Time) -> Snapshot {
        Snapshot {
            index,
            name: None,
            value,
            time,
            excluded: false,
        }
    }

    fn verifier(specification: &str) -> Verifier {
        use crate::specification::bundler::bundle;

        let mut specification_file = NamedTempFile::with_suffix(".ts").unwrap();
        specification_file
            .write_all(specification.as_bytes())
            .unwrap();

        let bundle_code =
            bundle(".", &specification_file.path().display().to_string())
                .unwrap();

        Verifier::new(&bundle_code).unwrap()
    }

    #[test]
    fn test_property_names() {
        let verifier = verifier(
            r#"
            import { always, actions, extract } from "@antithesishq/bombadil";
            export const _actions = actions(() => []);

            // Invariant

            const notification_count = extract(
              (state) => state.document.body.querySelectorAll(".notification").length,
            );

            export const max_notifications_shown = always(
              () => notification_count.current <= 5,
            );
            "#,
        );
        assert_eq!(verifier.properties(), vec!["max_notifications_shown"]);
    }

    #[test]
    fn test_default_properties_reexported() {
        let verifier = verifier(
            r#"
            import { actions } from "@antithesishq/bombadil";
            export const _actions = actions(() => []);
            export * from "@antithesishq/bombadil/browser/defaults/properties";
            "#,
        );
        let mut properties = verifier.properties();
        properties.sort();
        assert_eq!(
            properties,
            vec![
                "noConsoleErrors",
                "noHttpErrorCodes",
                "noUncaughtExceptions",
                "noUnhandledPromiseRejections",
            ]
        );
    }

    #[test]
    fn test_property_evaluation_not() {
        let mut verifier = verifier(
            r#"
            import { now,  actions, extract  } from "@antithesishq/bombadil";
            export const _actions = actions(() => []);

            const foo = extract((state) => state.foo);

            export const my_prop = now(() => foo.current).not();
            "#,
        );

        let time = time_from_millis(0);

        let result: StepResult<'_, Snapshot> = verifier
            .step(&[snapshot(0, json::json!(false), time)], time)
            .unwrap();

        let (name, value) = result.properties().next().unwrap();
        assert_eq!(*name, "my_prop");
        assert!(matches!(value, eval::Value::True(_)));
    }

    #[test]
    fn test_property_evaluation_and() {
        let mut verifier = verifier(
            r#"
            import { now,  actions, extract  } from "@antithesishq/bombadil";
            export const _actions = actions(() => []);

            const foo = extract((state) => state.foo);
            const bar = extract((state) => state.bar);

            export const my_prop = now(() => foo.current).and(() => bar.current);
            "#,
        );

        let time = time_from_millis(0);

        let result: StepResult<Snapshot> = verifier
            .step(
                &[
                    snapshot(0, json::json!(true), time),
                    snapshot(1, json::json!(true), time),
                ],
                time,
            )
            .unwrap();

        let (name, value) = result.properties().next().unwrap();
        assert_eq!(*name, "my_prop");
        assert!(matches!(value, eval::Value::True(_)));
    }

    #[test]
    fn test_property_evaluation_or() {
        let mut verifier = verifier(
            r#"
            import { now, actions, extract  } from "@antithesishq/bombadil";
            export const _actions = actions(() => []);

            const foo = extract((state) => state.foo);
            const bar = extract((state) => state.bar);

            export const my_prop = now(() => foo.current).or(() => bar.current);
            "#,
        );

        let time = time_from_millis(0);

        let result: StepResult<Snapshot> = verifier
            .step(
                &[
                    snapshot(0, json::json!(false), time),
                    snapshot(1, json::json!(true), time),
                ],
                time,
            )
            .unwrap();

        let (name, value) = result.properties().next().unwrap();
        assert_eq!(*name, "my_prop");
        assert!(matches!(value, eval::Value::True(_)));
    }

    #[test]
    fn test_property_evaluation_implies() {
        let mut verifier = verifier(
            r#"
            import { now, actions, extract } from "@antithesishq/bombadil";
            export const _actions = actions(() => []);

            const foo = extract((state) => state.foo);
            const bar = extract((state) => state.bar);

            export const my_prop = now(() => foo.current).implies(() => bar.current);
            "#,
        );

        let time = time_from_millis(0);

        let result: StepResult<Snapshot> = verifier
            .step(
                &[
                    snapshot(0, json::json!(false), time),
                    snapshot(1, json::json!(false), time),
                ],
                time,
            )
            .unwrap();

        let (name, value) = result.properties().next().unwrap();
        assert_eq!(*name, "my_prop");
        assert!(matches!(value, eval::Value::True(_)));
    }

    #[test]
    fn test_property_evaluation_next() {
        let mut verifier = verifier(
            r#"
            import { next, actions, extract  } from "@antithesishq/bombadil";
            export const _actions = actions(() => []);

            const foo = extract((state) => state.foo);

            export const my_prop = next(() => foo.current === 1);
            "#,
        );

        for i in 0..=1 {
            let time = time_from_millis(i);
            let result: StepResult<Snapshot> = verifier
                .step(&[snapshot(0, json::json!(i), time)], time)
                .unwrap();

            let (name, value) = result.properties().next().unwrap();
            assert_eq!(*name, "my_prop");

            if i == 1 {
                assert!(matches!(value, eval::Value::True(_)));
            } else {
                match value {
                    eval::Value::Residual(residual) => {
                        match stop_default(residual, time) {
                            Some(StopDefault::True(_)) => {}
                            _ => panic!("should have a true stop default"),
                        }
                    }
                    _ => panic!("should be residual but was: {:?}", value),
                }
            }
        }
    }

    #[test]
    fn test_property_evaluation_always() {
        let mut verifier = verifier(
            r#"
            import { always, actions, extract } from "@antithesishq/bombadil";
            export const _actions = actions(() => []);

            const foo = extract((state) => state.foo);

            export const my_prop = always(() => foo.current < 100);
            "#,
        );

        for i in 0..=100 {
            let time = time_from_millis(0);
            let result: StepResult<Snapshot> = verifier
                .step(&[snapshot(0, json::json!(i), time)], time)
                .unwrap();

            let (name, value) = result.properties().next().unwrap();
            assert_eq!(*name, "my_prop");

            if i == 100 {
                assert!(matches!(
                    value,
                    eval::Value::False(
                        bombadil_ltl::violation::Violation::Always { .. },
                        _
                    )
                ))
            } else {
                match value {
                    eval::Value::Residual(residual) => {
                        match stop_default(residual, time) {
                            Some(StopDefault::True(_)) => {}
                            _ => panic!("should have a true stop default"),
                        }
                    }
                    _ => panic!("should be residual"),
                }
            }
        }

        // After the violation at i=100, the property should reset to
        // Residual when given a passing value.
        let time = time_from_millis(0);
        let result: StepResult<Snapshot> = verifier
            .step(&[snapshot(0, json::json!(0), time)], time)
            .unwrap();
        let (name, value) = result.properties().next().unwrap();
        assert_eq!(*name, "my_prop");
        assert!(
            matches!(value, eval::Value::Residual(_)),
            "expected Residual after reset, got: {:?}",
            value,
        );
    }

    #[test]
    fn test_property_evaluation_always_bounded() {
        let mut verifier = verifier(
            r#"
            import { always, actions, extract } from "@antithesishq/bombadil";
            export const _actions = actions(() => []);

            const foo = extract((state) => state.foo);

            export const my_prop = always(() => foo.current < 4).within(3, "milliseconds");
            "#,
        );

        for i in 0..10 {
            let time = time_from_millis(i);
            let result: StepResult<Snapshot> = verifier
                .step(&[snapshot(0, json::json!(i), time)], time)
                .unwrap();

            if let Some((name, value)) = result.properties().next() {
                assert_eq!(*name, "my_prop");

                if i < 4 {
                    match value {
                        eval::Value::Residual(residual) => {
                            match stop_default(residual, time) {
                                Some(StopDefault::True(_)) => {}
                                _ => {
                                    panic!("should have a true stop default")
                                }
                            }
                        }
                        other => {
                            panic!("should be residual but was: {:?}", other)
                        }
                    }
                } else {
                    assert!(matches!(value, eval::Value::True(_)));
                }
            } else {
                assert!(i > 4, "property should still be pending at i={}", i);
            }
        }
    }

    #[test]
    fn test_property_evaluation_eventually() {
        let mut verifier = verifier(
            r#"
            import { eventually, actions, extract  } from "@antithesishq/bombadil";
            export const _actions = actions(() => []);

            const foo = extract((state) => state.foo);

            export const my_prop = eventually(() => foo.current === 9);
            "#,
        );

        for i in 0..10 {
            let time = time_from_millis(i);
            let result: StepResult<Snapshot> = verifier
                .step(&[snapshot(0, json::json!(i), time)], time)
                .unwrap();

            let (name, value) = result.properties().next().unwrap();
            assert_eq!(*name, "my_prop");

            if i == 9 {
                assert!(matches!(value, eval::Value::True(_)));
            } else {
                match value {
                    eval::Value::Residual(residual) => {
                        match stop_default(residual, time) {
                            Some(StopDefault::False(_)) => {}
                            _ => panic!("should have a false stop default"),
                        }
                    }
                    _ => panic!("should be residual"),
                }
            }
        }
    }

    #[test]
    fn test_format_console_args() {
        assert_eq!(format_console_args(&[]), "");
        assert_eq!(
            format_console_args(&[JsValue::from(js_string!("hello"))]),
            "hello"
        );
        assert_eq!(
            format_console_args(&[
                JsValue::from(js_string!("count:")),
                JsValue::from(42),
                JsValue::from(true),
            ]),
            "count: 42 true"
        );
        assert_eq!(format_console_args(&[JsValue::undefined()]), "undefined");
        assert_eq!(format_console_args(&[JsValue::null()]), "null");
    }

    #[test]
    fn test_property_evaluation_eventually_bounded() {
        let mut verifier = verifier(
            r#"
            import { eventually, actions, extract  } from "@antithesishq/bombadil";
            export const _actions = actions(() => []);

            const foo = extract((state) => state.foo);

            export const my_prop = eventually(() => foo.current === 9).within(3, "milliseconds");
            "#,
        );

        for i in 0..10 {
            let time = time_from_millis(i);
            let result: StepResult<Snapshot> = verifier
                .step(&[snapshot(0, json::json!(i), time)], time)
                .unwrap();

            if let Some((name, value)) = result.properties().next() {
                assert_eq!(*name, "my_prop");

                if i < 4 {
                    match value {
                        eval::Value::Residual(residual) => {
                            match stop_default(residual, time) {
                                Some(StopDefault::False(_)) => {}
                                _ => {
                                    panic!("should have a false stop default")
                                }
                            }
                        }
                        other => {
                            panic!("should be residual but was: {:?}", other)
                        }
                    }
                } else {
                    assert!(matches!(value, eval::Value::False(_, _)));
                }
            } else {
                assert!(i > 4, "property should still be pending at i={}", i);
            }
        }
    }

    #[test]
    fn test_always_resets_after_violation() {
        let mut verifier = verifier(
            r#"
            import { always, actions, extract } from "@antithesishq/bombadil";
            export const _actions = actions(() => []);

            const foo = extract((state) => state.foo);

            export const my_prop = always(() => foo.current < 5);
            "#,
        );

        // Steps 0-4: Residual (passing)
        for i in 0..5 {
            let result: StepResult<Snapshot> = verifier
                .step(
                    &[snapshot(0, json::json!(i), time_from_millis(0))],
                    time_from_millis(0),
                )
                .unwrap();
            let (_, value) = result.properties().next().unwrap();
            assert!(
                matches!(value, eval::Value::Residual(_)),
                "expected Residual at i={}, got: {:?}",
                i,
                value,
            );
        }

        // Step with value 5: False (violation)
        let result: StepResult<Snapshot> = verifier
            .step(
                &[snapshot(0, json::json!(5), time_from_millis(0))],
                time_from_millis(0),
            )
            .unwrap();
        let (_, value) = result.properties().next().unwrap();
        assert!(
            matches!(value, eval::Value::False(_, _)),
            "expected False at value=5, got: {:?}",
            value,
        );

        // Step with value 0: should reset to Residual (not repeat False)
        let result: StepResult<Snapshot> = verifier
            .step(
                &[snapshot(0, json::json!(0), time_from_millis(0))],
                time_from_millis(0),
            )
            .unwrap();
        let (_, value) = result.properties().next().unwrap();
        assert!(
            matches!(value, eval::Value::Residual(_)),
            "expected Residual after reset, got: {:?}",
            value,
        );

        // Step with value 5 again: should produce a new False
        let result: StepResult<Snapshot> = verifier
            .step(
                &[snapshot(0, json::json!(5), time_from_millis(0))],
                time_from_millis(0),
            )
            .unwrap();
        let (_, value) = result.properties().next().unwrap();
        assert!(
            matches!(value, eval::Value::False(_, _)),
            "expected new False at value=5, got: {:?}",
            value,
        );
    }

    #[test]
    fn test_now_false_is_terminal() {
        let mut verifier = verifier(
            r#"
            import { now,  extract, actions  } from "@antithesishq/bombadil";
            export const _actions = actions(() => []);

            const foo = extract((state) => state.foo);

            export const my_prop = now(() => foo.current);
            "#,
        );

        let time = time_from_millis(0);

        // First step: False (no continuation)
        let result: StepResult<Snapshot> = verifier
            .step(&[snapshot(0, json::json!(false), time)], time)
            .unwrap();
        let (name, value) = result.properties().next().unwrap();
        assert_eq!(*name, "my_prop");
        assert!(
            matches!(value, eval::Value::False(_, None)),
            "expected terminal False, got: {:?}",
            value,
        );

        // Subsequent step: property is settled, no result emitted
        let result: StepResult<Snapshot> = verifier
            .step(&[snapshot(0, json::json!(true), time)], time)
            .unwrap();
        assert!(
            result.properties().next().is_none(),
            "expected no properties after terminal False, got: {:?}",
            result.properties,
        );
        assert!(result.all_definite);
    }

    #[test]
    fn test_always_bounded_continues_after_violation() {
        let mut verifier = verifier(
            r#"
            import { always, actions, extract } from "@antithesishq/bombadil";
            export const _actions = actions(() => []);

            const foo = extract((state) => state.foo);

            export const my_prop = always(() => foo.current < 10).within(5, "milliseconds");
            "#,
        );

        // At time 0, value 0: Residual
        let result: StepResult<Snapshot> = verifier
            .step(
                &[snapshot(0, json::json!(0), time_from_millis(0))],
                time_from_millis(0),
            )
            .unwrap();
        let (_, value) = result.properties().next().unwrap();
        assert!(matches!(value, eval::Value::Residual(_)));

        // At time 3ms, value 10: fails the always, but has continuation
        let result: StepResult<Snapshot> = verifier
            .step(
                &[snapshot(0, json::json!(10), time_from_millis(3))],
                time_from_millis(3),
            )
            .unwrap();
        let (_, value) = result.properties().next().unwrap();
        assert!(
            matches!(value, eval::Value::False(_, _)),
            "expected False at time 3ms, got: {:?}",
            value,
        );
        assert!(!result.all_definite);

        // At time 4ms, value 0: should be Residual (reset via continuation)
        let result: StepResult<Snapshot> = verifier
            .step(
                &[snapshot(0, json::json!(0), time_from_millis(4))],
                time_from_millis(4),
            )
            .unwrap();
        let (_, value) = result.properties().next().unwrap();
        assert!(
            matches!(value, eval::Value::Residual(_)),
            "expected Residual at time 4ms after reset, got: {:?}",
            value,
        );

        // At time 6ms (past the 5ms bound): should resolve to True
        let result: StepResult<Snapshot> = verifier
            .step(
                &[snapshot(0, json::json!(0), time_from_millis(6))],
                time_from_millis(6),
            )
            .unwrap();
        let (_, value) = result.properties().next().unwrap();
        assert!(
            matches!(value, eval::Value::True(_)),
            "expected True past the bound, got: {:?}",
            value,
        );
        assert!(result.all_definite);
    }

    #[test]
    fn test_action_generator_transformations() {
        let mut verifier = verifier(
            r#"
            import { actions, weighted } from "@antithesishq/bombadil";

            const numbers = weighted([
              [3, actions(() => [1, 2, 3])],
              [1, actions(() => [4])],
            ]);

            export const transformed = numbers
              .filter((n) => n !== 2)
              .map((n) => n * 10)
              .flatMap((n) => (n === 40 ? [n, n + 1] : [n]));
            "#,
        );

        let time = time_from_millis(0);
        let result: StepResult<json::Value> = verifier.step(&[], time).unwrap();

        let leaf = |n: i64| Tree::Leaf {
            value: json::json!(n),
        };
        let singleton = |n: i64| Tree::Branch {
            branches: vec![(1, leaf(n))],
        };
        assert_eq!(
            result.actions.prune(),
            Some(Tree::Branch {
                branches: vec![(
                    1,
                    Tree::Branch {
                        branches: vec![
                            (
                                3,
                                Tree::Branch {
                                    branches: vec![
                                        (1, singleton(10)),
                                        (1, singleton(30)),
                                    ],
                                },
                            ),
                            (
                                1,
                                Tree::Branch {
                                    branches: vec![(
                                        1,
                                        Tree::Branch {
                                            branches: vec![
                                                (1, leaf(40)),
                                                (1, leaf(41)),
                                            ],
                                        },
                                    )],
                                },
                            ),
                        ],
                    },
                )],
            })
        );
    }

    #[test]
    fn test_action_generator_fractional_weight() {
        let mut verifier = verifier(
            r#"
            import { actions } from "@antithesishq/bombadil";

            const nested = { branches: [[0.5, { value: 2 }]] };
            const tree = { branches: [[1, { value: 1 }], [2, nested]] };

            export const fractional = actions(() => tree);
            "#,
        );

        let result: Result<StepResult<json::Value>> =
            verifier.step(&[], time_from_millis(0));
        assert_eq!(
            result.err().map(|error| error.to_string()).as_deref(),
            Some(
                "action generator `fractional` returned an invalid action \
                 tree: invalid weight 0.5, expected an integer between 0 and \
                 65535 inclusive"
            ),
        );
    }

    #[test]
    fn test_action_generator_when() {
        let mut verifier = verifier(
            r#"
            import { actions } from "@antithesishq/bombadil";

            export const enabled = actions(() => [1]).when(true);

            export const disabled = actions(() => {
              throw new Error("should not run when disabled");
            }).when(() => false);
            "#,
        );

        let time = time_from_millis(0);
        let result: StepResult<json::Value> = verifier.step(&[], time).unwrap();

        assert_eq!(
            result.actions.prune(),
            Some(Tree::Branch {
                branches: vec![(
                    1,
                    Tree::Branch {
                        branches: vec![(
                            1,
                            Tree::Leaf {
                                value: json::json!(1)
                            }
                        )],
                    },
                )],
            })
        );
    }

    #[test]
    fn test_action_generator_when_cell() {
        let mut verifier = verifier(
            r#"
            import { actions, extract } from "@antithesishq/bombadil";

            const enabled = extract((state) => state.enabled);

            export const gated = actions(() => [1]).when(enabled);
            "#,
        );

        let mut step = |enabled: bool, millis: u64| {
            let time = time_from_millis(millis);
            let result: StepResult<json::Value> = verifier
                .step(&[snapshot(0, json::json!(enabled), time)], time)
                .unwrap();
            result.actions.prune()
        };

        assert!(step(true, 0).is_some());
        assert!(step(false, 1).is_none());
        assert!(step(true, 2).is_some());
    }

    #[test]
    fn test_charset_range_is_checked_when_loaded() {
        use crate::specification::{
            generators::StringGenerator, js::JsStringGenerator,
        };

        let load = |from: &str, to: &str| {
            let mut specification_file =
                NamedTempFile::with_suffix(".ts").unwrap();
            write!(
                specification_file,
                r#"
                import {{ actions }} from "@antithesishq/bombadil";
                import {{ CharSet }} from "@antithesishq/bombadil/actions";
                const set = CharSet.fromRange({from}, {to});
                export const types = actions(() => [{{ TypeText: {{ CharSet: set }} }}]);
                "#
            )
            .unwrap();
            let bundle_code = crate::specification::bundler::bundle(
                ".",
                &specification_file.path().display().to_string(),
            )
            .unwrap();
            let mut verifier = match Verifier::new(&bundle_code) {
                Ok(verifier) => verifier,
                Err(error) => {
                    let error = error.to_string();
                    let message = error.split(" (unknown at").next().unwrap();
                    return Some(message.to_string());
                }
            };
            // A range that loads must also convert when generated.
            let result: StepResult<json::Value> =
                verifier.step(&[], time_from_millis(0)).unwrap();
            let text = result.actions.values()[0]["TypeText"].clone();
            let generator: JsStringGenerator = json::from_value(text).unwrap();
            let converted: anyhow::Result<StringGenerator> =
                generator.try_into();
            converted.err().map(|error| error.to_string())
        };
        insta::assert_debug_snapshot!(
            [
                load("0xd7ff", "0xe000"),
                load("0xd800", "0xdfff"),
                load("0", "0x110000"),
                load("5", "4"),
                load("0", "-1"),
                load("0.5", "4"),
                load("-0", "-0"),
                load("Symbol()", "4"),
            ],
            @r#"
        [
            None,
            Some(
                "RangeError: charset range 0xd800 to 0xdfff has only surrogates (0xd800 to 0xdfff), which are not characters",
            ),
            Some(
                "RangeError: charset range 0x0 to 0x110000 ends above the last code point, 0x10ffff",
            ),
            Some(
                "RangeError: charset range 0x5 to 0x4 is empty",
            ),
            Some(
                "RangeError: charset range 0 to -1 must be of non-negative integers",
            ),
            Some(
                "RangeError: charset range 0.5 to 4 must be of non-negative integers",
            ),
            None,
            Some(
                "RangeError: charset range Symbol() to 4 must be of non-negative integers",
            ),
        ]
        "#
        );
    }

    #[test]
    fn test_is_action() {
        let mut verifier = verifier(
            r#"
            import { actions } from "@antithesishq/bombadil";
            import { isAction } from "@antithesishq/bombadil/actions";

            export const clicks = actions(() => [
              "Back",
              { Click: { x: 1 } },
              { TypeText: "a" },
            ]).filter((action) => isAction(action, "Click"));
            "#,
        );

        let time = time_from_millis(0);
        let result: StepResult<json::Value> = verifier.step(&[], time).unwrap();

        assert_eq!(
            result.actions.prune(),
            Some(Tree::Branch {
                branches: vec![(
                    1,
                    Tree::Branch {
                        branches: vec![(
                            1,
                            Tree::Leaf {
                                value: json::json!({ "Click": { "x": 1 } })
                            }
                        )],
                    },
                )],
            })
        );
    }

    #[test]
    fn test_charset_is() {
        let mut verifier = verifier(
            r#"
            import { actions } from "@antithesishq/bombadil";
            import { CharSet } from "@antithesishq/bombadil/actions";

            export const texts = actions(() => [
              {
                CharSet: CharSet.union(
                  CharSet.fromLiterals("\r", "\t"),
                  CharSet.fromRange(0x20, 0x7e),
                ),
              },
              { Regexp: "a" },
              "Email",
            ])
              .filter((text) => CharSet.is(text))
              .map((text) => ({
                CharSet: text.CharSet.filter((entry) =>
                  CharSet.Entry.is(entry, "Literal"),
                ),
              }));
            "#,
        );

        let time = time_from_millis(0);
        let result: StepResult<json::Value> = verifier.step(&[], time).unwrap();

        assert_eq!(
            result.actions.prune(),
            Some(Tree::Branch {
                branches: vec![(
                    1,
                    Tree::Branch {
                        branches: vec![(
                            1,
                            Tree::Leaf {
                                value: json::json!({ "CharSet": [
                                    { "Literal": "\r" },
                                    { "Literal": "\t" },
                                ] })
                            }
                        )],
                    },
                )],
            })
        );
    }
}
