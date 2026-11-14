//! The History searches: a fuzzy match on the display path, a regex on the
//! content, and a rank by the embedding similarity. Each search reads only
//! the entries that pass the filter of the client.

use crate::embed::{EmbedIndex, cosine};
use crate::embedder::{diff_text, entry_snapshots, turn_text};
use crate::store::{Store, entry_key};
use nucleo_matcher::{Config, Matcher, Utf32Str};
use recap_api::{EntryFields, EntryId, EntryKind, Filter, SEMANTIC_SCORE_SCALE, SearchMatch};
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::Path;

/// The number of results that a semantic search keeps. The list is ranked,
/// so a long list of weak matches adds noise and no information.
const SEMANTIC_TOP_K: usize = 50;

/// How far below the best score a result can be and still appear. Qwen3
/// cosine scores are mostly between 0.2 and 0.8, so an absolute floor does
/// not work well. The distance to the best result is stable.
const SEMANTIC_REL_FLOOR: f32 = 0.15;

/// The name of the diff text database in the cache root.
pub const CONTENT_DB: &str = "content.db";

/// The searchable text of each entry, keyed by entry id. A prompt stores its
/// text and its response. A file change stores its `+`/`-` diff lines. The
/// server removes the text of an entry that changes (see
/// [`crate::server`]).
///
/// The diff text of a file change is also in the database [`CONTENT_DB`],
/// keyed by [`Store::diff_key`]. The diff of all file changes reads
/// approximately 2.5 GB of snapshots, so the server calculates each diff
/// only one time. The text of a prompt is not in the database, because the
/// store holds it in memory.
#[derive(Default)]
pub struct ContentCache {
    texts: HashMap<EntryId, String>,
    /// `None` for a server without a cache directory (the tests), or when
    /// the database does not open.
    db: Option<Connection>,
}

impl ContentCache {
    /// A cache that reads and writes the diff text database in the cache
    /// root. If the database does not open, the cache works without it.
    pub fn with_db() -> ContentCache {
        ContentCache::with_db_at(&crate::paths::cache_root().join(CONTENT_DB))
    }

    fn with_db_at(path: &Path) -> ContentCache {
        let db = open_content_db(path)
            .inspect_err(|e| log::error!("content cache: cannot open {}: {e}", path.display()))
            .ok();
        ContentCache {
            texts: HashMap::new(),
            db,
        }
    }

    /// Remove the text of a changed entry from memory. The database row
    /// stays: its key is the pair of snapshots, not the entry.
    pub fn remove(&mut self, id: &EntryId) {
        self.texts.remove(id);
    }
}

fn open_content_db(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE IF NOT EXISTS diff_text (
             key  TEXT PRIMARY KEY,
             text TEXT NOT NULL
         );",
    )?;
    Ok(conn)
}

/// Write the calculated diff texts in one transaction.
fn write_diff_texts(conn: &mut Connection, rows: &[(EntryId, String, Option<String>)]) -> rusqlite::Result<()> {
    let tx = conn.transaction()?;
    {
        let mut stmt = tx.prepare("INSERT OR REPLACE INTO diff_text (key, text) VALUES (?1, ?2)")?;
        for (_, text, key) in rows {
            if let Some(key) = key {
                stmt.execute([key, text])?;
            }
        }
    }
    tx.commit()
}

/// What one search read, for the log.
#[derive(Debug, Default)]
pub struct SearchScan {
    /// The entries that pass the filter.
    pub candidates: usize,
    /// Content search: the candidates whose text the cache held.
    pub cached: usize,
    /// Content search: the file changes whose text the database held.
    pub from_db: usize,
    /// Content search: the file changes whose two snapshots the search read.
    pub snapshots_read: usize,
    /// Content search: the bytes of those snapshots.
    pub bytes_read: u64,
    /// Semantic search: the candidates without a vector.
    pub without_vector: usize,
}

