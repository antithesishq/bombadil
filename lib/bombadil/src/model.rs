//! What a trace records about each step's actions (the available templates
//! and the one taken), so that action weights can be learned from traces.
//! Actions are identified by their template's `category_hash` under
//! [`StableHasher`].

use std::collections::{HashSet, VecDeque};
use std::hash::Hasher;
use std::io::{self, Write};
use std::iter;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anyhow::{Context, Result};
use bombadil_schema::{ActionKey, Time};
use rand::{RngExt, TryRng};
use serde::{Deserialize, Serialize};

use crate::driver::ActionTemplate;
use crate::render::Formatted;
use crate::tree::Leaves;
use stdx::hash::StableHasher;

/// What a trace records about each step for training.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct StepModel {
    /// Key ([`action_key`]) of each available action template, with the
    /// probability the spec weights give it.
    pub actions_available: Vec<(ActionKey, f64)>,
    /// Key of the template that generated the action leading to this
    /// state.
    pub action_taken: Option<ActionKey>,
}

impl StepModel {
    pub fn new<A, T: ActionTemplate<A>>(
        actions_available: &Leaves<'_, T>,
        action_taken: Option<ActionKey>,
    ) -> Self {
        let actions_available = actions_available
            .as_slice()
            .iter()
            .map(|(template, probability)| {
                (action_key(*template), *probability)
            })
            .collect();
        StepModel {
            actions_available,
            action_taken,
        }
    }
}

/// An action and the key of the template it came from.
#[derive(Clone, Debug, PartialEq)]
pub struct Picked<A> {
    pub action: A,
    pub template: ActionKey,
}

impl<A> Picked<A> {
    pub fn generate<R: TryRng + RngExt>(
        template: &impl ActionTemplate<A>,
        rng: &mut R,
    ) -> Self {
        Picked {
            action: template.generate(rng),
            template: action_key(template),
        }
    }
}

/// An action read back from a trace, for replay.
#[derive(Clone, Debug, PartialEq)]
pub struct Recorded<A> {
    pub action: A,
    /// The trace's `action_taken`: the key of the template the action
    /// was credited to. `None` for traces that don't record it.
    pub template: Option<ActionKey>,
    /// How long a wait took.
    pub waited: Option<Duration>,
}

impl<A> Recorded<A> {
    pub fn map<B>(self, f: impl FnOnce(A) -> B) -> Recorded<B> {
        Recorded {
            action: f(self.action),
            template: self.template,
            waited: self.waited,
        }
    }
}

/// How a run ended, if not with a state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StepError {
    Stalled,
    TimeLimit,
    Interrupted,
    Failed {
        message: String,
    },
    /// A kind that this version doesn't know.
    #[serde(other)]
    Unknown,
}

impl std::fmt::Display for StepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StepError::Stalled => write!(f, "the driver stalled"),
            StepError::TimeLimit => write!(f, "the time limit was reached"),
            StepError::Interrupted => write!(f, "the run was interrupted"),
            StepError::Failed { message } => {
                write!(f, "the run errored: {message}")
            }
            StepError::Unknown => write!(f, "unknown"),
        }
    }
}

/// The error record of a trace: how the run ended, and the last action if
/// no state followed it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceError<A> {
    pub action: Option<A>,
    #[serde(default)]
    pub action_template_key: Option<ActionKey>,
    pub error: StepError,
}

impl<A> TraceError<A> {
    /// The last action, which took no time if it was a wait.
    pub fn recorded(
        self,
        is_wait: impl FnOnce(&A) -> bool,
    ) -> Option<Recorded<A>> {
        self.action.map(|action| Recorded {
            waited: is_wait(&action).then_some(Duration::ZERO),
            action,
            template: self.action_template_key,
        })
    }
}

