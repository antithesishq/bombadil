pub mod html;
pub mod js;
pub mod source_id;
pub mod source_map;

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::io::{self, Write};
use std::iter;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};

use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use bombadil::model::FeatureHasher;
use source_id::{SourceId, SourceIds};
use stdx::hash::{FNV_OFFSET, fnv1a64_from};

/// Configuration for which types of JavaScript to instrument
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstrumentationConfig {
    pub instrument_files: bool,
    pub instrument_inline: bool,
}

impl InstrumentationConfig {
    pub fn all() -> Self {
        Self {
            instrument_files: true,
            instrument_inline: true,
        }
    }

    pub fn none() -> Self {
        Self {
            instrument_files: false,
            instrument_inline: false,
        }
    }
}

impl Default for InstrumentationConfig {
    fn default() -> Self {
        Self::all()
    }
}

/// A coverage point (a branch or loop body) in an instrumented script.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Block {
    pub id: u32,
    pub script: Arc<str>,
    /// Enclosing class and named function names joined by `.`, or `<top>`.
    pub function: Arc<str>,
    /// 1-based line in the script as served. For an inline script, relative to
    /// the script's own text.
    pub line: u32,
    /// 0-based column (UTF-16 units) of the block on that line.
    pub column: u32,
    /// The original file the block came from according to the script's source
    /// map, as a [`source_map::source_key`]. If set, the block's ID is derived
    /// from it instead of from `script`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<Arc<str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_line: Option<u32>,
    /// `source` is on the map's ignore list, meaning the bundler marks it as
    /// not the app's own code (node_modules, generated runtime).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub vendor: bool,
}

impl Block {
    fn id_key(&self) -> (&str, &str) {
        (
            self.source.as_deref().unwrap_or(&self.script),
            &self.function,
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instrumented {
    pub text: String,
    pub blocks: Vec<Block>,
}

pub const BLOCK_ID_BITS: u32 = 31;
const BLOCK_ID_MASK: u64 = (1 << BLOCK_ID_BITS) - 1;

/// The ID of the `ordinal`th block of `function` in `script`. Structural,
/// so stable across loads; 31 bits, so exact in JavaScript's int32
/// operations.
pub fn block_id(script: &str, function: &str, ordinal: u32) -> u32 {
    BlockIdPrefix::new(script, function).id(ordinal)
}

/// The script and function part of a block ID, hashed once.
#[derive(Clone, Copy, Debug)]
pub struct BlockIdPrefix(u64);

impl BlockIdPrefix {
    pub fn new(script: &str, function: &str) -> Self {
        let bytes =
            script.bytes().chain([0]).chain(function.bytes()).chain([0]);
        BlockIdPrefix(fnv1a64_from(FNV_OFFSET, bytes))
    }

    pub fn id(self, ordinal: u32) -> u32 {
        self.id_attempt(ordinal, 0)
    }

    /// The ID of a block, where `attempt` is how many IDs we tried before
    /// and found taken. A block gets the first ID that no earlier block in
    /// its script has, so IDs never repeat within a script. This means that
    /// editing a script can change the ID of a later block, if the two
    /// hash to the same ID.
    pub fn id_attempt(self, ordinal: u32, attempt: u32) -> u32 {
        let mut hash = fnv1a64_from(self.0, ordinal.to_le_bytes());
        if attempt > 0 {
            hash = fnv1a64_from(hash, attempt.to_le_bytes());
        }
        ((hash ^ (hash >> BLOCK_ID_BITS) ^ (hash >> (2 * BLOCK_ID_BITS)))
            & BLOCK_ID_MASK) as u32
    }
}

/// Every block instrumented so far, in registration order, and the
/// instrumented scripts, shared between clones. Outlives a run, since
/// browsers serve cached scripts without instrumenting them again, and the
/// next run loads the same scripts.
#[derive(Clone, Debug, Default)]
pub struct BlockRegistry {
    table: Arc<Mutex<BlockTable>>,
    scripts: Arc<Scripts>,
}

/// A script or HTML document as served.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ScriptKey {
    pub source_id: SourceId,
    /// A hash of the body, or of what pins the body without reading it, such
    /// as the full URL and a strong `ETag`.
    pub content: u64,
}

/// A large bundle is tens of megabytes once instrumented and encoded.
const SCRIPTS_BYTES_MAX: usize = 256 << 20;

/// Instrumented scripts, base64-encoded, the way both CDP and BiDi take a
/// response body. Emptied before a script that would take it over
/// [`SCRIPTS_BYTES_MAX`].
#[derive(Debug, Default)]
struct Scripts {
    state: Mutex<ScriptsState>,
    /// Notified when a script stops being [`Script::Instrumenting`].
    instrumented: Condvar,
}

#[derive(Debug, Default)]
struct ScriptsState {
    scripts: HashMap<ScriptKey, Script>,
    bytes: usize,
}

#[derive(Debug)]
enum Script {
    /// A thread is instrumenting it.
    Instrumenting,
    Instrumented(Arc<str>),
}

impl Scripts {
    fn lock(&self) -> MutexGuard<'_, ScriptsState> {
        self.state.lock().expect("scripts poisoned")
    }
}

/// A script that a thread is instrumenting. Dropped without
/// [`Pending::finish`], when instrumenting fails or panics, it lets the
/// waiting threads instrument it themselves.
struct Pending<'a> {
    scripts: &'a Scripts,
    key: Option<ScriptKey>,
}

