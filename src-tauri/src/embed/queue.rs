use crate::embed::model::ModelRegistry;
use crate::embed::units::{Unit, UnitStore, chunk_text};
use crate::indexer::IndexingStatus;
use crate::indexer::MAX_EXTRACTION_ATTEMPTS;
use crate::indexer::content::{
    is_indexable_extension, is_indexable_file_name, read_text_content_checked,
};
use crate::indexer::metadata_db::MetadataDb;
use parking_lot::RwLock;
use rayon::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

/// Cached chunk vectors for one content hash.
type CachedChunks = Arc<Vec<(usize, usize, Vec<i8>)>>;

pub struct EmbeddingQueue {
    pub model: std::sync::Arc<ModelRegistry>,
    pub unit_store: Arc<RwLock<UnitStore>>,
    pub is_running: Arc<AtomicBool>,
    pub query_in_flight: Arc<AtomicBool>,
    pub status: Option<Arc<RwLock<IndexingStatus>>>,
    pub app_handle: Option<Arc<RwLock<Option<tauri::AppHandle>>>>,
    worker_handle: Option<JoinHandle<()>>,
}

impl EmbeddingQueue {
    pub fn new(
        model: std::sync::Arc<ModelRegistry>,
        unit_store: Arc<RwLock<UnitStore>>,
        status: Option<Arc<RwLock<IndexingStatus>>>,
        app_handle: Option<Arc<RwLock<Option<tauri::AppHandle>>>>,
    ) -> Self {
        Self {
            model,
            unit_store,
            is_running: Arc::new(AtomicBool::new(false)),
            query_in_flight: Arc::new(AtomicBool::new(false)),
            status,
            app_handle,
            worker_handle: None,
        }
    }

    fn emit_status(
        app_handle: &Option<Arc<RwLock<Option<tauri::AppHandle>>>>,
        status: &Option<Arc<RwLock<IndexingStatus>>>,
    ) {
        if let (Some(app_arc), Some(st_arc)) = (app_handle, status) {
            let st = st_arc.read().clone();
            if let Some(handle) = app_arc.read().as_ref() {
                use tauri::Emitter;
                let _ = handle.emit("indexing-status", &st);
            }
        }
    }

    /// Starts the background embedding worker.
    /// Uses a bounded 2-thread Rayon pool and respects `query_in_flight` preemption.
    pub fn start(&mut self, db: Arc<MetadataDb>) {
        if self.is_running.swap(true, Ordering::SeqCst) {
            return;
        }

        let is_running = Arc::clone(&self.is_running);
        let query_in_flight = Arc::clone(&self.query_in_flight);
        let unit_store = Arc::clone(&self.unit_store);
        let status = self.status.clone();
        let app_handle = self.app_handle.clone();
        let model = self.model.clone();

        let handle = thread::Builder::new()
            .name("kensaku-embed-worker".to_string())
            .spawn(move || {
                // Rayon thread pool bounded to max 2 threads per ARCHITECTURE §5.3 / §10
                let embed_pool = rayon::ThreadPoolBuilder::new()
                    .num_threads(2)
                    .thread_name(|i| format!("kensaku-embed-{}", i))
                    .build()
                    .ok();

                let mut hash_cache: HashMap<String, CachedChunks> = HashMap::new();
                let mut was_embedding = false;

                while is_running.load(Ordering::SeqCst) {
                    // Preempt if query in flight
                    if query_in_flight.load(Ordering::SeqCst) {
                        thread::sleep(Duration::from_millis(50));
                        continue;
                    }

                    // TODO: Check battery state (e.g. AC power) and skip if on battery power

                    // Fetch unindexed nodes (indexed_gen = 0), priority: recent first, small files first
                    let pending_nodes = match db.get_nodes_for_embedding(16) {
                        Ok(nodes) => nodes,
                        Err(e) => {
                            eprintln!(
                                "[Kensaku Embedder] Failed to get nodes for embedding: {}",
                                e
                            );
                            thread::sleep(Duration::from_millis(1000));
                            continue;
                        }
                    };

                    if pending_nodes.is_empty() {
                        if was_embedding {
                            was_embedding = false;
                            if let Some(st_arc) = &status {
                                let mut st = st_arc.write();
                                st.is_embedding = false;
                                st.units_indexed = unit_store.read().len();
                                st.semantic_ready = st.units_indexed > 0;
                                let next_phase = if st.is_indexing {
                                    st.phase.clone()
                                } else {
                                    "idle".to_string()
                                };
                                st.phase = next_phase;
                            }
                            Self::emit_status(&app_handle, &status);
                        }
                        // Idle poll interval. Kept short so a crawl that stops
                        // this worker does not sit in `join` for a full second.
                        thread::sleep(Duration::from_millis(200));
                        continue;
                    }

                    if !was_embedding {
                        was_embedding = true;
                        if let Some(st_arc) = &status {
                            let mut st = st_arc.write();
                            st.is_embedding = true;
                            st.phase = "embedding".to_string();
                        }
                        Self::emit_status(&app_handle, &status);
                    }

                    let outcome = process_pending_batch(
                        &mut BatchContext {
                            db: &db,
                            model: &model,
                            unit_store: &unit_store,
                            embed_pool: embed_pool.as_ref(),
                            hash_cache: &mut hash_cache,
                            is_running: &is_running,
                            query_in_flight: &query_in_flight,
                            max_text_bytes: crate::indexer::extract::content_max_text_bytes()
                                as u64,
                            max_attempts: MAX_EXTRACTION_ATTEMPTS,
                        },
                        pending_nodes,
                        read_text_content_checked,
                    );

                    // Update indexing status progress
                    if let Some(st_arc) = &status {
                        let mut st = st_arc.write();
                        st.units_indexed = unit_store.read().len();
                        st.semantic_ready = st.units_indexed > 0;
                    }
                    Self::emit_status(&app_handle, &status);

                    // Back off briefly when every file in the batch timed out
                    // or hit a busy extractor, so transient contention does not
                    // burn through all retry attempts back-to-back.
                    if outcome.deferred_retries > 0 && outcome.completed == 0 {
                        thread::sleep(Duration::from_millis(200));
                    }
                }
            })
            .ok();

        self.worker_handle = handle;
    }