/// Key of the template to credit for a replayed action, or `None` if no
/// available template accepts it.
///
/// The recorded key wins if a template with that key accepts the action.
/// Otherwise the first accepting template is credited, which is a guess
/// when several accept: the action alone can't tell them apart. That
/// happens when the trace has no key, or no accepting template has it: a
/// shrunk sequence, a changed spec, or a click on an element whose
/// fingerprint changed (the key hashes the whole fingerprint, accepting
/// matches it loosely).
pub fn accepting_key<A, T: ActionTemplate<A>>(
    actions_available: &Leaves<'_, T>,
    recorded: &Recorded<A>,
) -> Option<ActionKey> {
    let templates = || {
        actions_available
            .as_slice()
            .iter()
            .map(|(template, _)| *template)
    };
    if let Some(key) = recorded.template
        && templates().any(|template| {
            action_key(template) == key && template.accepts(&recorded.action)
        })
    {
        return Some(key);
    }
    templates()
        .find(|template| template.accepts(&recorded.action))
        .map(action_key)
}

/// How many times longer than the original a replay waits for the next
/// action.
const WAIT_DURATION_FACTOR_MAX: f64 = 1.5;

/// Key of the template to keep waiting with, for as long as the original
/// did, or longer unless `next` is available.
pub fn waiting_key<A, T: ActionTemplate<A>>(
    actions_available: &Leaves<'_, T>,
    wait: &Recorded<A>,
    waited_original: Duration,
    next: Option<&Recorded<A>>,
    waited: Duration,
) -> Option<ActionKey> {
    let next_available = next
        .is_some_and(|next| accepting_key(actions_available, next).is_some());
    let waited_max = if next_available {
        waited_original
    } else {
        waited_original.mul_f64(WAIT_DURATION_FACTOR_MAX)
    };
    if waited < waited_max {
        accepting_key(actions_available, wait)
    } else {
        None
    }
}

/// Recorded actions being replayed in order, with consecutive waits as one,
/// since how many states a wait takes varies between runs.
#[derive(Debug)]
pub struct Replay<A> {
    actions: VecDeque<Recorded<A>>,
    /// When the wait at the front started.
    waiting_since: Option<Time>,
}

/// No available template accepts `original`.
#[derive(Debug, PartialEq)]
pub struct Diverged<A> {
    pub original: Recorded<A>,
    /// How long the replay and the original waited before it.
    pub waited: Option<(Duration, Duration)>,
}

impl<A> std::fmt::Display for Diverged<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "reproduction and original test diverged")?;
        if let Some((waited, waited_original)) = self.waited {
            write!(
                f,
                " after waiting {} (originally {})",
                Formatted(&waited),
                Formatted(&waited_original)
            )?;
        }
        write!(f, "!")
    }
}

impl<A> Replay<A> {
    pub fn new(recorded: impl IntoIterator<Item = Recorded<A>>) -> Self {
        let mut actions: VecDeque<Recorded<A>> = VecDeque::new();
        for recorded in recorded {
            match (
                actions.back_mut().and_then(|last| last.waited.as_mut()),
                recorded.waited,
            ) {
                (Some(waited), Some(more)) => *waited += more,
                _ => actions.push_back(recorded),
            }
        }
        Replay {
            actions,
            waiting_since: None,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }

    /// The action to apply at `now`, or `None` when none remain.
    pub fn next<T: ActionTemplate<A>>(
        &mut self,
        actions_available: &Leaves<'_, T>,
        now: Time,
    ) -> Result<Option<Picked<A>>, Diverged<A>>
    where
        A: Clone,
    {
        let mut waited_before = None;
        if let Some(wait) = self.actions.front()
            && let Some(waited_original) = wait.waited
        {
            let since = *self.waiting_since.get_or_insert(now);
            let waited = now.duration_since(since).unwrap_or_default();
            if let Some(template) = waiting_key(
                actions_available,
                wait,
                waited_original,
                self.actions.get(1),
                waited,
            ) {
                return Ok(Some(Picked {
                    action: wait.action.clone(),
                    template,
                }));
            }
            self.actions.pop_front();
            self.waiting_since = None;
            waited_before = Some((waited, waited_original));
        }
        let Some(original) = self.actions.pop_front() else {
            return Ok(None);
        };
        match accepting_key(actions_available, &original) {
            Some(template) => Ok(Some(Picked {
                action: original.action,
                template,
            })),
            None => Err(Diverged {
                original,
                waited: waited_before,
            }),
        }
    }
}

/// The table that `--action-templates` writes. It maps each action key in a
/// trace's `actions_available` to a template, in the order the keys were first
/// seen. Several templates can share a key (see `category_hash`), and the table
/// keeps the first one.
#[derive(Clone, Debug)]
pub struct TemplateRegistry(Arc<Mutex<TemplateTable>>);

#[derive(Debug)]
struct TemplateTable {
    keys: HashSet<ActionKey>,
    /// Gets a row for each new key.
    rows_new: Option<mpsc::Sender<Vec<u8>>>,
}

#[derive(Serialize)]
struct TemplateRow<'a, T> {
    key: ActionKey,
    template: &'a T,
}