impl Pending<'_> {
    fn finish(mut self, encoded: Arc<str>) {
        let key = self.key.take().expect("pending script finished twice");
        let mut state = self.scripts.lock();
        state.scripts.remove(&key);
        if encoded.len() <= SCRIPTS_BYTES_MAX {
            if state.bytes + encoded.len() > SCRIPTS_BYTES_MAX {
                state.scripts.retain(|_, script| {
                    matches!(script, Script::Instrumenting)
                });
                state.bytes = 0;
            }
            state.bytes += encoded.len();
            state.scripts.insert(key, Script::Instrumented(encoded));
        }
        self.scripts.instrumented.notify_all();
    }
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Some(key) = self.key.take() {
            self.scripts.lock().scripts.remove(&key);
            self.scripts.instrumented.notify_all();
        }
    }
}

#[derive(Debug, Default)]
struct BlockTable {
    blocks: Vec<Block>,
    /// Position in `blocks` by ID.
    ids: BTreeMap<u32, usize>,
    /// IDs that blocks of more than one function hash to.
    ids_shared: std::collections::BTreeSet<u32>,
    source_ids: SourceIds,
    /// Receives each new block, in registration order.
    new_blocks: Option<mpsc::Sender<Block>>,
    components: Option<Components>,
    /// In order of `blocks_start`, and the first one starts at 0.
    modules: Vec<Module>,
}

/// The most coverage modules we register with Antithesis. The last one is
/// shared by all the blocks registered after the others.
const MODULES_MAX: usize = 1024;
/// A block of the shared module reports to the slot at its ID modulo this.
const MODULE_SHARED_SLOTS_COUNT: usize = 64 * 1024;

/// The blocks that one [`BlockRegistry::register`] call added, as an
/// Antithesis coverage module with a slot per block. Blocks of different
/// modules never share a slot.
#[derive(Clone, Copy, Debug)]
struct Module {
    /// Position in `blocks` of the module's first block.
    blocks_start: usize,
    /// Where the module starts in the Antithesis coverage map, once
    /// Antithesis has told us.
    offset: Option<usize>,
    shared: bool,
}

#[derive(Debug)]
struct ModuleNew {
    index: usize,
    slots_count: usize,
    symbol_file_name: String,
}