    pub fn stop(&mut self) {
        self.is_running.store(false, Ordering::SeqCst);
        if let Some(handle) = self.worker_handle.take() {
            let _ = handle.join();
        }
    }
}

type PendingNode = (u64, PathBuf, u64, u64, Option<String>);

struct BatchContext<'a> {
    db: &'a MetadataDb,
    model: &'a ModelRegistry,
    unit_store: &'a RwLock<UnitStore>,
    embed_pool: Option<&'a rayon::ThreadPool>,
    hash_cache: &'a mut HashMap<String, CachedChunks>,
    is_running: &'a AtomicBool,
    query_in_flight: &'a AtomicBool,
    max_text_bytes: u64,
    max_attempts: u32,
}

struct BatchOutcome {
    completed: usize,
    deferred_retries: usize,
}

fn process_pending_batch(
    ctx: &mut BatchContext<'_>,
    pending_nodes: Vec<PendingNode>,
    mut read_fn: impl FnMut(&Path, u64) -> (Option<String>, bool),
) -> BatchOutcome {
    let db = ctx.db;
    let model = ctx.model;
    let unit_store = ctx.unit_store;
    let embed_pool = ctx.embed_pool;
    let hash_cache = &mut *ctx.hash_cache;
    let is_running = ctx.is_running;
    let query_in_flight = ctx.query_in_flight;
    let max_text_bytes = ctx.max_text_bytes;
    let max_attempts = ctx.max_attempts;
    // Collect all units across the batch first (read + embed in parallel),
    // then do a single DB transaction + single UnitStore write.
    let mut batch_units: Vec<(u64, Unit, Vec<i8>, String)> = Vec::new();
    let mut batch_node_ids: Vec<u64> = Vec::new();
    let mut outcome = BatchOutcome {
        completed: 0,
        deferred_retries: 0,
    };

    for (node_id, path, size, _modified, _existing_hash) in pending_nodes {
        if !is_running.load(Ordering::SeqCst) {
            break;
        }
        if query_in_flight.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(50));
            break;
        }

        let filename = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let ext = path.extension().and_then(|e| e.to_str());

        // Same files and text limit as the crawl, whose units this
        // worker has to be able to rebuild.
        if !is_indexable_extension(ext)
            && !is_indexable_file_name(&filename)
            && !crate::indexer::extract::external::handles(&path)
        {
            let _ = db.update_node_indexed_gen(node_id, 1, None);
            outcome.completed += 1;
            continue;
        }

        // The crawl never reads cloud-only files, so they reach
        // this queue unembedded. Reading one here downloads it
        // (or, for a phone over Phone Link, pops "offline"),
        // so mark it done without touching its contents.
        if crate::indexer::walker::is_cloud_placeholder_path(&path) {
            let _ = db.update_node_indexed_gen(node_id, 1, None);
            outcome.completed += 1;
            continue;
        }

        // Names-only paths must never be read for content, not
        // even here: the crawl and watcher already skip them,
        // but every new row reaches this worker with
        // indexed_gen = 0. Mark it done and drop any units left
        // by a previous mode.
        if crate::indexer::extract::is_name_only_path(&path) {
            let _ = db.update_node_indexed_gen(node_id, 1, None);
            let _ = db.delete_units_for_nodes(&[node_id]);
            let ids = std::collections::HashSet::from([node_id]);
            unit_store.write().remove_units_for_nodes(&ids);
            outcome.completed += 1;
            continue;
        }

        let (content, retry) = read_fn(&path, max_text_bytes);
        // Incomplete reads (timeout or busy extractor) must stay queued under
        // the shared retry limit instead of being marked done without vectors.
        // Any partial text still gets embedded in the meantime.
        let keep_trying = if retry {
            let keep = db.record_retry(&path, max_attempts).unwrap_or(false);
            if keep {
                let _ = db.set_content_pending(&path);
                outcome.deferred_retries += 1;
            }
            keep
        } else {
            false
        };

        let Some(content) = content else {
            if !keep_trying {
                let _ = db.update_node_indexed_gen(node_id, 1, None);
                outcome.completed += 1;
            }
            continue;
        };

        // For an incomplete read that returned only whitespace, keep any
        // existing units intact rather than wiping them.
        if retry && content.trim().is_empty() {
            if !keep_trying {
                let _ = db.update_node_indexed_gen(node_id, 1, None);
                outcome.completed += 1;
            }
            continue;
        }

        let content_hash = format!("{:x}", fnv_hash(&content));

        let chunks_with_vectors = if let Some(cached) = hash_cache.get(&content_hash) {
            Arc::clone(cached)
        } else {
            let chunks = chunk_text(&content, size as usize);
            let computed: Vec<(usize, usize, Vec<i8>)> = if let Some(pool) = embed_pool {
                pool.install(|| {
                    chunks
                        .into_par_iter()
                        .map(|(start, end, chunk_str)| {
                            let vec = model.embed_to_i8(&chunk_str);
                            (start, end, vec)
                        })
                        .collect()
                })
            } else {
                chunks
                    .into_iter()
                    .map(|(start, end, chunk_str)| {
                        let vec = model.embed_to_i8(&chunk_str);
                        (start, end, vec)
                    })
                    .collect()
            };

            let computed = Arc::new(computed);
            if hash_cache.len() < 512 {
                hash_cache.insert(content_hash.clone(), Arc::clone(&computed));
            }
            computed
        };

        batch_node_ids.push(node_id);
        for (start, end, vec) in chunks_with_vectors.iter() {
            batch_units.push((
                node_id,
                Unit {
                    id: 0,
                    node_id,
                    byte_start: *start,
                    byte_end: *end,
                    model_id: model.model_id,
                },
                vec.clone(),
                content_hash.clone(),
            ));
        }

        if !keep_trying {
            // Mark node as processed (hash stored for dedup)
            let _ = db.update_node_indexed_gen(node_id, 1, Some(&content_hash));
            outcome.completed += 1;
        }
    }

    if !batch_node_ids.is_empty() {
        // Batch delete + insert in one SQLite transaction (one commit
        // instead of one per unit). The in-memory store is updated
        // afterwards so searches are not blocked behind disk writes.
        // A failed BEGIN means another writer holds a transaction on
        // this connection; its commit covers these rows.
        let began = db.begin_transaction().is_ok();
        let _ = db.delete_units_for_nodes(&batch_node_ids);
        let mut inserted: Vec<(Unit, Vec<i8>)> = Vec::with_capacity(batch_units.len());
        for (node_id, mut unit, vec, _hash) in batch_units {
            if let Ok(inserted_id) = db.insert_unit(
                node_id,
                unit.byte_start,
                unit.byte_end,
                model.model_id,
                &vec,
            ) {
                unit.id = inserted_id;
                inserted.push((unit, vec));
            }
        }
        if began {
            let _ = db.commit_transaction();
        }

        let mut unit_store_write = unit_store.write();
        let replaced: std::collections::HashSet<u64> = batch_node_ids.iter().copied().collect();
        unit_store_write.remove_units_for_nodes(&replaced);
        for (unit, vec) in inserted {
            unit_store_write.add_unit(unit, &vec);
        }
    }

    outcome
}