/// Fuzzy-match the display path of each entry. For a prompt, match only the
/// project chain: the display path of a prompt ends with the whole prompt
/// text, and a short query matches almost every long text. The content
/// search finds prompt text.
pub fn path_matches(store: &Store, filter: &Filter, query: &str) -> (Vec<SearchMatch>, SearchScan) {
    // nucleo's raw `Matcher` needs a lowercase needle when `ignore_case` is
    // on: an uppercase char fails a debug assertion inside the matcher.
    let query = query.to_lowercase();
    let mut matcher = Matcher::new(Config::DEFAULT);
    let mut needle_buf: Vec<char> = Vec::new();
    let needle = Utf32Str::new(&query, &mut needle_buf);
    let names = &store.history.project_names;

    let mut hay_buf: Vec<char> = Vec::new();
    let mut indices: Vec<u32> = Vec::new();
    let mut results: Vec<SearchMatch> = Vec::new();
    let candidates = store.filtered(filter);
    let scan = SearchScan {
        candidates: candidates.len(),
        ..SearchScan::default()
    };
    for idx in candidates {
        let entry = &store.history.entries[idx];
        let s = if !entry.is_file_change() {
            let (chain, _) = entry.display_path_segments(names);
            chain.join(" → ")
        } else {
            entry.display_path(names)
        };
        hay_buf.clear();
        let haystack = Utf32Str::new(&s, &mut hay_buf);
        indices.clear();
        if let Some(score) = matcher.fuzzy_indices(haystack, needle, &mut indices) {
            results.push(SearchMatch {
                id: store.id_at(idx).clone(),
                indices: indices.clone(),
                score,
            });
        }
    }
    // The best score first. A stable sort keeps the newest first on a tie.
    results.sort_by(|a, b| b.score.cmp(&a.score));
    (results, scan)
}

/// Match the query as a case-insensitive regex against the diff body of a
/// file change and the text and response of a prompt. An invalid regex
/// gives no match. The result is newest first.
pub fn content_matches(
    store: &Store,
    cache: &mut ContentCache,
    filter: &Filter,
    query: &str,
) -> (Vec<SearchMatch>, SearchScan) {
    let indices = store.filtered(filter);
    let mut scan = SearchScan {
        candidates: indices.len(),
        ..SearchScan::default()
    };
    let Ok(regex) = recap_api::content_regex(query) else {
        return (Vec::new(), scan);
    };
    fill_content_cache(store, cache, &indices, &mut scan);

    let matches = indices
        .into_iter()
        .filter(|&idx| {
            cache
                .texts
                .get(store.id_at(idx))
                .is_some_and(|text| regex.is_match(text))
        })
        .map(|idx| SearchMatch {
            id: store.id_at(idx).clone(),
            indices: Vec::new(),
            score: 0,
        })
        .collect();
    (matches, scan)
}

/// Add the searchable text of at most `limit` entries that the cache does
/// not hold. The function returns the scan and the number of texts that it
/// added: zero when the cache is complete. The server calls this function
/// after a load, so that a search does not wait for the snapshots.
pub fn warm_content_cache(
    store: &Store,
    cache: &mut ContentCache,
    limit: usize,
) -> (SearchScan, usize) {
    let indices: Vec<usize> = (0..store.len())
        .filter(|&i| {
            !matches!(store.history.entries[i].kind, EntryKind::Compaction { .. })
                && !cache.texts.contains_key(store.id_at(i))
        })
        .take(limit)
        .collect();
    let mut scan = SearchScan {
        candidates: indices.len(),
        ..SearchScan::default()
    };
    let before = cache.texts.len();
    fill_content_cache(store, cache, &indices, &mut scan);
    (scan, cache.texts.len() - before)
}

/// Calculate the searchable text of each entry in `indices` that the cache
/// does not hold yet.
///
/// The cache keeps the text of every entry, also of an entry that does not
/// match the query. The text of all entries is approximately 70 MB, but the
/// snapshots that a file change diffs are approximately 2 GB. The function
/// reads the diff text of a file change from the database. If the database
/// does not hold the text, the function reads the two snapshots on all
/// cores, and writes the diff text to the database.
fn fill_content_cache(
    store: &Store,
    cache: &mut ContentCache,
    indices: &[usize],
    scan: &mut SearchScan,
) {
    let ContentCache { texts, db } = cache;
    let mut todo: Vec<usize> = indices
        .iter()
        .copied()
        .filter(|&i| !texts.contains_key(store.id_at(i)))
        .collect();
    scan.cached = indices.len() - todo.len();
    if todo.is_empty() {
        return;
    }

    if let Some(conn) = db.as_ref()
        && let Ok(mut stmt) = conn.prepare_cached("SELECT text FROM diff_text WHERE key = ?1")
    {
        todo.retain(|&idx| {
            if !store.history.entries[idx].is_file_change() {
                return true;
            }
            match stmt.query_row([store.diff_key(idx)], |r| r.get::<_, String>(0)) {
                Ok(text) => {
                    texts.insert(store.id_at(idx).clone(), text);
                    scan.from_db += 1;
                    false
                }
                // No row, or a failed read: calculate the text.
                Err(_) => true,
            }
        });
        if todo.is_empty() {
            return;
        }
    }

    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(todo.len());
    let chunk = todo.len().div_ceil(threads);

    // Each row is the id, the text, and the database key. The key is `None`
    // for a text that the database must not hold.
    type Row = (EntryId, String, Option<String>);
    let parts: Vec<(Vec<Row>, usize, u64)> = std::thread::scope(|scope| {
        let handles: Vec<_> = todo
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || {
                    let mut out: Vec<Row> = Vec::new();
                    let (mut read, mut bytes) = (0usize, 0u64);
                    for &idx in part {
                        let entry = &store.history.entries[idx];
                        let id = store.id_at(idx).clone();
                        match &entry.kind {
                            EntryKind::Prompt { .. } => out.push((id, turn_text(entry), None)),
                            EntryKind::FileChange => {
                                let (old_content, new_content) = entry_snapshots(store, idx);
                                read += 1;
                                bytes += (old_content.len() + new_content.len()) as u64;
                                // A snapshot that is not on the disk reads
                                // as empty text. That diff is not permanent
                                // data, so it stays out of the database.
                                let complete = entry.snapshot_path.is_file()
                                    && store.prev_snapshot(idx).is_none_or(Path::is_file);
                                let key = complete.then(|| store.diff_key(idx));
                                out.push((id, diff_text(&old_content, &new_content), key));
                            }
                            // The summary of a compaction is not searchable
                            // text (see the embedder jobs).
                            EntryKind::Compaction { .. } => {}
                        }
                    }
                    (out, read, bytes)
                })
            })
            .collect();
        handles.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    for (out, read, bytes) in parts {
        if let Some(conn) = db.as_mut()
            && let Err(e) = write_diff_texts(conn, &out)
        {
            log::warn!("content cache: cannot write the diff texts: {e}");
        }
        texts.extend(out.into_iter().map(|(id, text, _)| (id, text)));
        scan.snapshots_read += read;
        scan.bytes_read += bytes;
    }
}