/// Unique per module, because the first block's ID is.
fn symbol_file_name(block: &Block) -> String {
    const SCRIPT_LENGTH_MAX: usize = 96;
    let mut name = String::from("bombadil-");
    name.extend(block.script.chars().take(SCRIPT_LENGTH_MAX).map(
        |character| match character {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '.' | '-' => character,
            _ => '_',
        },
    ));
    write!(name, "-{:08x}.tsv", block.id).expect("writing to a string");
    name
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoverageComponents {
    AllScripts,
    ScriptPrefixes(Vec<String>),
}

impl CoverageComponents {
    fn includes(&self, script: &str) -> bool {
        match self {
            CoverageComponents::AllScripts => true,
            CoverageComponents::ScriptPrefixes(prefixes) => {
                prefixes.iter().any(|prefix| script.starts_with(prefix))
            }
        }
    }
}

#[derive(Debug)]
struct Components {
    scripts: CoverageComponents,
    names: Vec<String>,
    functions: HashMap<(Arc<str>, Arc<str>), Option<usize>>,
    functions_of_blocks: Vec<Option<usize>>,
    hashers: Vec<Option<FeatureHasher>>,
    functions_ran: Vec<usize>,
}

impl Components {
    fn new(scripts: CoverageComponents) -> Self {
        Components {
            scripts,
            names: Vec::new(),
            functions: HashMap::new(),
            functions_of_blocks: Vec::new(),
            hashers: Vec::new(),
            functions_ran: Vec::new(),
        }
    }

    fn register(&mut self, block: &Block) {
        let vendor = block.vendor
            || block.source.as_deref().is_some_and(|source| {
                // A source key has no leading `/`.
                source.starts_with("node_modules/")
                    || source.contains("/node_modules/")
            });
        let function = if vendor {
            None
        } else {
            *self
                .functions
                .entry((block.script.clone(), block.function.clone()))
                .or_insert_with(|| {
                    self.scripts.includes(&block.script).then(|| {
                        self.names.push(format!(
                            "coverage.{}#{}",
                            block.script, block.function
                        ));
                        self.hashers.push(None);
                        self.names.len() - 1
                    })
                })
        };
        self.functions_of_blocks.push(function);
    }
}

impl BlockRegistry {
    pub fn with_coverage_components(scripts: CoverageComponents) -> Self {
        BlockRegistry {
            table: Arc::new(Mutex::new(BlockTable {
                components: Some(Components::new(scripts)),
                ..BlockTable::default()
            })),
            scripts: Arc::default(),
        }
    }

    /// A registry that sends each new block on the returned channel, in
    /// registration order, until [`BlockRegistry::close`].
    pub fn with_channel(
        components: Option<CoverageComponents>,
    ) -> (Self, mpsc::Receiver<Block>) {
        let (sender, receiver) = mpsc::channel();
        let registry = components.map_or_else(
            BlockRegistry::default,
            BlockRegistry::with_coverage_components,
        );
        registry.lock().new_blocks = Some(sender);
        (registry, receiver)
    }

    /// Closes the channel of [`BlockRegistry::with_channel`].
    pub fn close(&self) {
        self.lock().new_blocks = None;
    }

    fn lock(&self) -> MutexGuard<'_, BlockTable> {
        self.table.lock().expect("block registry poisoned")
    }

    /// The script, instrumented and base64-encoded, if it was before.
    pub fn instrumented(&self, key: &ScriptKey) -> Option<Arc<str>> {
        match self.scripts.lock().scripts.get(key) {
            Some(Script::Instrumented(encoded)) => Some(encoded.clone()),
            _ => None,
        }
    }

    /// The script, instrumented by `instrument` unless it was before, and
    /// base64-encoded. Registers the blocks of a script instrumented now.
    /// Parallel runs load the same scripts at the same time, so a thread that
    /// finds the script being instrumented waits for it.
    pub fn instrument<E>(
        &self,
        key: ScriptKey,
        instrument: impl FnOnce() -> Result<Instrumented, E>,
    ) -> Result<Arc<str>, E> {
        let mut state = self.scripts.lock();
        loop {
            match state.scripts.get(&key) {
                Some(Script::Instrumented(encoded)) => {
                    return Ok(encoded.clone());
                }
                Some(Script::Instrumenting) => {
                    state = self
                        .scripts
                        .instrumented
                        .wait(state)
                        .expect("scripts poisoned");
                }
                None => break,
            }
        }
        state.scripts.insert(key.clone(), Script::Instrumenting);
        drop(state);

        let pending = Pending {
            scripts: &self.scripts,
            key: Some(key),
        };
        let instrumented = instrument()?;
        self.register(instrumented.blocks);
        let encoded: Arc<str> =
            BASE64_STANDARD.encode(instrumented.text).into();
        pending.finish(encoded.clone());
        Ok(encoded)
    }

    /// Registers the blocks we haven't seen before.
    ///
    /// Two blocks from different scripts can hash to the same ID. We keep
    /// the first one, and coverage of the second is counted as coverage of
    /// the first. We don't give the second a new ID, because which one
    /// comes first depends on the order the scripts load in.
    ///
    /// The new blocks become a coverage module in Antithesis.
    pub fn register(&self, blocks: impl IntoIterator<Item = Block>) {
        // TODO: write coverage files with real data
        self.register_with(
            blocks,
            MODULES_MAX,
            antithesis_fuzzer::init_coverage_module,
        );
    }

    /// `init_module` takes a slot count and a symbol file name, and returns
    /// the module's offset. We call it without holding the lock.
    fn register_with(
        &self,
        blocks: impl IntoIterator<Item = Block>,
        modules_max: usize,
        init_module: impl FnOnce(usize, &str) -> usize,
    ) {
        // We log these after releasing the lock.
        let mut shared_new: Vec<(Block, Block)> = Vec::new();
        let module_new = {
            let table = &mut *self.lock();
            let blocks_start = table.blocks.len();
            for block in blocks {
                let Some(&index) = table.ids.get(&block.id) else {
                    let index = table.blocks.len();
                    table.ids.insert(block.id, index);
                    if let Some(new_blocks) = &table.new_blocks {
                        // The receiver is gone if writing failed, which the
                        // writer reports.
                        let _ = new_blocks.send(block.clone());
                    }
                    if let Some(components) = &mut table.components {
                        components.register(&block);
                    }
                    table.blocks.push(block);
                    continue;
                };
                let registered = &table.blocks[index];
                if registered.id_key() != block.id_key()
                    && table.ids_shared.insert(block.id)
                {
                    shared_new.push((block, registered.clone()));
                }
            }
            let index = table.modules.len();
            match table.blocks.get(blocks_start) {
                Some(first) if index < modules_max => {
                    let shared = index == modules_max - 1;
                    table.modules.push(Module {
                        blocks_start,
                        offset: None,
                        shared,
                    });
                    Some(if shared {
                        ModuleNew {
                            index,
                            slots_count: MODULE_SHARED_SLOTS_COUNT,
                            symbol_file_name: "bombadil-shared.tsv".into(),
                        }
                    } else {
                        ModuleNew {
                            index,
                            slots_count: table.blocks.len() - blocks_start,
                            symbol_file_name: symbol_file_name(first),
                        }
                    })
                }
                _ => None,
            }
        };
        if let Some(module) = module_new {
            let offset =
                init_module(module.slots_count, &module.symbol_file_name);
            self.lock().modules[module.index].offset = Some(offset);
        }
        for (block, registered) in shared_new {
            log::debug!(
                "block ID {} of {} in {} is taken by {} in {}, which gets its coverage",
                block.id,
                block.function,
                block.id_key().0,
                registered.function,
                registered.id_key().0,
            );
        }
    }

    /// Call this when the run ends.
    pub fn log_ids_shared(&self) {
        let (shared, registered) = {
            let table = self.lock();
            (table.ids_shared.len(), table.ids.len())
        };
        if shared > 0 {
            let verb = if shared == 1 { "is" } else { "are" };
            log::info!(
                "{shared} of {registered} block IDs {verb} shared by blocks of different functions, which share coverage; rerun with debug logging to list them"
            );
        }
    }

    /// [`SourceId::from_url`], or the unmasked path and query if another URL
    /// already has that ID.
    pub fn source_id(&self, url: &url::Url, origin: &url::Url) -> SourceId {
        let masked = SourceId::from_url(url, origin);
        let exact = SourceId::exact(url, origin);
        if masked == exact {
            return masked;
        }
        self.lock().source_ids.claim(masked, exact)
    }

    pub fn contains(&self, id: u32) -> bool {
        self.lock().ids.contains_key(&id)
    }

    #[cfg(test)]
    fn blocks(&self) -> Vec<Block> {
        self.lock().blocks.clone()
    }

    pub fn function_hashes(&self, ids: &[u32]) -> BTreeMap<String, u64> {
        debug_assert!(ids.is_sorted());
        let table = &mut *self.lock();
        let Some(components) = &mut table.components else {
            return BTreeMap::new();
        };
        let Components {
            names,
            functions_of_blocks,
            hashers,
            functions_ran,
            ..
        } = components;
        for id in ids {
            let Some(function) = table
                .ids
                .get(id)
                .and_then(|&index| functions_of_blocks[index])
            else {
                continue;
            };
            let mut digits = [0; 10];
            let digits = decimal(*id, &mut digits);
            match &mut hashers[function] {
                Some(hasher) => hasher.feature(digits),
                hasher @ None => {
                    *hasher = Some(FeatureHasher::new(digits));
                    functions_ran.push(function);
                }
            }
        }
        functions_ran
            .drain(..)
            .filter_map(|function| {
                let hasher = hashers[function].take()?;
                Some((names[function].clone(), hasher.finish()))
            })
            .collect()
    }
}

