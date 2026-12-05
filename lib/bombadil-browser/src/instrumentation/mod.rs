pub mod html;
pub mod js;
pub mod source_id;

use std::collections::HashMap;
use std::io::{self, Write};
use std::iter;
use std::sync::{Arc, Condvar, Mutex, mpsc};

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
    /// The script's [`source_id::SourceId`].
    pub script: Arc<str>,
    /// Enclosing class and named function names joined by `.`, or `<top>`.
    /// Anonymous functions count as their enclosing name.
    pub function: Arc<str>,
    /// 1-based line in the script. For inline scripts, relative to the
    /// script's own text.
    pub line: u32,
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

/// Every block instrumented so far, in registration order, shared between
/// clones. Outlives a run, since browsers serve cached scripts without
/// instrumenting them again.
#[derive(Clone, Debug, Default)]
pub struct BlockRegistry {
    table: Arc<Mutex<BlockTable>>,
    cache: Arc<InstrumentationCache>,
}

/// Maximum total bytes of base64-encoded instrumented responses kept in the
/// cross-session cache. Prevents unbounded memory growth on apps that serve
/// unique dynamic HTML or per-request scripts.
const CACHE_MAX_BYTES: usize = 256 * 1024 * 1024;

#[derive(Hash, PartialEq, Eq, Clone, Debug)]
pub struct InstrumentationCacheKey {
    pub source_id: Arc<str>,
    pub is_html: bool,
    pub body_len: usize,
    pub body_hash: u64,
}

#[derive(Debug)]
enum CacheEntry {
    InProgress,
    Ready(Arc<str>),
}

#[derive(Debug, Default)]
struct CacheState {
    entries: HashMap<InstrumentationCacheKey, CacheEntry>,
    total_bytes: usize,
}

/// Maximum entries in the HTTP-header fast-path cache.
const HTTP_CACHE_MAX_ENTRIES: usize = 1024;

#[derive(Debug, Default)]
struct InstrumentationCache {
    state: Mutex<CacheState>,
    /// Fast lookup for HTTP-cacheable scripts (strong `ETag` or public
    /// long-lived `Cache-Control`) so we can fulfill directly without calling
    /// `Fetch.getResponseBody`.
    http_entries: Mutex<HashMap<String, (Arc<str>, String)>>,
    ready: Condvar,
}

#[derive(Debug, Default)]
struct BlockTable {
    blocks: Vec<Block>,
    /// Position in `blocks` by ID.
    ids: std::collections::BTreeMap<u32, usize>,
    /// IDs that blocks of more than one function hash to.
    ids_shared: std::collections::BTreeSet<u32>,
    source_ids: SourceIds,
    /// Receives each new block, in registration order.
    new_blocks: Option<mpsc::Sender<Block>>,
}

impl BlockRegistry {
    /// A registry that sends each new block on the returned channel, in
    /// registration order, until [`BlockRegistry::close`].
    pub fn with_channel() -> (Self, mpsc::Receiver<Block>) {
        let (sender, receiver) = mpsc::channel();
        let registry = BlockRegistry::default();
        registry.lock().new_blocks = Some(sender);
        (registry, receiver)
    }

    /// Closes the channel of [`BlockRegistry::with_channel`].
    pub fn close(&self) {
        self.lock().new_blocks = None;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BlockTable> {
        self.table.lock().expect("block registry poisoned")
    }

    pub fn get_http_cached(&self, key: &str) -> Option<(Arc<str>, String)> {
        self.cache
            .http_entries
            .lock()
            .expect("http cache lock poisoned")
            .get(key)
            .cloned()
    }

    pub fn put_http_cached(
        &self,
        key: String,
        encoded_body: Arc<str>,
        etag: String,
    ) {
        let mut entries = self
            .cache
            .http_entries
            .lock()
            .expect("http cache lock poisoned");
        if entries.len() >= HTTP_CACHE_MAX_ENTRIES
            && !entries.contains_key(&key)
        {
            entries.clear();
        }
        entries.insert(key, (encoded_body, etag));
    }

    /// Returns the cached base64-encoded instrumented response body for `key`,
    /// or computes it once via `instrument` (deduplicating concurrent in-flight
    /// requests across parallel workers) and registers its blocks.
    pub fn get_or_instrument<E>(
        &self,
        key: InstrumentationCacheKey,
        instrument: impl FnOnce() -> Result<(String, Vec<Block>), E>,
    ) -> Result<Arc<str>, E> {
        use base64::Engine;
        use base64::prelude::BASE64_STANDARD;

        {
            let mut state =
                self.cache.state.lock().expect("cache lock poisoned");
            loop {
                match state.entries.get(&key) {
                    Some(CacheEntry::Ready(encoded)) => {
                        return Ok(encoded.clone());
                    }
                    Some(CacheEntry::InProgress) => {
                        state = self
                            .cache
                            .ready
                            .wait(state)
                            .expect("cache condvar poisoned");
                    }
                    None => {
                        state
                            .entries
                            .insert(key.clone(), CacheEntry::InProgress);
                        break;
                    }
                }
            }
        }

        // Guard ensures `InProgress` is removed and waiters are woken on error or panic.
        struct InProgressGuard<'a> {
            cache: &'a InstrumentationCache,
            key: Option<InstrumentationCacheKey>,
        }
        impl Drop for InProgressGuard<'_> {
            fn drop(&mut self) {
                if let Some(key) = self.key.take() {
                    let mut state =
                        self.cache.state.lock().expect("cache lock poisoned");
                    state.entries.remove(&key);
                    self.cache.ready.notify_all();
                }
            }
        }

