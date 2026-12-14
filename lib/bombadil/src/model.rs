//! What a trace records about each step's actions, and the action weights
//! learned from traces. Training recomputes the action and state keys from
//! traces, so a change to how either is hashed invalidates weights files.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::hash::Hasher;
use std::io::{self, Write};
use std::iter;
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use anyhow::{Context, Result, bail};
use bombadil_schema::ActionKey;
use rand::rngs::StdRng;
use rand::{RngExt, SeedableRng, TryRng};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::driver::{ActionTemplate, RunState};
use crate::specification::domain::Snapshot;
use crate::tree::Leaves;
use stdx::hash::{FNV_OFFSET, StableHasher, fnv1a64_from};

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
}

impl<A> Recorded<A> {
    pub fn map<B>(self, f: impl FnOnce(A) -> B) -> Recorded<B> {
        Recorded {
            action: f(self.action),
            template: self.template,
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
    pub fn recorded(self) -> Option<Recorded<A>> {
        self.action.map(|action| Recorded {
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

/// The hash of a sequence of string features: FNV-1a over the features,
/// each followed by a newline, then SplitMix64's finalizer. `None` for no
/// features.
pub fn feature_hash<'a>(
    features: impl IntoIterator<Item = &'a str>,
) -> Option<u64> {
    let mut features = features.into_iter();
    let mut hasher = FeatureHasher::new(features.next()?.as_bytes());
    for feature in features {
        hasher.feature(feature.as_bytes());
    }
    Some(hasher.finish())
}

#[derive(Clone, Copy, Debug)]
pub struct FeatureHasher(u64);

impl FeatureHasher {
    pub fn new(feature: &[u8]) -> Self {
        let mut hasher = FeatureHasher(FNV_OFFSET);
        hasher.feature(feature);
        hasher
    }

    pub fn feature(&mut self, feature: &[u8]) {
        self.0 = fnv1a64_from(self.0, feature.iter().copied());
        self.0 = fnv1a64_from(self.0, *b"\n");
    }

    pub fn finish(self) -> u64 {
        mix64(self.0)
    }
}

fn mix64(x: u64) -> u64 {
    let mut h = x.wrapping_add(0x9e3779b97f4a7c15);
    h = (h ^ (h >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    h = (h ^ (h >> 27)).wrapping_mul(0x94d049bb133111eb);
    h ^ (h >> 31)
}

struct LineHasher {
    hash: u64,
    lines: bool,
}

impl LineHasher {
    fn new() -> Self {
        LineHasher {
            hash: FNV_OFFSET,
            lines: false,
        }
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.hash = fnv1a64_from(self.hash, bytes.iter().copied());
    }

    fn line_end(&mut self) {
        self.bytes(b"\n");
        self.lines = true;
    }

    fn finish(self) -> Option<u64> {
        self.lines.then(|| mix64(self.hash))
    }
}

impl Write for LineHasher {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.bytes(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

enum Segment<'a> {
    Root,
    Key(&'a str),
    Index(usize),
}

/// The hash of a snapshot's scalar leaves, one `path=value` line each, with
/// object entries in key order. `None` if there are no scalars.
fn snapshot_hash(value: &serde_json::Value, path: &mut String) -> Option<u64> {
    let mut hasher = LineHasher::new();
    path.clear();
    // Each entry holds the length of its parent's path, so popping an entry
    // also leaves the subtree visited before it.
    let mut stack = vec![(0, Segment::Root, value)];
    while let Some((parent, segment, value)) = stack.pop() {
        path.truncate(parent);
        if parent > 0 {
            path.push('.');
        }
        match segment {
            Segment::Root => {}
            Segment::Key(key) => path.push_str(key),
            Segment::Index(index) => {
                write!(path, "{index}").expect("writing to a String")
            }
        }
        let parent = path.len();
        match value {
            serde_json::Value::Object(map) => {
                let start = stack.len();
                stack.extend(
                    map.iter()
                        .map(|(key, item)| (parent, Segment::Key(key), item)),
                );
                stack[start..].sort_unstable_by(|(_, a, _), (_, b, _)| match (
                    a, b,
                ) {
                    (Segment::Key(a), Segment::Key(b)) => b.cmp(a),
                    _ => unreachable!("object entries have keys"),
                });
            }
            serde_json::Value::Array(items) => {
                stack.extend(items.iter().enumerate().rev().map(
                    |(index, item)| (parent, Segment::Index(index), item),
                ));
            }
            scalar => {
                hasher.bytes(path.as_bytes());
                hasher.bytes(b"=");
                serde_json::to_writer(&mut hasher, scalar)
                    .expect("writing to a hasher");
                hasher.line_end();
            }
        }
    }
    hasher.finish()
}

const SNAPSHOT_PREFIX: &str = "snapshot.";

fn component_hash(
    name: &str,
    state: &(impl RunState + ?Sized),
    snapshots: &[Snapshot],
    path: &mut String,
) -> Option<u64> {
    match name.strip_prefix(SNAPSHOT_PREFIX) {
        Some(name) => snapshots
            .iter()
            .rev()
            .filter(|snapshot| {
                !snapshot.excluded && snapshot.name.as_deref() == Some(name)
            })
            .find_map(|snapshot| snapshot_hash(&snapshot.value, path)),
        None => state.hashes().get(name).copied(),
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyLookup {
    #[serde(default)]
    components: Vec<String>,
    /// Goal components with their idle values (`null` means absent). A goal is
    /// active when its hash is present and differs from the idle value.
    #[serde(default)]
    goals: BTreeMap<String, Option<u64>>,
}

impl KeyLookup {
    fn new(
        mut components: Vec<String>,
        goals: BTreeMap<String, Option<u64>>,
    ) -> Result<Self> {
        if components.is_empty() && goals.is_empty() {
            bail!("the key names no components and no goals");
        }
        components.sort_unstable();
        if let Some(pair) =
            components.windows(2).find(|pair| pair[0] == pair[1])
        {
            bail!("the key names the component {} twice", pair[0]);
        }
        Ok(KeyLookup { components, goals })
    }

    fn unservable<'a>(
        &'a self,
        snapshots: &'a [Snapshot],
    ) -> impl Iterator<Item = &'a str> {
        self.components
            .iter()
            .chain(self.goals.keys())
            .map(String::as_str)
            .filter(|component| {
                component.strip_prefix(SNAPSHOT_PREFIX).is_some_and(|name| {
                    !snapshots.iter().any(|snapshot| {
                        !snapshot.excluded
                            && snapshot.name.as_deref() == Some(name)
                    })
                })
            })
    }
}

/// The key of a state. If any goal is active, the key is made from the active
/// goals only. Otherwise it is made from the structural components that are
/// present. Returns `None` if none are.
fn state_key<'a>(
    lookup: &'a KeyLookup,
    mut hash_of: impl FnMut(&'a str) -> Option<u64>,
) -> Option<u64> {
    let mut hasher = LineHasher::new();
    let mut line = |name: &str, hash: u64| {
        hasher.bytes(name.as_bytes());
        hasher.bytes(b"=");
        hasher.bytes(&hex_digits(hash));
        hasher.line_end();
    };
    let mut active = false;
    for (name, idle) in &lookup.goals {
        if let Some(hash) = hash_of(name)
            && Some(hash) != *idle
        {
            line(name, hash);
            active = true;
        }
    }
    if !active {
        for name in &lookup.components {
            if let Some(hash) = hash_of(name) {
                line(name, hash);
            }
        }
    }
    hasher.finish()
}

fn hex_digits(value: u64) -> [u8; 16] {
    let mut digits = [0; 16];
    for (index, digit) in digits.iter_mut().enumerate() {
        let nibble = (value >> (60 - 4 * index)) & 0xf;
        *digit = b"0123456789abcdef"[nibble as usize];
    }
    digits
}

fn parse_state_key(digits: &str) -> Result<u64> {
    if digits.len() != 16
        || !digits
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    {
        bail!("state key {digits:?} is not 16 lowercase hex digits");
    }
    Ok(u64::from_str_radix(digits, 16)?)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Policy {
    #[default]
    Replace,
    /// Scale the spec's probabilities by the learned weights. Actions with
    /// equal learned weights keep their relative probabilities from the spec.
    Prior,
}

#[derive(Deserialize)]
#[serde(bound(deserialize = "T: Deserialize<'de>"))]
struct WeightsFile<T> {
    #[serde(default = "epsilon_default")]
    epsilon: Probability,
    #[serde(default)]
    policy: Policy,
    key: KeyLookup,
    states: HashMap<String, Vec<Entry>>,
    #[serde(default)]
    next: Option<HashMap<String, HashMap<ActionKey, String>>>,
    #[serde(default)]
    templates: HashMap<ActionKey, T>,
}

#[derive(Deserialize)]
struct Entry {
    actions: Vec<ActionKey>,
    weight: LearnedWeight,
}

fn epsilon_default() -> Probability {
    0.1
}

/// A weight from the weights file. Only its ratio to the other weights in the
/// same state matters.
type LearnedWeight = f64;
type Probability = f64;

/// Indexes into `Weights::states`, `templates`, `sequences` and `steps`.
type StateIndex = u32;
type TemplateIndex = u32;
type SequenceIndex = u32;
type StepIndex = u32;
/// Index of a [`LearnedAction`] within its state.
type ActionIndex = u32;

/// The rest of an entry with several actions. The first action is the
/// [`LearnedAction`] that owns the sequence.
struct LearnedSequence {
    weight: LearnedWeight,
    steps: Range<StepIndex>,
}

#[derive(Clone, Copy)]
struct Step {
    key: ActionKey,
    template: Option<TemplateIndex>,
}

/// All entries in a state that start with the same action.
struct LearnedAction {
    key: ActionKey,
    /// Sum of the weights of all the entries.
    weight_total: LearnedWeight,
    /// Weight of the entry that is only this action, 0 if there is none.
    weight_alone: LearnedWeight,
    state_next: Option<StateIndex>,
    template: Option<TemplateIndex>,
    sequences: Range<SequenceIndex>,
}

/// A learned state has weighted entries. Each entry is a sequence of one or
/// more actions.
///
/// Entries are grouped by their first action, and an available action is
/// picked by the summed weight of its group. An action with no entries gets
/// the mean of the groups in the state. An action the spec gives zero
/// probability stays disabled.
///
/// When the picked entry has more actions, they are picked next, in order,
/// for as long as each one is offered.
///
/// If the spec doesn't offer a learned action's template itself, the action is
/// served through an offered template that contains it
/// ([`ActionTemplate::contains`]). The containing template then keeps only its
/// `epsilon` share, unless it has a learned weight of its own.
pub struct Weights<T> {
    /// Share of probability kept by the fallback distribution: the spec's for
    /// [`Policy::Prior`], and for [`Policy::Replace`] uniform over the offered
    /// actions and the finer ones served through them. Sequences get none of
    /// this share.
    epsilon: Probability,
    policy: Policy,
    lookup: KeyLookup,
    states_index: HashMap<u64, StateIndex>,
    states: Vec<Vec<LearnedAction>>,
    sequences: Vec<LearnedSequence>,
    steps: Vec<Step>,
    templates: Vec<T>,
    unservable_checked: AtomicBool,
}

impl<T> std::fmt::Debug for Weights<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Weights")
            .field("states", &self.states.len())
            .finish_non_exhaustive()
    }
}

impl<T> Weights<T> {
    const FORMAT: u32 = 5;
    const FILE_BYTES_MAX: u64 = 256 << 20;

    pub fn load<A>(path: &Path) -> Result<Arc<Self>>
    where
        T: ActionTemplate<A> + DeserializeOwned,
    {
        let text = stdx::fs::read_to_string_bounded(path, Self::FILE_BYTES_MAX)
            .with_context(|| format!("reading weights {}", path.display()))?;
        let weights = Self::parse(&text)
            .with_context(|| format!("parsing weights {}", path.display()))?;
        Ok(Arc::new(weights))
    }

    pub fn parse<A>(text: &str) -> Result<Self>
    where
        T: ActionTemplate<A> + DeserializeOwned,
    {
        #[derive(Deserialize)]
        struct Header {
            format: u32,
        }
        let Header { format } = serde_json::from_str(text)?;
        if format != Self::FORMAT {
            bail!(
                "unsupported weights format {format} (expected {})",
                Self::FORMAT
            );
        }
        let mut file: WeightsFile<T> = serde_json::from_str(text)?;
        if !(0.0..=1.0).contains(&file.epsilon) {
            bail!("epsilon must be within [0, 1], got {}", file.epsilon);
        }
        let lookup = KeyLookup::new(file.key.components, file.key.goals)?;

        let mut templates = Vec::with_capacity(file.templates.len());
        let mut templates_index = HashMap::with_capacity(file.templates.len());
        for (key, template) in file.templates {
            // A mismatch means training hashes templates differently than
            // this build, and then no learned weight would apply.
            let key_here = action_key(&template);
            if key_here != key {
                bail!(
                    "the template of action {key} has the key {key_here} \
                     in this version of bombadil"
                );
            }
            templates_index.insert(key, templates.len() as TemplateIndex);
            templates.push(template);
        }

        let listed = |keys: &[ActionKey]| {
            let keys: Vec<String> =
                keys.iter().map(ToString::to_string).collect();
            keys.join(", ")
        };
        let mut states_index = HashMap::with_capacity(file.states.len());
        let mut states = Vec::with_capacity(file.states.len());
        let mut sequences = Vec::new();
        let mut steps = Vec::new();
        for (state, entries) in &mut file.states {
            // Sorting puts entries with the same first action next to each
            // other, and makes the order independent of the file.
            entries.sort_unstable_by(|a, b| a.actions.cmp(&b.actions));
            let mut actions: Vec<LearnedAction> =
                Vec::with_capacity(entries.len());
            for (index, entry) in entries.iter().enumerate() {
                let Some((first, rest)) = entry.actions.split_first() else {
                    bail!("state {state}: an entry has no actions");
                };
                if !(entry.weight.is_finite() && entry.weight >= 0.0) {
                    bail!(
                        "state {state}: the weight of [{}] is {}, which is \
                         not a non-negative number",
                        listed(&entry.actions),
                        entry.weight
                    );
                }
                if index > 0 && entries[index - 1].actions == entry.actions {
                    bail!(
                        "state {state}: two entries are [{}]",
                        listed(&entry.actions)
                    );
                }
                if actions.last().is_none_or(|action| action.key != *first) {
                    let start = sequences.len() as SequenceIndex;
                    actions.push(LearnedAction {
                        key: *first,
                        weight_total: 0.0,
                        weight_alone: 0.0,
                        state_next: None,
                        template: templates_index.get(first).copied(),
                        sequences: start..start,
                    });
                }
                let action = actions.last_mut().expect("pushed above");
                action.weight_total += entry.weight;
                if !action.weight_total.is_finite() {
                    bail!(
                        "state {state}: the weights of the entries that \
                         start with {first} don't have a finite sum"
                    );
                }
                if rest.is_empty() {
                    action.weight_alone = entry.weight;
                    continue;
                }
                let start = steps.len() as StepIndex;
                steps.extend(rest.iter().map(|key| Step {
                    key: *key,
                    template: templates_index.get(key).copied(),
                }));
                sequences.push(LearnedSequence {
                    weight: entry.weight,
                    steps: start..steps.len() as StepIndex,
                });
                action.sequences.end = sequences.len() as SequenceIndex;
            }
            states_index
                .insert(parse_state_key(state)?, states.len() as StateIndex);
            states.push(actions);
        }

        for (state, targets) in file.next.iter().flatten() {
            let state = states_index.get(&parse_state_key(state)?).copied();
            for (key, target) in targets {
                let target = states_index.get(&parse_state_key(target)?);
                let Some(state) = state else { continue };
                let actions = &mut states[state as usize];
                if let Ok(index) =
                    actions.binary_search_by_key(key, |action| action.key)
                {
                    actions[index].state_next = target.copied();
                }
            }
        }

        Ok(Weights {
            epsilon: file.epsilon,
            policy: file.policy,
            lookup,
            states_index,
            states,
            sequences,
            steps,
            templates,
            unservable_checked: AtomicBool::new(false),
        })
    }

    fn start<'a>(
        &self,
        pending: &mut VecDeque<Step>,
        template: &'a T,
        sequence: &LearnedSequence,
    ) -> Option<Leaves<'a, T>> {
        let steps = &self.steps
            [sequence.steps.start as usize..sequence.steps.end as usize];
        log::debug!(
            "sequence started (weight {}), {} left",
            sequence.weight,
            steps.len()
        );
        pending.extend(steps);
        Leaves::from_weights([(template, 1.0)])
    }

    fn warn_unservable_once(&self, snapshots: &[Snapshot]) {
        if self.unservable_checked.swap(true, Ordering::Relaxed) {
            return;
        }
        let unservable: Vec<&str> = self.lookup.unservable(snapshots).collect();
        if unservable.is_empty() {
            return;
        }
        let named = |excluded: bool| -> Vec<&str> {
            snapshots
                .iter()
                .filter(|snapshot| snapshot.excluded == excluded)
                .filter_map(|snapshot| snapshot.name.as_deref())
                .collect()
        };
        log::warn!(
            "the weights key states on {unservable:?}, which this spec never \
             gives a hash, so they are left out of every state key (keyable \
             snapshots: {:?}, excluded from the key: {:?})",
            named(false),
            named(true),
        );
    }
}

#[derive(Default)]
struct Scratch {
    path: String,
    keys: Vec<ActionKey>,
    own: Vec<Option<ActionIndex>>,
    served: Vec<bool>,
    weights: Vec<Option<LearnedWeight>>,
    learned: Vec<Option<ActionIndex>>,
}

/// The weights as one run applies them.
struct WeightsRun<T> {
    weights: Arc<Weights<T>>,
    visits: Vec<u32>,
    scratch: Scratch,
    pending: VecDeque<Step>,
}

impl<T> WeightsRun<T> {
    fn new(weights: Arc<Weights<T>>) -> Self {
        WeightsRun {
            visits: vec![0; weights.states.len()],
            weights,
            scratch: Scratch::default(),
            pending: VecDeque::new(),
        }
    }

    fn offered_leaf<'a, A>(
        offered: &[(&'a T, Probability)],
        keys: &[ActionKey],
        templates: &'a [T],
        step: Step,
    ) -> Option<&'a T>
    where
        T: ActionTemplate<A>,
    {
        // If the step's own template is offered, only that one can serve it,
        // even if it's disabled. Same rule as for an entry's first action.
        let mut own = offered
            .iter()
            .zip(keys)
            .filter(|(_, key)| **key == step.key);
        if own.clone().next().is_some() {
            return own
                .find(|((_, probability), _)| *probability > 0.0)
                .map(|((template, _), _)| *template);
        }
        let fine = &templates[step.template? as usize];
        offered
            .iter()
            .find(|(template, probability)| {
                *probability > 0.0 && template.contains(fine)
            })
            .map(|_| fine)
    }

    /// The probabilities to pick the actions of `state` by, or `None` to keep
    /// the spec's in `leaves`, for a state that isn't learned.
    ///
    /// Each learned weight is divided by sqrt(1 + n), where n is how often this
    /// run has visited the state the action most likely leads to. This spreads
    /// a run across states.
    ///
    /// A leaf is an action, so it can't say which entry starting with that
    /// action was picked. Sequences are therefore drawn here, using `rng`.
    /// If one is drawn, its first action is returned as the only leaf, and
    /// the following calls return its next actions the same way while they
    /// are offered. If none is drawn, the leaves are the single actions.
    #[hotpath::measure]
    fn reweight<'a, A>(
        &'a mut self,
        state: &(impl RunState + ?Sized),
        snapshots: &[Snapshot],
        leaves: &Leaves<'a, T>,
        rng: &mut dyn rand::Rng,
    ) -> Option<Leaves<'a, T>>
    where
        T: ActionTemplate<A>,
    {
        let WeightsRun {
            weights,
            visits,
            scratch,
            pending,
        } = self;
        let weights: &'a Weights<T> = weights;
        weights.warn_unservable_once(snapshots);
        let offered = leaves.as_slice();

        let key = state_key(&weights.lookup, |name| {
            component_hash(name, state, snapshots, &mut scratch.path)
        });
        let state_index =
            key.and_then(|key| weights.states_index.get(&key)).copied();
        log::debug!("state key {key:016x?}, learned: {state_index:?}");
        if let Some(state_index) = state_index {
            visits[state_index as usize] += 1;
        }
        if pending.is_empty() && state_index.is_none() {
            return None;
        }
        scratch.keys.clear();
        scratch
            .keys
            .extend(offered.iter().map(|(template, _)| action_key(*template)));

        // In the middle of a sequence: pick its next action if it's offered,
        // otherwise drop the rest.
        if let Some(step) = pending.front().copied() {
            match Self::offered_leaf(
                offered,
                &scratch.keys,
                &weights.templates,
                step,
            ) {
                Some(template) => {
                    pending.pop_front();
                    log::debug!(
                        "sequence step {}, {} left",
                        step.key,
                        pending.len()
                    );
                    return Leaves::from_weights([(template, 1.0)]);
                }
                None => {
                    log::debug!("sequence abandoned: {} not offered", step.key);
                    pending.clear();
                }
            }
        }

        let state_index = state_index? as usize;
        if !offered.iter().any(|(_, probability)| *probability > 0.0) {
            return None;
        }

        let learned = &weights.states[state_index];
        let weight_now = |action: &LearnedAction| match action.state_next {
            Some(state_next) => {
                action.weight_total
                    / (1.0 + f64::from(visits[state_next as usize])).sqrt()
            }
            None => action.weight_total,
        };

        // An offered template serves its own learned action, so no coarser
        // template should serve it too.
        scratch.own.clear();
        scratch.served.clear();
        scratch.served.resize(learned.len(), false);
        for key in &scratch.keys {
            let own =
                learned.binary_search_by_key(key, |action| action.key).ok();
            if let Some(own) = own {
                scratch.served[own] = true;
            }
            scratch.own.push(own.map(|own| own as ActionIndex));
        }

        // Start each leaf at its spec probability. An offered leaf splits that
        // equally with the finer actions it serves.
        let mut reweighted: Vec<(&'a T, Probability)> =
            Vec::with_capacity(offered.len());
        scratch.weights.clear();
        scratch.learned.clear();
        let mut known_total = 0.0;
        let mut known_count = 0usize;
        for (&(template, probability), own) in offered.iter().zip(&scratch.own)
        {
            let start = reweighted.len();
            if probability > 0.0 && !weights.templates.is_empty() {
                for (index, (action, served)) in
                    learned.iter().zip(&mut scratch.served).enumerate()
                {
                    let Some(fine) = action.template else {
                        continue;
                    };
                    let fine = &weights.templates[fine as usize];
                    if !*served && template.contains(fine) {
                        *served = true;
                        let weight = weight_now(action);
                        known_total += weight;
                        known_count += 1;
                        reweighted.push((fine, 0.0));
                        scratch.weights.push(Some(weight));
                        scratch.learned.push(Some(index as ActionIndex));
                    }
                }
            }
            let served_finer = reweighted.len() > start;
            reweighted.push((template, 0.0));
            scratch.learned.push(*own);
            scratch.weights.push(match own {
                Some(own) if probability > 0.0 => {
                    let weight = weight_now(&learned[*own as usize]);
                    known_total += weight;
                    known_count += 1;
                    Some(weight)
                }
                Some(_) => Some(0.0),
                None if served_finer => Some(0.0),
                None => None,
            });
            let share = probability / (reweighted.len() - start) as f64;
            for (_, probability) in &mut reweighted[start..] {
                *probability = share;
            }
        }

        let fallback = if known_count == 0 {
            1.0
        } else {
            known_total / known_count as f64
        };
        let prior = weights.policy == Policy::Prior;
        let mut total = 0.0;
        let mut enabled_count = 0usize;
        for ((_, probability), weight) in
            reweighted.iter().zip(&mut scratch.weights)
        {
            if *probability > 0.0 {
                enabled_count += 1;
                let weight = weight.get_or_insert(fallback);
                if prior {
                    *weight *= probability;
                }
                total += *weight;
            }
        }

        let mut draw = None;
        let mut drawn_below = 0.0;
        let mut sequence_last = None;
        for (((template, probability), weight), action) in reweighted
            .iter_mut()
            .zip(&scratch.weights)
            .zip(&scratch.learned)
        {
            let Some(weight) = weight.filter(|_| *probability > 0.0) else {
                continue;
            };
            let floor = if prior {
                *probability
            } else {
                1.0 / enabled_count as f64
            };
            let share = if total > 0.0 { weight / total } else { floor };
            let share_learned = (1.0 - weights.epsilon) * share;
            *probability = share_learned + weights.epsilon * floor;

            let Some(action) = action.map(|index| &learned[index as usize])
            else {
                continue;
            };
            if total <= 0.0
                || action.weight_total <= 0.0
                || action.sequences.is_empty()
            {
                continue;
            }
            // Split the action's learned share between its entries by their
            // weights. What isn't drawn as a sequence stays on the leaf.
            let share_of = |entry: LearnedWeight| {
                share_learned * (entry / action.weight_total)
            };
            for sequence in &weights.sequences
                [action.sequences.start as usize..action.sequences.end as usize]
            {
                let share = share_of(sequence.weight);
                if share <= 0.0 {
                    continue;
                }
                drawn_below += share;
                sequence_last = Some((*template, sequence));
                if *draw.get_or_insert_with(|| rng.random::<Probability>())
                    < drawn_below
                {
                    return weights.start(pending, *template, sequence);
                }
            }
            *probability =
                share_of(action.weight_alone) + weights.epsilon * floor;
        }
        // If sequences hold all the probability, rounding can still leave
        // the draw just above them. Start the last one then.
        Leaves::from_weights(reweighted).or_else(|| {
            let (template, sequence) = sequence_last?;
            weights.start(pending, template, sequence)
        })
    }
}

/// The weights as one run applies them, with an rng for drawing sequences.
pub struct SeededWeightsRun<T> {
    run: WeightsRun<T>,
    rng: StdRng,
}

impl<T> SeededWeightsRun<T> {
    pub fn new(weights: Arc<Weights<T>>, seed: u64) -> Self {
        SeededWeightsRun {
            run: WeightsRun::new(weights),
            // The run's rng has the same seed. Mix it so the two don't
            // produce the same numbers.
            rng: StdRng::seed_from_u64(mix64(seed)),
        }
    }

    /// The probabilities to pick the actions of `state` by, or `None` to keep
    /// the spec's in `leaves`.
    pub fn reweight<'a, A>(
        &'a mut self,
        state: &(impl RunState + ?Sized),
        snapshots: &[Snapshot],
        leaves: &Leaves<'a, T>,
    ) -> Option<Leaves<'a, T>>
    where
        T: ActionTemplate<A>,
    {
        let SeededWeightsRun { run, rng } = self;
        run.reweight(state, snapshots, leaves, rng)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tree::Tree;
    use crate::tree::Weight;
    use bombadil_schema::Time;
    use hegel::TestCase;
    use hegel::generators::{booleans, integers, sampled_from, text, vecs};
    use serde_json::{Value, json};
    use std::collections::BTreeSet;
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
        fn contains(&self, other: &Self) -> bool {
            self == other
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
        fn contains(&self, other: &Self) -> bool {
            self == other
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
            };
            assert_eq!(
                accepting_key(&leaves, &recorded),
                Some(picked.template)
            );
            let unavailable = Recorded {
                action: Key("other"),
                template: recorded_key,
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

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    struct Prefix(String);

    hegel::pretty_print_as_debug!(Prefix);

    impl ActionTemplate<Prefix> for Prefix {
        fn generate<R: rand::TryRng + rand::RngExt>(
            &self,
            _: &mut R,
        ) -> Prefix {
            self.clone()
        }
        fn accepts(&self, original: &Prefix) -> bool {
            original.0.starts_with(&self.0)
        }
        fn category_hash<H: Hasher>(&self, hasher: &mut H) {
            hasher.write(self.0.as_bytes());
        }
        fn contains(&self, other: &Self) -> bool {
            other.0.starts_with(&self.0)
        }
    }

    /// An rng that returns the given value once. Panics on any other draw.
    struct Drawn(Option<f64>);

    const DRAWN_MAX: f64 = 1.0 - f64::EPSILON / 2.0;

    impl TryRng for Drawn {
        type Error = Infallible;
        fn try_next_u32(&mut self) -> Result<u32, Infallible> {
            unreachable!("only an f64 is drawn")
        }
        fn try_next_u64(&mut self) -> Result<u64, Infallible> {
            let value = self.0.take().expect("nothing more is drawn");
            Ok(((value * (1u64 << 53) as f64) as u64) << 11)
        }
        fn try_fill_bytes(&mut self, _: &mut [u8]) -> Result<(), Infallible> {
            unreachable!("only an f64 is drawn")
        }
    }

    struct At(BTreeMap<String, u64>);

    impl At {
        fn place(place: u64) -> Self {
            At(BTreeMap::from([("place".to_string(), place)]))
        }
    }

    impl RunState for At {
        fn timestamp(&self) -> Time {
            Time::from_system_time(std::time::SystemTime::UNIX_EPOCH)
        }
        fn hashes(&self) -> &BTreeMap<String, u64> {
            &self.0
        }
    }

    fn snapshot(name: Option<&str>, value: Value, excluded: bool) -> Snapshot {
        Snapshot {
            index: 0,
            name: name.map(str::to_string),
            value,
            time: Time::from_system_time(std::time::SystemTime::UNIX_EPOCH),
            excluded,
        }
    }

    fn lookup(components: &[&str], goals: &[(&str, Option<u64>)]) -> KeyLookup {
        KeyLookup::new(
            components.iter().map(|name| name.to_string()).collect(),
            goals
                .iter()
                .map(|(name, idle)| (name.to_string(), *idle))
                .collect(),
        )
        .unwrap()
    }

    fn place_key(place: u64) -> String {
        let key = state_key(&lookup(&["place"], &[]), |_| Some(place)).unwrap();
        format!("{key:016x}")
    }

    fn actions_json<V: Serialize>(actions: &[(Prefix, V)]) -> Value {
        actions
            .iter()
            .map(|(template, value)| {
                (action_key(template).to_string(), json!(value))
            })
            .collect::<serde_json::Map<_, _>>()
            .into()
    }

    type Entries = Vec<(Vec<Prefix>, f64)>;

    fn entries_json(entries: &[(Vec<Prefix>, f64)]) -> Value {
        entries
            .iter()
            .map(|(actions, weight)| {
                let actions: Vec<String> = actions
                    .iter()
                    .map(|action| action_key(action).to_string())
                    .collect();
                json!({"actions": actions, "weight": weight})
            })
            .collect()
    }

    fn alone(learned: &[(Prefix, f64)]) -> Entries {
        learned
            .iter()
            .map(|(template, weight)| (vec![template.clone()], *weight))
            .collect()
    }

    fn weights_of(
        place: u64,
        epsilon_percent: u8,
        policy: Policy,
        entries: &[(Vec<Prefix>, f64)],
        templates: &[Prefix],
    ) -> WeightsRun<Prefix> {
        let templates: Vec<(Prefix, &Prefix)> = templates
            .iter()
            .map(|template| (template.clone(), template))
            .collect();
        let document = json!({
            "format": 5,
            "epsilon": f64::from(epsilon_percent) / 100.0,
            "policy": match policy {
                Policy::Replace => "replace",
                Policy::Prior => "prior",
            },
            "key": {"components": ["place"]},
            "states": {place_key(place): entries_json(entries)},
            "templates": actions_json(&templates),
        });
        WeightsRun::new(Arc::new(
            Weights::parse(&document.to_string()).unwrap(),
        ))
    }

    fn weights_at(
        place: u64,
        epsilon_percent: u8,
        policy: Policy,
        learned: &[(Prefix, f64)],
        templates: &[Prefix],
    ) -> WeightsRun<Prefix> {
        weights_of(place, epsilon_percent, policy, &alone(learned), templates)
    }

    fn owned(leaves: Option<Leaves<'_, Prefix>>) -> Option<Vec<(Prefix, f64)>> {
        let leaves = leaves?;
        let leaves = leaves.as_slice().iter();
        Some(
            leaves
                .map(|(template, p)| ((*template).clone(), *p))
                .collect(),
        )
    }

    fn policies(tc: &TestCase) -> Policy {
        if tc.draw(booleans()) {
            Policy::Replace
        } else {
            Policy::Prior
        }
    }

    fn zero_some_weights<T>(tc: &TestCase, tree: &mut Tree<T>) {
        if let Tree::Branch { branches } = tree {
            for (weight, subtree) in branches {
                if tc.draw_silent(integers::<u8>().max_value(3)) == 0 {
                    *weight = 0;
                }
                zero_some_weights(tc, subtree);
            }
        }
    }

    fn spec_and_learned(tc: &TestCase) -> (Tree<Prefix>, Vec<(Prefix, f64)>) {
        let mut learned = vec![];
        let mut tree = trees(tc, 2, &mut 0)
            .try_map(&mut |Key(name)| {
                let template = Prefix(name.to_string());
                if tc.draw_silent(booleans()) {
                    let weight = tc.draw_silent(integers::<u16>());
                    learned.push((template.clone(), f64::from(weight)));
                }
                Ok::<_, Infallible>(template)
            })
            .unwrap();
        zero_some_weights(tc, &mut tree);
        tc.note(&format!("tree: {tree:?}, learned: {learned:?}"));
        (tree, learned)
    }

    fn enabled_count<T>(leaves: &Leaves<'_, T>) -> usize {
        leaves
            .as_slice()
            .iter()
            .filter(|(_, probability)| *probability > 0.0)
            .count()
    }

    #[hegel::test]
    fn reweight_applies_in_the_learned_state_only(tc: TestCase) {
        let (tree, learned) = spec_and_learned(&tc);
        let stored = tc.draw(integers::<u64>());
        let live = if tc.draw(booleans()) {
            stored
        } else {
            tc.draw(integers::<u64>())
        };
        let mut weights = weights_at(
            stored,
            tc.draw(integers().max_value(100)),
            policies(&tc),
            &learned,
            &[],
        );

        let leaves = tree.leaves();
        let pickable = enabled_count(&leaves) > 0;
        let reweighted =
            weights.reweight(&At::place(live), &[], &leaves, &mut Drawn(None));
        assert_eq!(reweighted.is_some(), stored == live && pickable);
    }

    #[hegel::test]
    fn reweighted_leaves_are_the_spec_leaves_with_the_disabled_at_zero(
        tc: TestCase,
    ) {
        let (tree, learned) = spec_and_learned(&tc);
        let mut weights = weights_at(
            42,
            tc.draw(integers().max_value(100)),
            policies(&tc),
            &learned,
            &[],
        );

        let leaves = tree.leaves();
        tc.assume(enabled_count(&leaves) > 0);
        let reweighted = weights
            .reweight(&At::place(42), &[], &leaves, &mut Drawn(None))
            .unwrap();
        assert_eq!(reweighted.as_slice().len(), leaves.as_slice().len());
        for ((template, probability), (offered, spec)) in
            reweighted.as_slice().iter().zip(leaves.as_slice())
        {
            assert_eq!(template, offered);
            if *spec == 0.0 {
                assert_eq!(*probability, 0.0, "{template:?} was revived");
            }
        }
        let total: f64 = reweighted.as_slice().iter().map(|(_, p)| *p).sum();
        assert!((total - 1.0).abs() < 1e-9, "total is {total}");
    }

    #[hegel::test]
    fn reweighted_leaves_keep_their_share_of_epsilon(tc: TestCase) {
        let (tree, learned) = spec_and_learned(&tc);
        let policy = policies(&tc);
        let mut weights = weights_at(
            42,
            tc.draw(integers().max_value(100)),
            policy,
            &learned,
            &[],
        );
        let epsilon = weights.weights.epsilon;

        let leaves = tree.leaves();
        let enabled_count = enabled_count(&leaves);
        tc.assume(enabled_count > 0);
        let reweighted = weights
            .reweight(&At::place(42), &[], &leaves, &mut Drawn(None))
            .unwrap();
        for ((template, probability), (_, spec)) in
            reweighted.as_slice().iter().zip(leaves.as_slice())
        {
            let fallback = match policy {
                Policy::Replace if *spec > 0.0 => 1.0 / enabled_count as f64,
                Policy::Replace => 0.0,
                Policy::Prior => *spec,
            };
            assert!(
                *probability >= epsilon * fallback - 1e-12,
                "{template:?} has probability {probability}, below its \
                 share {fallback} of epsilon {epsilon}"
            );
        }
    }

    #[hegel::test]
    fn prior_with_equal_learned_weights_keeps_the_spec_distribution(
        tc: TestCase,
    ) {
        let (tree, _) = spec_and_learned(&tc);
        let weight = f64::from(tc.draw(integers::<u16>().min_value(1)));
        let learned: Vec<(Prefix, f64)> = tree
            .values()
            .into_iter()
            .map(|template| (template.clone(), weight))
            .collect();
        let mut weights = weights_at(
            42,
            tc.draw(integers().max_value(100)),
            Policy::Prior,
            &learned,
            &[],
        );

        let leaves = tree.leaves();
        tc.assume(enabled_count(&leaves) > 0);
        let reweighted = weights
            .reweight(&At::place(42), &[], &leaves, &mut Drawn(None))
            .unwrap();
        for ((template, probability), (_, spec)) in
            reweighted.as_slice().iter().zip(leaves.as_slice())
        {
            assert!(
                (probability - spec).abs() < 1e-9,
                "{template:?} has probability {probability}, the spec's \
                 is {spec}"
            );
        }
    }

    #[hegel::test]
    fn replace_picks_in_proportion_to_the_learned_weights(tc: TestCase) {
        let (tree, learned) = spec_and_learned(&tc);
        let mut weights = weights_at(42, 0, Policy::Replace, &learned, &[]);

        let leaves = tree.leaves();
        tc.assume(enabled_count(&leaves) > 0);
        let learned_weights: Vec<Option<f64>> = leaves
            .as_slice()
            .iter()
            .map(|(template, spec)| {
                let learned =
                    learned.iter().find(|(learned, _)| learned == *template);
                learned.map(|(_, weight)| *weight).filter(|_| *spec > 0.0)
            })
            .collect();
        let known: Vec<f64> =
            learned_weights.iter().copied().flatten().collect();
        let mean = if known.is_empty() {
            1.0
        } else {
            known.iter().sum::<f64>() / known.len() as f64
        };
        let expected: Vec<f64> = leaves
            .as_slice()
            .iter()
            .zip(&learned_weights)
            .map(|((_, spec), learned)| match learned {
                _ if *spec == 0.0 => 0.0,
                Some(weight) => *weight,
                None => mean,
            })
            .collect();
        let expected_total: f64 = expected.iter().sum();
        tc.assume(expected_total > 0.0);

        let reweighted = weights
            .reweight(&At::place(42), &[], &leaves, &mut Drawn(None))
            .unwrap();
        for ((template, probability), expected) in
            reweighted.as_slice().iter().zip(expected)
        {
            let expected = expected / expected_total;
            assert!(
                (probability - expected).abs() < 1e-9,
                "{template:?} has probability {probability}, expected \
                 {expected}"
            );
        }
    }

    #[test]
    fn learned_weights_of_zero_fall_back_to_uniform() {
        let [a, b] = ["a", "b"].map(|name| Prefix(name.to_string()));
        let tree = Tree::Branch {
            branches: vec![
                (3, Tree::Leaf { value: a.clone() }),
                (1, Tree::Leaf { value: b.clone() }),
            ],
        };
        let learned = [(a.clone(), 0.0), (b.clone(), 0.0)];
        let mut weights = weights_at(42, 0, Policy::Replace, &learned, &[]);
        let leaves = tree.leaves();
        let reweighted = weights
            .reweight(&At::place(42), &[], &leaves, &mut Drawn(None))
            .unwrap();
        assert_eq!(reweighted.as_slice(), [(&a, 0.5), (&b, 0.5)]);
    }

    #[hegel::test]
    fn a_learned_weight_is_divided_by_the_root_of_the_visits_of_its_next_state(
        tc: TestCase,
    ) {
        let [a, b] = ["a", "b"].map(|name| Prefix(name.to_string()));
        let tree = Tree::Branch {
            branches: vec![
                (1, Tree::Leaf { value: a.clone() }),
                (1, Tree::Leaf { value: b.clone() }),
            ],
        };
        let weight = || f64::from(tc.draw(integers::<u16>().min_value(1)));
        let next = || tc.draw(integers::<usize>().max_value(3));
        // For each place: the weight and next place of each action. Place 3
        // means none.
        let learned: [[(f64, usize); 2]; 2] = std::array::from_fn(|_| {
            std::array::from_fn(|_| (weight(), next()))
        });
        let mut states = serde_json::Map::new();
        let mut states_next = serde_json::Map::new();
        for (place, [action_a, action_b]) in learned.iter().enumerate() {
            let actions = [(a.clone(), *action_a), (b.clone(), *action_b)];
            let weights: Vec<(Prefix, f64)> = actions
                .iter()
                .map(|(template, (weight, _))| (template.clone(), *weight))
                .collect();
            let targets: Vec<(Prefix, String)> = actions
                .iter()
                .filter(|(_, (_, next))| *next < 3)
                .map(|(template, (_, next))| {
                    (template.clone(), place_key(*next as u64))
                })
                .collect();
            states.insert(
                place_key(place as u64),
                entries_json(&alone(&weights)),
            );
            states_next.insert(place_key(place as u64), actions_json(&targets));
        }
        let document = json!({
            "format": 5,
            "epsilon": 0.0,
            "key": {"components": ["place"]},
            "states": states,
            "next": states_next,
        });
        let mut weights = WeightsRun::new(Arc::new(
            Weights::<Prefix>::parse(&document.to_string()).unwrap(),
        ));

        let leaves = tree.leaves();
        let mut visits = [0u32; 3];
        let walk: Vec<usize> =
            tc.draw(vecs(integers::<usize>().max_value(2)).max_size(20));
        for place in walk {
            visits[place] += 1;
            let reweighted = weights.reweight(
                &At::place(place as u64),
                &[],
                &leaves,
                &mut Drawn(None),
            );
            let Some(actions) = learned.get(place) else {
                assert_eq!(reweighted, None);
                continue;
            };
            let [expected_a, expected_b] = actions.map(|(weight, next)| {
                let seen = if next < 2 { visits[next] } else { 0 };
                weight / (1.0 + f64::from(seen)).sqrt()
            });
            let reweighted = reweighted.unwrap();
            let [(_, probability_a), (_, probability_b)] =
                reweighted.as_slice()
            else {
                panic!("two leaves, got {reweighted:?}");
            };
            let expected = expected_a / (expected_a + expected_b);
            assert!(
                (probability_a - expected).abs() < 1e-9,
                "at place {place} after {visits:?} visits, a has \
                 probability {probability_a}, expected {expected}"
            );
            assert!((probability_a + probability_b - 1.0).abs() < 1e-9);
        }
    }

    fn prefixes(tc: &TestCase, size_max: usize) -> Vec<Prefix> {
        let names: BTreeSet<String> = tc
            .draw(vecs(text().alphabet("xy").max_size(size_max)).max_size(6))
            .into_iter()
            .collect();
        names.into_iter().map(Prefix).collect()
    }

    #[hegel::test]
    fn a_learned_template_is_served_once_under_a_template_that_contains_it(
        tc: TestCase,
    ) {
        let offered = prefixes(&tc, 2);
        let branches = offered
            .iter()
            .map(|template| {
                let weight = tc.draw(integers::<Weight>().max_value(3));
                (
                    weight,
                    Tree::Leaf {
                        value: template.clone(),
                    },
                )
            })
            .collect();
        let tree = Tree::Branch { branches };
        let learned: Vec<(Prefix, f64)> = prefixes(&tc, 3)
            .into_iter()
            .map(|template| (template, f64::from(tc.draw(integers::<u16>()))))
            .collect();
        let with_template: Vec<Prefix> = learned
            .iter()
            .filter(|_| tc.draw(booleans()))
            .map(|(template, _)| template.clone())
            .collect();
        let mut weights = weights_at(
            42,
            tc.draw(integers().max_value(100)),
            policies(&tc),
            &learned,
            &with_template,
        );

        let leaves = tree.leaves();
        tc.assume(enabled_count(&leaves) > 0);
        let reweighted = weights
            .reweight(&At::place(42), &[], &leaves, &mut Drawn(None))
            .unwrap();

        let mut served: Vec<&Prefix> = vec![];
        let mut offered_leaves = leaves.as_slice().iter();
        for (index, (template, _)) in reweighted.as_slice().iter().enumerate() {
            if offered.contains(template) {
                let (expected, spec) = offered_leaves.next().unwrap();
                assert_eq!(template, expected);
                for fine in served.drain(..) {
                    assert!(
                        *spec > 0.0 && template.contains(fine),
                        "{fine:?} is served under {template:?}"
                    );
                }
            } else {
                assert!(
                    with_template.contains(template),
                    "{template:?} is neither offered nor learned with a \
                     template"
                );
                let earlier = &reweighted.as_slice()[..index];
                assert!(
                    earlier.iter().all(|(other, _)| other != template),
                    "{template:?} is served twice"
                );
                served.push(template);
            }
        }
        assert_eq!(offered_leaves.next(), None);
        assert!(served.is_empty());

        for fine in &with_template {
            let servable = leaves
                .as_slice()
                .iter()
                .any(|(template, spec)| *spec > 0.0 && template.contains(fine));
            let listed = reweighted
                .as_slice()
                .iter()
                .any(|(template, _)| *template == fine);
            assert_eq!(listed, servable || offered.contains(fine), "{fine:?}");
        }
    }

    #[hegel::test]
    fn a_template_that_serves_finer_ones_keeps_only_its_share_of_epsilon(
        tc: TestCase,
    ) {
        let offered = prefixes(&tc, 2);
        let branches = offered
            .iter()
            .map(|template| {
                let weight = tc.draw(integers::<Weight>().max_value(3));
                (
                    weight,
                    Tree::Leaf {
                        value: template.clone(),
                    },
                )
            })
            .collect();
        let tree = Tree::Branch { branches };
        let learned: Vec<(Prefix, f64)> = prefixes(&tc, 3)
            .into_iter()
            .map(|template| {
                let weight = tc.draw(integers::<u16>().min_value(1));
                (template, f64::from(weight))
            })
            .collect();
        let fine: Vec<Prefix> = learned
            .iter()
            .map(|(template, _)| template.clone())
            .collect();
        let policy = policies(&tc);
        let mut weights = weights_at(
            42,
            tc.draw(integers().max_value(100)),
            policy,
            &learned,
            &fine,
        );
        let epsilon = weights.weights.epsilon;

        let leaves = tree.leaves();
        tc.assume(enabled_count(&leaves) > 0);
        let reweighted = weights
            .reweight(&At::place(42), &[], &leaves, &mut Drawn(None))
            .unwrap();
        let reweighted = reweighted.as_slice();
        let total: f64 = reweighted.iter().map(|(_, p)| *p).sum();
        assert!((total - 1.0).abs() < 1e-9, "total is {total}");

        // Each offered leaf comes last in a group, after the finer templates
        // it serves.
        let mut groups = vec![];
        let mut start = 0;
        let mut spec = leaves.as_slice().iter().map(|(_, spec)| *spec);
        for (index, (template, _)) in reweighted.iter().enumerate() {
            if offered.contains(template) {
                groups.push((start..=index, spec.next().unwrap()));
                start = index + 1;
            }
        }
        let enabled_count: usize = groups
            .iter()
            .filter(|(_, spec)| *spec > 0.0)
            .map(|(group, _)| group.clone().count())
            .sum();
        for (group, spec) in groups {
            let (template, probability) = reweighted[*group.end()];
            let size = group.count();
            let learned_itself =
                learned.iter().any(|(learned, _)| learned == template);
            if spec == 0.0 || size == 1 || learned_itself {
                continue;
            }
            let fallback = match policy {
                Policy::Replace => 1.0 / enabled_count as f64,
                Policy::Prior => spec / size as f64,
            };
            assert!(
                (probability - epsilon * fallback).abs() < 1e-9,
                "{template:?} serves {} finer templates and has probability \
                 {probability}, not its share {fallback} of epsilon {epsilon}",
                size - 1
            );
        }
    }

    #[test]
    fn a_coarse_template_serves_the_finer_learned_one() {
        let [coarse, fine] = ["x", "xy"].map(|name| Prefix(name.to_string()));
        let tree = Tree::Leaf {
            value: coarse.clone(),
        };
        let learned = [(fine.clone(), 5.0)];
        let mut weights = weights_at(
            42,
            10,
            Policy::Replace,
            &learned,
            std::slice::from_ref(&fine),
        );
        let leaves = tree.leaves();
        let reweighted = weights
            .reweight(&At::place(42), &[], &leaves, &mut Drawn(None))
            .unwrap();
        let rounded: Vec<(&Prefix, f64)> = reweighted
            .as_slice()
            .iter()
            .map(|(template, p)| (*template, (p * 1e6).round() / 1e6))
            .collect();
        assert_eq!(rounded, [(&fine, 0.95), (&coarse, 0.05)]);
    }

    #[hegel::test]
    fn unservable_components_are_the_snapshots_the_spec_does_not_key(
        tc: TestCase,
    ) {
        const NAMES: [&str; 6] = [
            "snapshot.a",
            "snapshot.b",
            "snapshot.c",
            "snapshot.a.inner",
            "coverage.f",
            "place",
        ];
        let mut keyable = BTreeSet::new();
        let mut snapshots = vec![];
        for name in ["a", "b", "c"] {
            if tc.draw(booleans()) {
                let excluded = tc.draw(booleans());
                if !excluded {
                    keyable.insert(format!("snapshot.{name}"));
                }
                snapshots.push(snapshot(Some(name), json!(1), excluded));
            }
        }
        if tc.draw(booleans()) {
            snapshots.push(snapshot(None, json!(1), false));
        }
        let components: BTreeSet<&str> = tc
            .draw(vecs(sampled_from(NAMES.to_vec())))
            .into_iter()
            .collect();
        let goals: Vec<(&str, Option<u64>)> = tc
            .draw(vecs(sampled_from(NAMES.to_vec())))
            .into_iter()
            .map(|name| (name, None))
            .collect();
        tc.assume(!components.is_empty() || !goals.is_empty());
        let components: Vec<&str> = components.into_iter().collect();
        let lookup = lookup(&components, &goals);

        let unservable: BTreeSet<&str> =
            lookup.unservable(&snapshots).collect();
        let expected: BTreeSet<&str> = components
            .iter()
            .chain(goals.iter().map(|(name, _)| name))
            .copied()
            .filter(|name| {
                name.starts_with("snapshot.") && !keyable.contains(*name)
            })
            .collect();
        assert_eq!(unservable, expected);
    }

    /// Training writes the same keys, so changing them invalidates existing
    /// weights files.
    #[test]
    fn state_keys_are_pinned() {
        let lookup = lookup(
            &["snapshot.route", "snapshot.cart"],
            &[
                ("coverage./app.js#badge", None),
                ("snapshot.combo", Some(42)),
            ],
        );
        let structural = BTreeMap::from([
            ("snapshot.route", 0x0123_4567_89ab_cdef),
            ("snapshot.cart", u64::MAX),
            ("snapshot.combo", 42),
        ]);
        assert_eq!(
            state_key(&lookup, |name| structural.get(name).copied()),
            Some(0xe8a1_160d_ce81_b58f)
        );
        let goals = BTreeMap::from([
            ("snapshot.route", 1),
            ("coverage./app.js#badge", 7),
            ("snapshot.combo", 43),
        ]);
        assert_eq!(
            state_key(&lookup, |name| goals.get(name).copied()),
            Some(0xa464_585f_c79d_2d7e)
        );
    }

    #[test]
    fn snapshot_hashes_are_pinned() {
        let value = json!({
            "b": [1, {"c": null}, "q\"uo\nte"],
            "a": "x",
            "e": {},
            "f": 1.5,
            "g": true,
            "h": -3,
        });
        let mut path = String::new();
        assert_eq!(
            snapshot_hash(&value, &mut path),
            Some(0x74d5_2ac6_0bea_8350)
        );
        assert_eq!(
            snapshot_hash(&json!("root"), &mut path),
            Some(0xe041_d8d4_d0a4_f2e0)
        );
    }

    fn json_values(tc: &TestCase, depth: usize) -> Value {
        let kinds = if depth == 0 { 3 } else { 5 };
        match tc.draw_silent(integers::<u8>().max_value(kinds)) {
            0 => Value::Null,
            1 => json!(tc.draw_silent(booleans())),
            2 => json!(tc.draw_silent(integers::<i64>())),
            3 => json!(tc.draw_silent(text())),
            4 => (0..tc.draw_silent(integers::<usize>().max_value(3)))
                .map(|_| json_values(tc, depth - 1))
                .collect(),
            _ => (0..tc.draw_silent(integers::<usize>().max_value(3)))
                .map(|_| (tc.draw_silent(text()), json_values(tc, depth - 1)))
                .collect::<serde_json::Map<_, _>>()
                .into(),
        }
    }

    fn json_leaves(value: &Value, path: &str, leaves: &mut Vec<String>) {
        let child = |key: &str| {
            if path.is_empty() {
                key.to_string()
            } else {
                format!("{path}.{key}")
            }
        };
        match value {
            Value::Object(map) => {
                let entries: BTreeMap<&String, &Value> = map.iter().collect();
                for (key, item) in entries {
                    json_leaves(item, &child(key), leaves);
                }
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    json_leaves(item, &child(&index.to_string()), leaves);
                }
            }
            scalar => leaves.push(format!("{path}={scalar}")),
        }
    }

    #[hegel::test]
    fn snapshot_hash_is_the_feature_hash_of_the_leaves(tc: TestCase) {
        let value = json_values(&tc, 3);
        tc.note(&format!("value: {value}"));
        let mut leaves = vec![];
        json_leaves(&value, "", &mut leaves);

        let mut path = tc.draw(text());
        assert_eq!(
            snapshot_hash(&value, &mut path),
            feature_hash(leaves.iter().map(String::as_str))
        );
    }

    const COMPONENTS: [&str; 5] = ["a", "b", "c", "d", "e"];

    fn component_hashes(tc: &TestCase) -> BTreeMap<&'static str, u64> {
        COMPONENTS
            .into_iter()
            .filter(|_| tc.draw(booleans()))
            .map(|name| (name, tc.draw(integers::<u64>().max_value(2))))
            .collect()
    }

    fn component_subsets(tc: &TestCase) -> Vec<&'static str> {
        COMPONENTS
            .into_iter()
            .filter(|_| tc.draw(booleans()))
            .collect()
    }

    #[hegel::test]
    fn state_key_is_of_the_active_goals_or_else_the_structural_components(
        tc: TestCase,
    ) {
        let components = component_subsets(&tc);
        let goals: Vec<(&str, Option<u64>)> = component_subsets(&tc)
            .into_iter()
            .map(|name| {
                let idle = tc
                    .draw(booleans())
                    .then(|| tc.draw(integers::<u64>().max_value(2)));
                (name, idle)
            })
            .collect();
        tc.assume(!components.is_empty() || !goals.is_empty());
        let hashes = component_hashes(&tc);

        let active: Vec<&str> = goals
            .iter()
            .filter(|(name, idle)| {
                hashes.get(name).is_some_and(|hash| Some(*hash) != *idle)
            })
            .map(|(name, _)| *name)
            .collect();
        let keyed = if active.is_empty() {
            &components
        } else {
            &active
        };
        let expected = if keyed.is_empty() {
            None
        } else {
            state_key(&lookup(keyed, &[]), |name| hashes.get(name).copied())
        };
        assert_eq!(
            state_key(&lookup(&components, &goals), |name| {
                hashes.get(name).copied()
            }),
            expected
        );
    }

    #[hegel::test]
    fn structural_state_key_is_of_the_present_components_and_their_hashes(
        tc: TestCase,
    ) {
        let components = component_subsets(&tc);
        tc.assume(!components.is_empty());
        let lookup = lookup(&components, &[]);
        let first = component_hashes(&tc);
        let second = component_hashes(&tc);

        let keyed = |hashes: &BTreeMap<&str, u64>| -> Vec<(&str, u64)> {
            components
                .iter()
                .filter_map(|name| Some((*name, *hashes.get(name)?)))
                .collect()
        };
        let key = |hashes: &BTreeMap<&'static str, u64>| {
            state_key(&lookup, |name| hashes.get(name).copied())
        };
        assert_eq!(key(&first).is_some(), !keyed(&first).is_empty());
        assert_eq!(
            key(&first) == key(&second),
            keyed(&first) == keyed(&second)
        );
    }

    #[hegel::test]
    fn component_hashes_skip_excluded_and_unnamed_snapshots(tc: TestCase) {
        let snapshots: Vec<Snapshot> = (0..tc
            .draw(integers::<usize>().max_value(5)))
            .map(|_| {
                let name = tc
                    .draw(booleans())
                    .then(|| tc.draw(sampled_from(vec!["a", "b"])));
                snapshot(name, json_values(&tc, 1), tc.draw(booleans()))
            })
            .collect();
        tc.note(&format!("snapshots: {snapshots:?}"));
        let name = tc.draw(sampled_from(vec!["a", "b"]));

        let keyable: Vec<Snapshot> = snapshots
            .iter()
            .filter(|snapshot| !snapshot.excluded && snapshot.name.is_some())
            .cloned()
            .collect();
        let hash = |snapshots: &[Snapshot]| {
            component_hash(
                &format!("snapshot.{name}"),
                &At::place(0),
                snapshots,
                &mut String::new(),
            )
        };
        assert_eq!(hash(&snapshots), hash(&keyable));
    }

    #[test]
    fn component_hash_of_another_name_is_the_drivers() {
        let snapshots = [snapshot(Some("place"), json!(1), false)];
        let mut path = String::new();
        assert_eq!(
            component_hash("place", &At::place(7), &snapshots, &mut path),
            Some(7)
        );
        assert_eq!(
            component_hash("other", &At::place(7), &snapshots, &mut path),
            None
        );
    }

    #[hegel::test]
    fn weights_file_goals_hold_any_idle_hash(tc: TestCase) {
        let goals: BTreeMap<String, Option<u64>> = (0..tc
            .draw(integers::<usize>().min_value(1).max_value(4)))
            .map(|_| {
                let idle =
                    tc.draw(booleans()).then(|| tc.draw(integers::<u64>()));
                (tc.draw(text()), idle)
            })
            .collect();
        let document = json!({
            "format": 5,
            "key": {"goals": goals},
            "states": {},
        });
        let weights = Weights::<Prefix>::parse(&document.to_string()).unwrap();
        assert_eq!(weights.lookup.goals, goals);
    }

    #[test]
    fn weights_file_defaults() {
        let weights = Weights::<Prefix>::parse(
            r#"{"format": 5, "key": {"components": ["b", "a"]}, "states": {}}"#,
        )
        .unwrap();
        assert_eq!(weights.epsilon, 0.1);
        assert_eq!(weights.policy, Policy::Replace);
        assert_eq!(weights.lookup.components, ["a", "b"]);
    }

    #[hegel::test]
    fn an_entry_of_several_actions_starts_by_their_share_of_the_weights(
        tc: TestCase,
    ) {
        let [a, b] = ["a", "b"].map(|name| Prefix(name.to_string()));
        let tree = Tree::Branch {
            branches: vec![
                (1, Tree::Leaf { value: a.clone() }),
                (1, Tree::Leaf { value: b.clone() }),
            ],
        };
        let weight = || f64::from(tc.draw(integers::<u16>().min_value(1)));
        let single =
            vec![(vec![a.clone()], weight()), (vec![b.clone()], weight())];
        let several = vec![
            (vec![a.clone(), b.clone()], weight() - 1.0),
            (vec![b.clone(), b, a], weight() - 1.0),
        ];
        let epsilon_percent = tc.draw(integers::<u8>().max_value(100));
        let total = |entries: &Entries| -> f64 {
            entries.iter().map(|(_, weight)| *weight).sum()
        };
        let share = (1.0 - f64::from(epsilon_percent) / 100.0)
            * total(&several)
            / (total(&single) + total(&several));
        let drawn = f64::from(tc.draw(integers::<u32>())) / 2f64.powi(32);
        tc.assume((drawn - share).abs() > 1e-9);

        let entries: Entries = single.into_iter().chain(several).collect();
        let mut weights =
            weights_of(42, epsilon_percent, Policy::Replace, &entries, &[]);
        let leaves = tree.leaves();
        let drawn_from = &mut Drawn((share > 0.0).then_some(drawn));
        let reweighted =
            owned(weights.reweight(&At::place(42), &[], &leaves, drawn_from))
                .unwrap();
        assert_eq!(reweighted.len() == 1, drawn < share);
        assert_eq!(weights.pending.is_empty(), drawn >= share);
    }

    /// The entries are learned at place 0. Place 1 is learned but empty, and
    /// other places aren't learned.
    ///
    /// A step is (place, offered templates, value drawn). Templates are
    /// written `name` or `name:weight`. `None` means nothing may be drawn.
    struct Scenario {
        title: &'static str,
        epsilon_percent: u8,
        policy: &'static str,
        entries: &'static [(&'static str, f64)],
        templates: &'static [&'static str],
        next: &'static [(&'static str, u64)],
        steps: &'static [(u64, &'static str, Option<f64>)],
    }

    const SCENARIO: Scenario = Scenario {
        title: "",
        epsilon_percent: 0,
        policy: "replace",
        entries: &[],
        templates: &[],
        next: &[],
        steps: &[],
    };

    const SCENARIOS: &[Scenario] = &[
        Scenario {
            title: "an entry starts by its share, runs in order also where \
                    nothing is learned, and ends at an action not offered",
            entries: &[("a b c", 3.0), ("a", 1.0), ("b", 4.0)],
            steps: &[
                (0, "a b", Some(0.376)),
                (0, "a b", Some(0.374)),
                (7, "a b c", None),
                (7, "a b c:0", None),
                (0, "a b", Some(0.0)),
                (0, "a:0 b:0 c", None),
            ],
            ..SCENARIO
        },
        Scenario {
            title: "epsilon stays with the single actions, and the prior \
                    scales an entry by its first action",
            epsilon_percent: 20,
            policy: "prior",
            entries: &[("a b", 1.0), ("b", 1.0)],
            steps: &[
                (0, "a:3 b", Some(0.59)),
                (0, "a:3 b", None),
                (0, "a:3 b", Some(0.61)),
            ],
            ..SCENARIO
        },
        Scenario {
            title: "an entry weighs less once the run has visited the next \
                    state of its first action",
            entries: &[("a b", 3.0), ("b", 1.0)],
            next: &[("a", 1)],
            steps: &[
                (0, "a b", Some(0.74)),
                (1, "a b", None),
                (0, "a b", Some(0.68)),
                (0, "a b", Some(0.67)),
            ],
            ..SCENARIO
        },
        Scenario {
            title: "a coarser template serves an entry's actions, unless \
                    their own template is offered and disabled",
            entries: &[("xy xy", 1.0)],
            templates: &["xy"],
            steps: &[
                (0, "x", Some(0.0)),
                (7, "x", None),
                (0, "x xy:0", None),
                (0, "x", Some(0.0)),
                (7, "x xy:0", None),
                (0, "x", Some(0.0)),
                (7, "x:0 a", None),
            ],
            ..SCENARIO
        },
        Scenario {
            title: "nothing is drawn for entries without a share",
            epsilon_percent: 100,
            entries: &[("a b", 1.0), ("b a", 0.0)],
            steps: &[(0, "a b", None)],
            ..SCENARIO
        },
        Scenario {
            title: "ten tenths sum to less than one, and a draw past them \
                    still starts an entry",
            entries: &[
                ("a a", 1.0),
                ("a b", 1.0),
                ("a c", 1.0),
                ("a d", 1.0),
                ("a e", 1.0),
                ("a f", 1.0),
                ("a g", 1.0),
                ("a h", 1.0),
                ("a i", 1.0),
                ("a b c", 1.0),
            ],
            steps: &[(0, "a", Some(DRAWN_MAX))],
            ..SCENARIO
        },
    ];

    #[test]
    fn entries_of_several_actions() {
        let prefix = |name: &str| Prefix(name.to_string());
        let mut report = String::new();
        for scenario in SCENARIOS {
            let entries: Entries = scenario
                .entries
                .iter()
                .map(|(actions, weight)| {
                    (actions.split(' ').map(prefix).collect(), *weight)
                })
                .collect();
            let templates: Vec<(Prefix, Prefix)> = scenario
                .templates
                .iter()
                .map(|name| (prefix(name), prefix(name)))
                .collect();
            let next: Vec<(Prefix, String)> = scenario
                .next
                .iter()
                .map(|(name, place)| (prefix(name), place_key(*place)))
                .collect();
            let document = json!({
                "format": 5,
                "epsilon": f64::from(scenario.epsilon_percent) / 100.0,
                "policy": scenario.policy,
                "key": {"components": ["place"]},
                "states": {
                    place_key(0): entries_json(&entries),
                    place_key(1): [],
                },
                "next": {place_key(0): actions_json(&next)},
                "templates": actions_json(&templates),
            });
            let mut weights = WeightsRun::new(Arc::new(
                Weights::<Prefix>::parse(&document.to_string()).unwrap(),
            ));
            writeln!(report, "{}", scenario.title).unwrap();
            writeln!(
                report,
                "  {:?}, epsilon {}%, {}",
                scenario.entries, scenario.epsilon_percent, scenario.policy
            )
            .unwrap();
            for (place, offered, drawn) in scenario.steps {
                let branches = offered.split(' ').map(|leaf| {
                    let (name, weight) =
                        leaf.split_once(':').unwrap_or((leaf, "1"));
                    (
                        weight.parse().unwrap(),
                        Tree::Leaf {
                            value: prefix(name),
                        },
                    )
                });
                let tree = Tree::Branch {
                    branches: branches.collect(),
                };
                let leaves = tree.leaves();
                let reweighted = weights.reweight(
                    &At::place(*place),
                    &[],
                    &leaves,
                    &mut Drawn(*drawn),
                );
                let served = match owned(reweighted) {
                    Some(served) => served
                        .iter()
                        .map(|(Prefix(name), p)| format!("{name} {p:.3}"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    None => "the spec's".to_string(),
                };
                writeln!(
                    report,
                    "  at {place}, offered {offered}, drawn {drawn:?}: \
                     {served}; {} queued",
                    weights.pending.len()
                )
                .unwrap();
            }
        }
        insta::assert_snapshot!(report);
    }

    #[test]
    fn weights_file_rejections() {
        let key = r#""key": {"components": ["snapshot.route"]}"#;
        let action = "00000000000000aa";
        let state = "00000000000000bb";
        let documents = [
            r#"{"format": 4, "key": {"components": ["a"]}, "states": {}}"#
                .to_string(),
            r#"{"states": {}}"#.to_string(),
            format!(r#"{{"format": 5, {key}}}"#),
            format!(r#"{{"format": 5, "epsilon": 1.5, {key}, "states": {{}}}}"#),
            format!(r#"{{"format": 5, "policy": "other", {key}, "states": {{}}}}"#),
            r#"{"format": 5, "key": {}, "states": {}}"#.to_string(),
            r#"{"format": 5, "key": {"weights": {"a": 1}}, "states": {}}"#
                .to_string(),
            r#"{"format": 5, "key": {"components": ["a", "a"]}, "states": {}}"#
                .to_string(),
            r#"{"format": 5, "key": {"goals": {"a": -1}}, "states": {}}"#
                .to_string(),
            r#"{"format": 5, "key": {"goals": {"a": "00000000000000aa"}}, "states": {}}"#
                .to_string(),
            format!(r#"{{"format": 5, {key}, "states": {{"2a": []}}}}"#),
            format!(
                r#"{{"format": 5, {key}, "states": {{"00000000000000BB": []}}}}"#
            ),
            format!(r#"{{"format": 5, {key}, "states": {{"{state}": {{"{action}": 1}}}}}}"#),
            format!(
                r#"{{"format": 5, {key}, "states": {{"{state}": [{{"actions": ["aa"], "weight": 1}}]}}}}"#
            ),
            format!(
                r#"{{"format": 5, {key}, "states": {{"{state}": [{{"actions": [], "weight": 1}}]}}}}"#
            ),
            format!(
                r#"{{"format": 5, {key}, "states": {{"{state}": [{{"actions": ["{action}", "{action}"], "weight": -1}}]}}}}"#
            ),
            format!(
                r#"{{"format": 5, {key}, "states": {{"{state}": [{{"actions": ["{action}"], "weight": 1}}, {{"actions": ["{action}"], "weight": 2}}]}}}}"#
            ),
            format!(
                r#"{{"format": 5, {key}, "states": {{"{state}": [{{"actions": ["{action}", "{action}"], "weight": 1e308}}, {{"actions": ["{action}"], "weight": 1e308}}]}}}}"#
            ),
            format!(
                r#"{{"format": 5, {key}, "states": {{}}, "next": {{"{state}": {{"{action}": "2a"}}}}}}"#
            ),
            format!(
                r#"{{"format": 5, {key}, "states": {{}}, "templates": {{"{action}": 1}}}}"#
            ),
            format!(
                r#"{{"format": 5, {key}, "states": {{}}, "templates": {{"{action}": "x"}}}}"#
            ),
        ];
        let errors: Vec<String> = documents
            .iter()
            .map(|document| {
                let error = Weights::<Prefix>::parse(document)
                    .expect_err("the document is rejected");
                format!("{document}\n  {error:#}")
            })
            .collect();
        insta::assert_snapshot!(errors.join("\n"));
    }
}