fn fnv_hash(data: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in data.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::fnv_hash;

    /// FNV-1a offset basis is the hash of the empty string.
    #[test]
    fn fnv_hash_empty_string_is_offset_basis() {
        assert_eq!(fnv_hash(""), 0xcbf29ce484222325u64);
    }

    /// The hash is deterministic: two calls with the same input produce the
    /// same output.
    #[test]
    fn fnv_hash_is_deterministic() {
        let h1 = fnv_hash("hello kensaku");
        let h2 = fnv_hash("hello kensaku");
        assert_eq!(h1, h2);
    }

    /// Different strings must (in the overwhelming majority of cases) produce
    /// different hashes.
    #[test]
    fn fnv_hash_differs_for_different_inputs() {
        assert_ne!(fnv_hash("foo"), fnv_hash("bar"));
        assert_ne!(fnv_hash("abc"), fnv_hash("ABC"));
        assert_ne!(fnv_hash("a"), fnv_hash("b"));
    }

    /// Single-byte inputs can be verified manually against the FNV-1a spec.
    /// FNV-1a("a") = (offset ^ 0x61) * prime
    #[test]
    fn fnv_hash_single_byte_matches_spec() {
        const OFFSET: u64 = 0xcbf29ce484222325;
        const PRIME: u64 = 0x100000001b3;
        // Correct FNV-1a order: h = (h XOR byte) * prime
        let expected = (OFFSET ^ b'a' as u64).wrapping_mul(PRIME);
        assert_eq!(fnv_hash("a"), expected);
    }

    /// Hash of "hello" is stable across builds (regression guard).
    #[test]
    fn fnv_hash_hello_is_stable() {
        // Computed independently: echo -n hello | python3 -c
        //   "import sys; h=0xcbf29ce484222325; p=0x100000001b3
        //    [h:=((h^b)*p)&0xFFFFFFFFFFFFFFFF for b in sys.stdin.buffer.read()]
        //    print(hex(h))"
        assert_eq!(fnv_hash("hello"), 0xa430d84680aabd0bu64);
    }

    fn temp_queue_dir(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "kensaku-embed-queue-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn insert_text_node(db: &super::MetadataDb, path: &std::path::Path) -> u64 {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let entry = crate::indexer::walker::FileEntry {
            id: 0,
            path: path.to_path_buf(),
            name,
            extension: Some("txt"),
            size: 64,
            modified: 100,
            is_dir: false,
            dev: 0,
            ino: 0,
            char_bloom: 0,
            content_pending: false,
        };
        db.upsert(&entry).unwrap()
    }

    fn run_one_batch(
        db: &super::MetadataDb,
        model: &super::ModelRegistry,
        unit_store: &super::RwLock<super::UnitStore>,
        max_attempts: u32,
        read_fn: impl FnMut(&std::path::Path, u64) -> (Option<String>, bool),
    ) -> super::BatchOutcome {
        let pending = db.get_nodes_for_embedding(16).unwrap();
        let mut hash_cache = super::HashMap::new();
        let running = super::AtomicBool::new(true);
        let query = super::AtomicBool::new(false);
        super::process_pending_batch(
            &mut super::BatchContext {
                db,
                model,
                unit_store,
                embed_pool: None,
                hash_cache: &mut hash_cache,
                is_running: &running,
                query_in_flight: &query,
                max_text_bytes: 1024 * 1024,
                max_attempts,
            },
            pending,
            read_fn,
        )
    }

    /// A timed-out read keeps the file queued so a later pass can embed it.
    #[test]
    fn timed_out_read_stays_queued_until_retry_succeeds() {
        let dir = temp_queue_dir("retry-succeeds");
        let db = super::MetadataDb::open_in_dir(&dir).unwrap();
        let file = dir.join("note.txt");
        std::fs::write(&file, "hello semantic world").unwrap();
        let node_id = insert_text_node(&db, &file);

        let model = super::ModelRegistry::new_static();
        let store = super::RwLock::new(super::UnitStore::new(model.dim));

        // Attempt 1: timeout returns (None, true). Node must stay queued.
        let out = run_one_batch(&db, &model, &store, 3, |_, _| (None, true));
        assert_eq!(out.deferred_retries, 1);
        assert_eq!(out.completed, 0);
        let queued = db.get_nodes_for_embedding(10).unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].0, node_id);
        assert!(db.load_all_units().unwrap().is_empty());
        assert!(db.load_all().unwrap()[0].content_pending);

        // Attempt 2: read succeeds. Node gets vectors and leaves the queue.
        let out = run_one_batch(&db, &model, &store, 3, |_, _| {
            (Some("hello semantic world".to_string()), false)
        });
        assert_eq!(out.deferred_retries, 0);
        assert_eq!(out.completed, 1);
        assert!(db.get_nodes_for_embedding(10).unwrap().is_empty());
        assert!(!db.load_all_units().unwrap().is_empty());
        assert!(!store.read().is_empty());

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Repeated timeouts stop retrying once the limit is reached so the worker
    /// does not spin on the same file forever.
    #[test]
    fn repeated_timeouts_stop_at_retry_limit() {
        let dir = temp_queue_dir("retry-limit");
        let db = super::MetadataDb::open_in_dir(&dir).unwrap();
        let file = dir.join("stuck.txt");
        std::fs::write(&file, "never finishes").unwrap();
        insert_text_node(&db, &file);

        let model = super::ModelRegistry::new_static();
        let store = super::RwLock::new(super::UnitStore::new(model.dim));

        // Attempts 1 and 2 stay queued.
        for _ in 0..2 {
            let out = run_one_batch(&db, &model, &store, 3, |_, _| (None, true));
            assert_eq!(out.deferred_retries, 1);
            assert_eq!(db.get_nodes_for_embedding(10).unwrap().len(), 1);
        }

        // Attempt 3 hits the cap and marks the node done.
        let out = run_one_batch(&db, &model, &store, 3, |_, _| (None, true));
        assert_eq!(out.deferred_retries, 0);
        assert_eq!(out.completed, 1);
        assert!(db.get_nodes_for_embedding(10).unwrap().is_empty());
        assert!(!db.load_all().unwrap()[0].content_pending);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Partial text returned alongside `retry = true` is embedded immediately
    /// while leaving the node queued so the complete read replaces it later.
    #[test]
    fn partial_read_embeds_text_and_stays_queued_for_completion() {
        let dir = temp_queue_dir("partial-retry");
        let db = super::MetadataDb::open_in_dir(&dir).unwrap();
        let file = dir.join("partial.txt");
        std::fs::write(&file, "page one\npage two").unwrap();
        let node_id = insert_text_node(&db, &file);

        let model = super::ModelRegistry::new_static();
        let store = super::RwLock::new(super::UnitStore::new(model.dim));

        // Attempt 1: partial text with retry = true.
        let out = run_one_batch(&db, &model, &store, 3, |_, _| {
            (Some("page one partial content".to_string()), true)
        });
        assert_eq!(out.deferred_retries, 1);
        assert_eq!(out.completed, 0);
        assert_eq!(
            db.get_nodes_for_embedding(10).unwrap().len(),
            1,
            "node must stay queued after partial extraction"
        );
        assert!(db.load_all().unwrap()[0].content_pending);
        let partial_units = db.load_all_units().unwrap();
        assert!(
            !partial_units.is_empty(),
            "partial text should still be searchable while retry is pending"
        );
        let partial_vec = partial_units[0].1.clone();

        // Attempt 2: complete read replaces the partial units and finishes.
        let out = run_one_batch(&db, &model, &store, 3, |_, _| {
            (
                Some("page one and page two full content with additional terms".to_string()),
                false,
            )
        });
        assert_eq!(out.deferred_retries, 0);
        assert_eq!(out.completed, 1);
        assert!(db.get_nodes_for_embedding(10).unwrap().is_empty());
        let final_units = db.load_all_units().unwrap();
        assert!(!final_units.is_empty());
        assert!(final_units.iter().all(|(u, _)| u.node_id == node_id));
        assert_eq!(store.read().len(), final_units.len());
        assert_ne!(final_units[0].1, partial_vec);

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