        let mut guard = InProgressGuard {
            cache: &self.cache,
            key: Some(key.clone()),
        };

        let (text, blocks) = instrument()?;
        hotpath::measure_block!("inst::blocks_register", self.register(blocks));
        let encoded: Arc<str> = hotpath::measure_block!(
            "inst::encode_body",
            BASE64_STANDARD.encode(text)
        )
        .into();

        {
            let mut state =
                self.cache.state.lock().expect("cache lock poisoned");
            if encoded.len() <= CACHE_MAX_BYTES {
                if state.total_bytes.saturating_add(encoded.len())
                    > CACHE_MAX_BYTES
                {
                    state.entries.retain(|_, entry| {
                        matches!(entry, CacheEntry::InProgress)
                    });
                    state.total_bytes = 0;
                }
                state.total_bytes += encoded.len();
                state
                    .entries
                    .insert(key, CacheEntry::Ready(encoded.clone()));
            } else {
                state.entries.remove(&key);
            }
            guard.key = None;
            self.cache.ready.notify_all();
        }

        Ok(encoded)
    }

    /// Registers the blocks we haven't seen before.
    ///
    /// Two blocks from different scripts can hash to the same ID. We keep
    /// the first one, and coverage of the second is counted as coverage of
    /// the first. We don't give the second a new ID, because which one
    /// comes first depends on the order the scripts load in.
    pub fn register(&self, blocks: impl IntoIterator<Item = Block>) {
        // We log these after releasing the lock.
        let mut shared_new: Vec<(Block, Block)> = Vec::new();
        {
            let table = &mut *self.lock();
            for block in blocks {
                let Some(&index) = table.ids.get(&block.id) else {
                    let index = table.blocks.len();
                    table.ids.insert(block.id, index);
                    if let Some(new_blocks) = &table.new_blocks {
                        // The receiver is gone if writing failed, which the
                        // writer reports.
                        let _ = new_blocks.send(block.clone());
                    }
                    table.blocks.push(block);
                    continue;
                };
                let registered = &table.blocks[index];
                if (&registered.script, &registered.function)
                    != (&block.script, &block.function)
                    && table.ids_shared.insert(block.id)
                {
                    shared_new.push((block, registered.clone()));
                }
            }
        }
        for (block, registered) in shared_new {
            log::debug!(
                "block ID {} of {} in {} is taken by {} in {}, which gets its coverage",
                block.id,
                block.function,
                block.script,
                registered.function,
                registered.script,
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

#[cfg(test)]
impl Instrumented {
    pub(crate) fn snapshot(&self) -> String {
        let mut snapshot = format!("{}\n---- blocks ----\n", self.text);
        for block in &self.blocks {
            snapshot.push_str(&format!(
                "{:>10}  {}:{}  {}\n",
                block.id, block.script, block.line, block.function
            ));
        }
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hegel::{
        Generator, TestCase,
        generators::{integers, text, vecs},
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

    #[hegel::test]
    fn new_blocks_are_written_as_json_lines(tc: TestCase) {
        let batches = tc.draw(
            vecs(vecs(blocks()).max_size(6))
                .max_size(6)
                .print_as_debug(),
        );
        let (registry, new_blocks) = BlockRegistry::with_channel();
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
                serde_json::json!({
                    "id": block.id,
                    "script": &*block.script,
                    "function": &*block.function,
                    "line": block.line,
                })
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
}