/// Writes the blocks of `new_blocks` as JSON lines until the channel closes,
/// flushing whenever it runs empty.
pub fn write_blocks(
    new_blocks: mpsc::Receiver<Block>,
    writer: impl io::Write,
) -> io::Result<()> {
    let mut writer = io::BufWriter::new(writer);
    while let Ok(block) = new_blocks.recv() {
        for block in iter::once(block).chain(new_blocks.try_iter()) {
            serde_json::to_writer(&mut writer, &block)?;
            writer.write_all(b"\n")?;
        }
        writer.flush()?;
    }
    Ok(())
}

fn decimal(mut number: u32, buffer: &mut [u8; 10]) -> &[u8] {
    let mut start = buffer.len();
    loop {
        start -= 1;
        buffer[start] = b'0' + (number % 10) as u8;
        number /= 10;
        if number == 0 {
            return &buffer[start..];
        }
    }
}

#[cfg(test)]
impl Instrumented {
    pub(crate) fn snapshot(&self) -> String {
        let mut snapshot = format!("{}\n---- blocks ----\n", self.text);
        for block in &self.blocks {
            snapshot.push_str(&format!(
                "{:>10}  {}:{}:{}  {}",
                block.id,
                block.script,
                block.line,
                block.column,
                block.function
            ));
            if let (Some(source), Some(line)) =
                (&block.source, block.source_line)
            {
                let vendor = if block.vendor { " (vendor)" } else { "" };
                snapshot.push_str(&format!("  {source}:{line}{vendor}"));
            }
            snapshot.push('\n');
        }
        snapshot
    }
}