impl TemplateRegistry {
    /// Returns a registry and a channel. Each new key is sent on the channel as
    /// a line of JSON, `{"key": …, "template": …}`, until
    /// [`TemplateRegistry::close`] is called.
    pub fn with_channel() -> (Self, mpsc::Receiver<Vec<u8>>) {
        let (sender, receiver) = mpsc::channel();
        let table = TemplateTable {
            keys: HashSet::new(),
            rows_new: Some(sender),
        };
        (TemplateRegistry(Arc::new(Mutex::new(table))), receiver)
    }

    /// Closes the channel of [`TemplateRegistry::with_channel`].
    pub fn close(&self) {
        self.lock().rows_new = None;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, TemplateTable> {
        self.0.lock().expect("template registry poisoned")
    }

    /// Records the templates in `leaves` whose keys we haven't seen.
    pub fn record<A, T: ActionTemplate<A> + Serialize>(
        &self,
        leaves: &Leaves<'_, T>,
    ) -> Result<()> {
        let mut unseen = Vec::new();
        {
            let table = self.lock();
            for (template, _) in leaves.as_slice() {
                let key = action_key(*template);
                if !table.keys.contains(&key) {
                    unseen.push((key, *template, Vec::new()));
                }
            }
        }
        if unseen.is_empty() {
            return Ok(());
        }

        // Serialize outside the lock. Other runs take it at every step.
        for (key, template, row) in &mut unseen {
            serde_json::to_writer(
                &mut *row,
                &TemplateRow {
                    key: *key,
                    template: *template,
                },
            )
            .context("serializing an action template")?;
            row.push(b'\n');
        }

        let table = &mut *self.lock();
        for (key, _, row) in unseen {
            if table.keys.insert(key)
                && let Some(rows_new) = &table.rows_new
            {
                // If the receiver is gone, writing failed and the writer
                // reports it.
                let _ = rows_new.send(row);
            }
        }
        Ok(())
    }
}

/// Writes rows until the channel closes. Flushes whenever the channel is empty.
pub fn write_template_rows(
    rows_new: mpsc::Receiver<Vec<u8>>,
    writer: impl io::Write,
) -> io::Result<()> {
    let mut writer = io::BufWriter::new(writer);
    while let Ok(row) = rows_new.recv() {
        for row in iter::once(row).chain(rows_new.try_iter()) {
            writer.write_all(&row)?;
        }
        writer.flush()?;
    }
    Ok(())
}

/// The template's `category_hash` under [`StableHasher`].
pub fn action_key<A>(template: &impl ActionTemplate<A>) -> ActionKey {
    let mut hasher = StableHasher::default();
    template.category_hash(&mut hasher);
    ActionKey(hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::Tree;
    use crate::tree::Weight;
    use hegel::TestCase;
    use hegel::generators::{booleans, integers};
    use std::convert::Infallible;

    #[derive(Clone, Debug, PartialEq)]
    struct Key(&'static str);

    impl ActionTemplate<Key> for Key {
        fn generate<R: rand::TryRng + rand::RngExt>(&self, _: &mut R) -> Key {
            self.clone()
        }
        fn accepts(&self, original: &Key) -> bool {
            self == original
        }
        fn category_hash<H: Hasher>(&self, hasher: &mut H) {
            hasher.write(self.0.as_bytes());
        }
    }

    const NAMES: [&str; 9] = ["a", "b", "c", "d", "e", "f", "g", "h", "i"];

    /// A tree of distinct templates, named in depth-first order. Branches
    /// may be empty, and weights are positive so that every leaf of the
    /// pruned tree can be picked.
    fn trees(tc: &TestCase, depth: usize, next_leaf: &mut usize) -> Tree<Key> {
        if depth == 0 || tc.draw_silent(booleans()) {
            let value = Key(NAMES[*next_leaf]);
            *next_leaf += 1;
            return Tree::Leaf { value };
        }
        let size = tc.draw_silent(integers::<usize>().max_value(3));
        let branches = (0..size)
            .map(|_| {
                let weight = tc.draw_silent(integers::<Weight>().min_value(1));
                (weight, trees(tc, depth - 1, next_leaf))
            })
            .collect();
        Tree::Branch { branches }
    }

    fn generated_tree(tc: &TestCase) -> Tree<Key> {
        let tree = trees(tc, 2, &mut 0);
        tc.note(&format!("tree: {tree:?}"));
        tree
    }

    const GROUP_MAX: u8 = 2;

    #[derive(Clone, Debug, PartialEq)]
    struct Group(u8);

    /// Templates of a group generate and accept the same action. The key
    /// is the name alone.
    #[derive(Clone, Debug, PartialEq, Serialize)]
    struct Overlapping {
        name: &'static str,
        group: u8,
    }

    impl ActionTemplate<Group> for Overlapping {
        fn generate<R: rand::TryRng + rand::RngExt>(&self, _: &mut R) -> Group {
            Group(self.group)
        }
        fn accepts(&self, original: &Group) -> bool {
            self.group == original.0
        }
        fn category_hash<H: Hasher>(&self, hasher: &mut H) {
            hasher.write(self.name.as_bytes());
        }
    }

    /// A tree of templates in a few groups, so several accept the same
    /// action. Also returns them in depth-first order.
    fn overlapping_tree(
        tc: &TestCase,
    ) -> (Tree<Overlapping>, Vec<Overlapping>) {
        let mut templates = vec![];
        let tree = trees(tc, 2, &mut 0)
            .try_map(&mut |Key(name)| {
                let group = tc.draw_silent(integers().max_value(GROUP_MAX));
                let template = Overlapping { name, group };
                templates.push(template.clone());
                Ok::<_, Infallible>(template)
            })
            .unwrap();
        tc.note(&format!("tree: {tree:?}"));
        (tree, templates)
    }

    #[hegel::test]
    fn actions_available_are_the_leaves_in_order(tc: TestCase) {
        let mut leaf_count = 0;
        let tree = trees(&tc, 2, &mut leaf_count);
        tc.note(&format!("tree: {tree:?}"));

        let model = StepModel::new(&tree.leaves(), None);
        let keys: Vec<ActionKey> = model
            .actions_available
            .iter()
            .map(|(key, _)| *key)
            .collect();
        let expected: Vec<ActionKey> = NAMES[..leaf_count]
            .iter()
            .map(|name| action_key(&Key(name)))
            .collect();
        assert_eq!(keys, expected);
    }

    #[hegel::test]
    fn actions_available_probabilities_sum_to_one(tc: TestCase) {
        let model = StepModel::new(&generated_tree(&tc).leaves(), None);
        tc.assume(!model.actions_available.is_empty());
        let total: f64 = model
            .actions_available
            .iter()
            .map(|(_, probability)| *probability)
            .sum();
        assert!((total - 1.0).abs() < 1e-9, "total is {total}");
    }

    #[hegel::test]
    fn picked_and_replayed_actions_have_the_key_of_their_template(
        tc: TestCase,
    ) {
        let tree = generated_tree(&tc);
        let leaves = tree.leaves();
        tc.assume(!leaves.as_slice().is_empty());
        let index =
            tc.draw(integers::<usize>().max_value(leaves.as_slice().len() - 1));
        let template = leaves.as_slice()[index].0;

        let picked = Picked::generate(template, &mut rand::rng());
        assert_eq!(picked.template, action_key(template));
        for recorded_key in [Some(picked.template), None] {
            let recorded = Recorded {
                action: picked.action.clone(),
                template: recorded_key,
                waited: None,
            };
            assert_eq!(
                accepting_key(&leaves, &recorded),
                Some(picked.template)
            );
            let unavailable = Recorded {
                action: Key("other"),
                template: recorded_key,
                waited: None,
            };
            assert_eq!(accepting_key(&leaves, &unavailable), None);
        }
    }

    #[hegel::test]
    fn replayed_action_is_credited_to_the_accepting_template_with_its_key(
        tc: TestCase,
    ) {
        let (tree, templates) = overlapping_tree(&tc);
        tc.assume(!templates.is_empty());
        let template = &templates
            [tc.draw(integers::<usize>().max_value(templates.len() - 1))];
        let recorded = Recorded {
            action: template.generate(&mut rand::rng()),
            template: Some(action_key(template)),
            waited: None,
        };

        assert_eq!(
            accepting_key(&tree.leaves(), &recorded),
            Some(action_key(template))
        );
    }

    #[hegel::test]
    fn replayed_action_is_credited_to_the_first_accepting_template_otherwise(
        tc: TestCase,
    ) {
        let (tree, templates) = overlapping_tree(&tc);
        let action = Group(tc.draw(integers().max_value(GROUP_MAX)));
        // No key, an unknown key, or the key of a template that rejects
        // the action.
        let rejecting: Vec<&Overlapping> = templates
            .iter()
            .filter(|template| !template.accepts(&action))
            .collect();
        let choice =
            tc.draw(integers::<usize>().max_value(rejecting.len() + 1));
        let recorded_key = match choice.checked_sub(2) {
            Some(index) => Some(action_key(rejecting[index])),
            None if choice == 1 => Some(action_key(&Key("other"))),
            None => None,
        };
        let recorded = Recorded {
            action: action.clone(),
            template: recorded_key,
            waited: None,
        };

        let expected = templates
            .iter()
            .find(|template| template.accepts(&action))
            .map(action_key);
        assert_eq!(accepting_key(&tree.leaves(), &recorded), expected);
    }

    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct Row {
        key: ActionKey,
        template: RowTemplate,
    }

    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct RowTemplate {
        name: String,
        group: u8,
    }

    // `Overlapping` templates with the same name share a key regardless of
    // group, so the table must keep the group it saw first.
    #[hegel::test]
    fn template_table_holds_the_first_template_of_each_key_in_order(
        tc: TestCase,
    ) {
        let (registry, rows_new) = TemplateRegistry::with_channel();
        let mut expected: Vec<Row> = vec![];
        for _ in 0..tc.draw(integers::<usize>().max_value(4)) {
            let size = tc.draw(integers::<usize>().max_value(6));
            let branches = (0..size)
                .map(|_| {
                    let name = tc
                        .draw(hegel::generators::sampled_from(NAMES.to_vec()));
                    let group = tc.draw(integers::<u8>().max_value(GROUP_MAX));
                    let value = Overlapping { name, group };
                    let key = action_key(&value);
                    if expected.iter().all(|row| row.key != key) {
                        expected.push(Row {
                            key,
                            template: RowTemplate {
                                name: name.to_string(),
                                group,
                            },
                        });
                    }
                    (1, Tree::Leaf { value })
                })
                .collect();
            let tree = Tree::Branch { branches };
            registry.record(&tree.leaves()).unwrap();
        }
        registry.close();

        let mut table = vec![];
        write_template_rows(rows_new, &mut table).unwrap();
        let rows: Vec<Row> = std::str::from_utf8(&table)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(rows, expected);
    }

    #[test]
    fn action_key_is_fnv1a64() {
        assert_eq!(action_key(&Key("a")), ActionKey(0xaf63_dc4c_8601_ec8c));
        assert_eq!(
            action_key(&Key("foobar")),
            ActionKey(0x8594_4171_f739_67e8)
        );
    }
}