/// Rank the entries that pass the filter by the cosine similarity of their
/// vector to `query`, the embedded query.
pub fn semantic_matches(
    store: &Store,
    index: &EmbedIndex,
    filter: &Filter,
    query: &[f32],
) -> (Vec<SearchMatch>, SearchScan) {
    let mut scored: Vec<(f32, usize)> = Vec::new();
    let candidates = store.filtered(filter);
    let mut scan = SearchScan {
        candidates: candidates.len(),
        ..SearchScan::default()
    };
    for idx in candidates {
        let Some(vec) = index.get(&entry_key(&store.history.entries[idx])) else {
            scan.without_vector += 1;
            continue;
        };
        scored.push((cosine(query, vec), idx));
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));

    let Some(&(best, _)) = scored.first() else {
        return (Vec::new(), scan);
    };
    let matches = scored
        .into_iter()
        .take(SEMANTIC_TOP_K)
        .filter(|(score, _)| *score >= best - SEMANTIC_REL_FLOOR)
        .map(|(score, idx)| SearchMatch {
            id: store.id_at(idx).clone(),
            indices: Vec::new(),
            score: (score.clamp(0.0, 1.0) * SEMANTIC_SCORE_SCALE) as u16,
        })
        .collect();
    (matches, scan)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::HistoryEntry;
    use recap_api::EditSource;
    use chrono::{Local, TimeZone};
    use std::path::PathBuf;

    /// A new cache reads the diff text of a file change from the database,
    /// and does not read the snapshots again.
    #[test]
    fn the_database_keeps_the_diff_text_for_the_next_server() {
        let dir = std::env::temp_dir().join(format!("recap-content-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (base, snapshot) = (dir.join("base"), dir.join("snapshot"));
        std::fs::write(&base, "fn main() {}\n").unwrap();
        std::fs::write(&snapshot, "fn main() { parser(); }\n").unwrap();
        let store = Store::from_entries(vec![HistoryEntry {
            timestamp: Local.timestamp_opt(0, 0).unwrap(),
            file_path: PathBuf::from("/repo/a.rs"),
            snapshot_path: snapshot.clone(),
            base_path: Some(base),
            project_roots: vec![PathBuf::from("/repo")],
            source: EditSource::Cursor,
            kind: EntryKind::FileChange,
            session_id: None,
            session_cwd: None,
        }]);
        let db = dir.join(CONTENT_DB);
        let filter = Filter::default();

        let mut first = ContentCache::with_db_at(&db);
        let (matches, scan) = content_matches(&store, &mut first, &filter, "parser");
        assert_eq!(matches.len(), 1);
        assert_eq!((scan.from_db, scan.snapshots_read), (0, 1));
        drop(first);

        // Without the snapshot, only the database can give the text.
        std::fs::remove_file(&snapshot).unwrap();
        let mut second = ContentCache::with_db_at(&db);
        let (scan, added) = warm_content_cache(&store, &mut second, 10);
        assert_eq!((scan.from_db, scan.snapshots_read, added), (1, 0, 1));
        let (matches, scan) = content_matches(&store, &mut second, &filter, "parser");
        assert_eq!(matches.len(), 1);
        assert_eq!(scan.cached, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