/// Reports covered blocks to Antithesis, each block once.
pub struct CoverageReporter {
    blocks: BlockRegistry,
    /// By position in the block registry.
    reported: Vec<bool>,
    /// Scratch space, empty between reports.
    slots: Vec<usize>,
}

impl CoverageReporter {
    pub fn new(blocks: BlockRegistry) -> Self {
        CoverageReporter {
            blocks,
            reported: Vec::new(),
            slots: Vec::new(),
        }
    }

    pub fn report(&mut self, ids: &[u32]) {
        self.report_with(ids, antithesis_fuzzer::notify_coverage);
    }

    /// `notify` takes a slot of the Antithesis coverage map. We call it
    /// without holding the lock.
    fn report_with(&mut self, ids: &[u32], notify: impl FnMut(usize)) {
        if ids.is_empty() {
            return;
        }
        {
            let table = self.blocks.lock();
            if self.reported.len() < table.blocks.len() {
                self.reported.resize(table.blocks.len(), false);
            }
            for id in ids {
                let Some(&index) = table.ids.get(id) else {
                    continue;
                };
                if self.reported[index] {
                    continue;
                }
                let module = table
                    .modules
                    .partition_point(|module| module.blocks_start <= index)
                    - 1;
                let Module {
                    blocks_start,
                    offset,
                    shared,
                } = table.modules[module];
                // Another thread is registering the module right now, so we
                // leave the block for the next time it runs.
                let Some(offset) = offset else {
                    continue;
                };
                let slot = if shared {
                    *id as usize % MODULE_SHARED_SLOTS_COUNT
                } else {
                    index - blocks_start
                };
                self.reported[index] = true;
                self.slots.push(offset + slot);
            }
        }
        self.slots.drain(..).for_each(notify);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::{
        Generator, TestCase,
        generators::{booleans, integers, optional, sampled_from, text, vecs},
        one_of,
    };
    use std::collections::BTreeSet;
    /// Blocks with IDs from a small range, so batches overlap.
    #[hegel::composite]
    fn blocks(tc: &TestCase) -> Block {
        Block {
            id: tc.draw_silent(integers::<u32>().max_value(15)),
            script: tc.draw_silent(text()).into(),
            function: tc.draw_silent(text()).into(),
            line: tc.draw_silent(integers::<u32>().min_value(1).max_value(9)),
            column: tc.draw_silent(integers::<u32>().max_value(9)),
            source: tc.draw_silent(optional(text())).map(Arc::from),
            source_line: tc.draw_silent(optional(integers::<u32>())),
            vendor: tc.draw_silent(booleans()),
        }
    }

    #[hegel::test]
    fn registry_keeps_the_first_block_of_each_id_in_order(tc: TestCase) {
        let blocks = tc.draw(vecs(blocks()).max_size(24).print_as_debug());
        let registry = BlockRegistry::default();
        registry.register(blocks.clone());
        let registered = registry.blocks();

        let ids: Vec<u32> = registered.iter().map(|block| block.id).collect();
        let unique: BTreeSet<u32> = ids.iter().copied().collect();
        assert_eq!(ids.len(), unique.len());
        assert_eq!(unique, blocks.iter().map(|block| block.id).collect());

        // Each block is the first of its ID, and they come in that order.
        let positions: Vec<usize> = registered
            .iter()
            .map(|block| {
                let first =
                    blocks.iter().position(|b| b.id == block.id).unwrap();
                assert_eq!(block, &blocks[first]);
                first
            })
            .collect();
        assert!(positions.is_sorted());
    }

    /// Blocks whose IDs meet both in the registry and in the shared module.
    #[hegel::composite]
    fn blocks_sharing_slots(tc: &TestCase) -> Block {
        let mut block = tc.draw_silent(blocks());
        let lap = tc.draw_silent(integers::<u32>().max_value(2));
        block.id += lap * MODULE_SHARED_SLOTS_COUNT as u32;
        block
    }

    #[hegel::test]
    fn coverage_slots_are_per_module_until_the_shared_one(tc: TestCase) {
        let modules_max =
            tc.draw(integers::<usize>().min_value(1).max_value(4));
        let registry = BlockRegistry::default();
        let mut reporter = CoverageReporter::new(registry.clone());
        let mut slots_expected: BTreeMap<u32, usize> = BTreeMap::new();
        let mut modules_count = 0;
        let mut offset_shared = None;
        let mut offset_next = 0;
        let mut names = BTreeSet::new();
        let mut ids_reported = BTreeSet::new();

        for _ in 0..tc.draw(integers::<usize>().max_value(8)) {
            let batch = tc.draw(
                vecs(blocks_sharing_slots()).max_size(6).print_as_debug(),
            );
            let mut ids_new = Vec::new();
            for block in &batch {
                if !slots_expected.contains_key(&block.id)
                    && !ids_new.contains(&block.id)
                {
                    ids_new.push(block.id);
                }
            }
            let gap = tc.draw(integers::<usize>().max_value(3));
            let mut module = None;
            registry.register_with(batch, modules_max, |slots_count, name| {
                assert!(names.insert(name.to_string()), "{name} twice");
                module = Some(slots_count);
                offset_next += gap;
                offset_next
            });
            match module {
                Some(slots_count) => {
                    modules_count += 1;
                    assert!(!ids_new.is_empty());
                    if modules_count == modules_max {
                        assert_eq!(slots_count, MODULE_SHARED_SLOTS_COUNT);
                        offset_shared = Some(offset_next);
                    } else {
                        assert_eq!(slots_count, ids_new.len());
                    }
                    offset_next += slots_count;
                }
                None => {
                    assert!(ids_new.is_empty() || offset_shared.is_some())
                }
            }
            for (index, id) in ids_new.into_iter().enumerate() {
                let slot = match offset_shared {
                    Some(offset) => {
                        offset + id as usize % MODULE_SHARED_SLOTS_COUNT
                    }
                    None => offset_next - module.unwrap() + index,
                };
                slots_expected.insert(id, slot);
            }

            let known: Vec<u32> = slots_expected.keys().copied().collect();
            let ids = tc.draw(vecs(one_of!(
                integers::<usize>()
                    .max_value(known.len())
                    .map(move |index| known.get(index).copied().unwrap_or(0)),
                integers::<u32>()
            )));
            let mut slots = Vec::new();
            reporter.report_with(&ids, |slot| slots.push(slot));
            let expected: Vec<usize> = ids
                .iter()
                .filter(|id| {
                    slots_expected.contains_key(id) && ids_reported.insert(**id)
                })
                .map(|id| slots_expected[id])
                .collect();
            assert_eq!(slots, expected);
        }
    }

    #[hegel::test]
    fn new_blocks_are_written_as_json_lines(tc: TestCase) {
        let batches = tc.draw(
            vecs(vecs(blocks()).max_size(6))
                .max_size(6)
                .print_as_debug(),
        );
        let (registry, new_blocks) = BlockRegistry::with_channel(None);
        for batch in batches {
            registry.register(batch);
        }
        registry.close();
        let mut written = Vec::new();
        write_blocks(new_blocks, &mut written).unwrap();

        let lines: Vec<serde_json::Value> = written
            .split_inclusive(|&byte| byte == b'\n')
            .map(|line| {
                assert_eq!(line.last(), Some(&b'\n'));
                serde_json::from_slice(line).unwrap()
            })
            .collect();
        let expected: Vec<serde_json::Value> = registry
            .blocks()
            .iter()
            .map(|block| {
                let mut expected = serde_json::json!({
                    "id": block.id,
                    "script": &*block.script,
                    "function": &*block.function,
                    "line": block.line,
                    "column": block.column,
                });
                if let Some(source) = &block.source {
                    expected["source"] = (&**source).into();
                }
                if let Some(source_line) = block.source_line {
                    expected["source_line"] = source_line.into();
                }
                if block.vendor {
                    expected["vendor"] = true.into();
                }
                expected
            })
            .collect();
        assert_eq!(lines, expected);
    }

    #[hegel::test]
    fn block_ids_fit_in_31_bits(tc: TestCase) {
        let script = tc.draw(text());
        let function = tc.draw(text());
        let ordinal = tc.draw(integers::<u32>());
        assert!(block_id(&script, &function, ordinal) < 1 << BLOCK_ID_BITS);
    }

    /// Pins the ID function: IDs live in cached scripts and coverage tables.
    #[test]
    fn block_ids_are_pinned() {
        insta::assert_snapshot!(
            [
                block_id("/app.js", "<top>", 0),
                block_id("/app.js", "<top>", 1),
                block_id("/app.js", "Store.add", 0),
                block_id("/index.html#inline0", "<top>", 0),
            ]
            .map(|id| id.to_string())
            .join("\n")
        );
    }

    #[hegel::composite]
    fn blocks_of_few_functions(tc: &TestCase) -> Block {
        let script = one_of!(
            sampled_from(&["/app.js", "/assets/chunk.js", "/assets/app.js"])
                .map(str::to_string),
            text()
        );
        let source = one_of!(
            sampled_from(&[
                "src/app.ts",
                "node_modules/react/index.js",
                "packages/node_modules/lodash/map.js",
                "src/node_modules",
                "src/my_node_modules/x.js",
            ])
            .map(str::to_string),
            text()
        );
        Block {
            id: tc.draw_silent(integers::<u32>().max_value(31)),
            script: tc.draw_silent(script).into(),
            function: tc
                .draw_silent(one_of!(
                    sampled_from(&["<top>", "render", "Store.add"])
                        .map(str::to_string),
                    text()
                ))
                .into(),
            line: tc.draw_silent(integers::<u32>().min_value(1)),
            column: tc.draw_silent(integers::<u32>()),
            source: tc.draw_silent(optional(source)).map(Arc::from),
            source_line: tc.draw_silent(optional(integers::<u32>())),
            vendor: tc.draw_silent(booleans()),
        }
    }

    #[hegel::composite]
    fn coverage_components(tc: &TestCase) -> CoverageComponents {
        if tc.draw_silent(booleans()) {
            return CoverageComponents::AllScripts;
        }
        let prefix = one_of!(
            sampled_from(&["/a", "/app.js", "/assets/", "/assets/app.js?"])
                .map(str::to_string),
            text()
        );
        CoverageComponents::ScriptPrefixes(tc.draw_silent(vecs(prefix)))
    }

    #[hegel::composite]
    fn ids_ran(tc: &TestCase) -> Vec<u32> {
        let ids: BTreeSet<u32> = tc
            .draw_silent(vecs(one_of!(
                integers::<u32>().max_value(31),
                integers::<u32>()
            )))
            .into_iter()
            .collect();
        ids.into_iter().collect()
    }

    #[hegel::test]
    fn function_hashes_are_of_the_included_functions_ids(tc: TestCase) {
        let components = tc.draw(coverage_components().print_as_debug());
        let batches = tc.draw(
            vecs(vecs(blocks_of_few_functions()).max_size(24))
                .max_size(4)
                .print_as_debug(),
        );
        let registry =
            BlockRegistry::with_coverage_components(components.clone());
        for batch in batches {
            registry.register(batch);
            let ids = tc.draw(ids_ran());
            let blocks = registry.blocks();

            let mut ids_of_functions: BTreeMap<String, Vec<String>> =
                BTreeMap::new();
            for id in &ids {
                let Some(block) = blocks.iter().find(|block| block.id == *id)
                else {
                    continue;
                };
                let in_node_modules =
                    block.source.as_deref().is_some_and(|source| {
                        source
                            .split('/')
                            .rev()
                            .skip(1)
                            .any(|directory| directory == "node_modules")
                    });
                let included = match &components {
                    CoverageComponents::AllScripts => true,
                    CoverageComponents::ScriptPrefixes(prefixes) => prefixes
                        .iter()
                        .any(|prefix| block.script.starts_with(prefix)),
                };
                if included && !block.vendor && !in_node_modules {
                    ids_of_functions
                        .entry(format!(
                            "coverage.{}#{}",
                            block.script, block.function
                        ))
                        .or_default()
                        .push(id.to_string());
                }
            }
            let expected: BTreeMap<String, u64> = ids_of_functions
                .into_iter()
                .map(|(name, ids)| {
                    let hash = bombadil::model::feature_hash(
                        ids.iter().map(String::as_str),
                    );
                    (name, hash.unwrap())
                })
                .collect();
            assert_eq!(registry.function_hashes(&ids), expected);
        }
    }

    #[hegel::test]
    fn function_hashes_are_none_without_coverage_components(tc: TestCase) {
        let registry = BlockRegistry::default();
        registry.register(
            tc.draw(vecs(blocks_of_few_functions()).print_as_debug()),
        );
        assert!(registry.function_hashes(&tc.draw(ids_ran())).is_empty());
    }

    #[derive(Debug)]
    struct ScriptRequest {
        script: u8,
        fails: bool,
    }

    #[hegel::composite]
    fn script_requests(tc: &TestCase) -> ScriptRequest {
        ScriptRequest {
            script: tc.draw_silent(integers::<u8>().max_value(3)),
            fails: tc.draw_silent(booleans()),
        }
    }

    fn script_key(script: u8) -> ScriptKey {
        ScriptKey {
            source_id: SourceId(format!("/{script}.js").into()),
            content: u64::from(script),
        }
    }

    fn script_text(script: u8) -> String {
        format!("instrumented script {script}")
    }

    #[hegel::test]
    fn registry_instruments_a_script_until_it_succeeds_once(tc: TestCase) {
        let requests =
            tc.draw(vecs(script_requests()).max_size(24).print_as_debug());
        let registry = BlockRegistry::default();
        let mut instrumented = BTreeSet::new();
        for ScriptRequest { script, fails } in requests {
            let mut calls = 0;
            let result = registry.instrument(script_key(script), || {
                calls += 1;
                if fails {
                    return Err(());
                }
                Ok(Instrumented {
                    text: script_text(script),
                    blocks: Vec::new(),
                })
            });
            let encoded = BASE64_STANDARD.encode(script_text(script));
            if instrumented.contains(&script) {
                assert_eq!(calls, 0);
                assert_eq!(result.as_deref(), Ok(encoded.as_str()));
            } else if fails {
                assert_eq!(calls, 1);
                assert_eq!(result, Err(()));
            } else {
                assert_eq!(calls, 1);
                assert_eq!(result.as_deref(), Ok(encoded.as_str()));
                instrumented.insert(script);
            }
            assert_eq!(
                registry.instrumented(&script_key(script)).is_some(),
                instrumented.contains(&script)
            );
        }
    }

    #[test]
    fn registry_instruments_a_script_once_for_threads_asking_at_once() {
        let registry = BlockRegistry::default();
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let threads = 4;
        let barrier = std::sync::Barrier::new(threads);
        let results: Vec<_> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..threads)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        registry.instrument(script_key(0), || {
                            calls.fetch_add(
                                1,
                                std::sync::atomic::Ordering::SeqCst,
                            );
                            // Long enough for the others to find it being
                            // instrumented.
                            std::thread::sleep(
                                std::time::Duration::from_millis(50),
                            );
                            Ok::<_, ()>(Instrumented {
                                text: script_text(0),
                                blocks: Vec::new(),
                            })
                        })
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .collect()
        });
        assert_eq!(calls.into_inner(), 1);
        let encoded = BASE64_STANDARD.encode(script_text(0));
        for result in results {
            assert_eq!(result.as_deref(), Ok(encoded.as_str()));
        }
    }
}
