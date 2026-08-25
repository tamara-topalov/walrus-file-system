use crate::config::Config;
use crate::metadata::{self, Entry, Metadata};
use crate::walrus;
use anyhow::{Context, Result};
use notify::{RecursiveMode, Watcher};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

// ── Content identity ──────────────────────────────────────────────────────

pub fn content_hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reconciliation {
    AlreadyKnown { existing_path: String },
    New { content_hash: String },
}

pub fn reconcile(notebook: &Metadata, bytes: &[u8]) -> Reconciliation {
    let hash = content_hash(bytes);
    metadata::find_path_by_content_hash(notebook, &hash).map_or(
        Reconciliation::New { content_hash: hash },
        |existing_path| Reconciliation::AlreadyKnown { existing_path },
    )
}

// ── Batching ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct PendingUpload {
    pub dropbox_path: PathBuf,
    pub content_hash: String,
    pub bytes: Vec<u8>,
    pub landing_path: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Offer {
    Queued,
    AlreadyQueued,
    LandingOccupied { path: String },
}

#[derive(Debug, Default)]
pub struct Batch {
    pending: HashMap<String, PendingUpload>,
    total_bytes: u64,
    opened_at: Option<Instant>,
}

impl Batch {
    pub fn offer(
        &mut self,
        notebook: &Metadata,
        dropbox_path: PathBuf,
        filename: &str,
        default_sync_path: &str,
        content_hash: String,
        bytes: Vec<u8>,
    ) -> Offer {
        if self.pending.contains_key(&content_hash) {
            return Offer::AlreadyQueued;
        }

        let landing_path = metadata::join_child(default_sync_path, filename);
        let occupied = metadata::exists(notebook, &landing_path)
            || self.pending.values().any(|p| p.landing_path == landing_path);
        if occupied {
            return Offer::LandingOccupied { path: landing_path };
        }

        self.total_bytes += bytes.len() as u64;
        if self.opened_at.is_none() {
            self.opened_at = Some(Instant::now());
        }
        self.pending.insert(
            content_hash.clone(),
            PendingUpload {
                dropbox_path,
                content_hash,
                bytes,
                landing_path,
            },
        );
        Offer::Queued
    }

    pub fn should_flush(&self, now: Instant, batch_size_bytes: u64, batch_time_secs: u64) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        if self.total_bytes >= batch_size_bytes {
            return true;
        }
        self.opened_at
            .is_some_and(|opened_at| now.duration_since(opened_at) >= Duration::from_secs(batch_time_secs))
    }

    pub fn take(&mut self) -> Vec<PendingUpload> {
        self.opened_at = None;
        self.total_bytes = 0;
        self.pending.drain().map(|(_, upload)| upload).collect()
    }
}

// ── The live watcher ─────────────────────────────────────────────────────

const IGNORED_FILENAMES: &[&str] = &[".DS_Store", "Thumbs.db", "desktop.ini"];

fn is_ignored_filename(name: &str) -> bool {
    IGNORED_FILENAMES.contains(&name)
}

const SETTLE_DURATION: Duration = Duration::from_millis(500);
const POLL_INTERVAL: Duration = Duration::from_millis(200);

fn ensure_dir_exists(notebook: &mut Metadata, dir_path: &str) {
    let normalized = metadata::normalize(dir_path);
    if normalized == "/" || metadata::exists(notebook, &normalized) {
        return;
    }
    if let Some(parent) = metadata::parent_of(&normalized) {
        ensure_dir_exists(notebook, &parent);
    }
    metadata::add_entry(notebook, &normalized, Entry::Dir);
}

fn list_files_recursive(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let entries = std::fs::read_dir(&current)
            .with_context(|| format!("failed to read directory {}", current.display()))?;
        for entry in entries {
            let entry = entry
                .with_context(|| format!("failed to read an entry in {}", current.display()))?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.is_file() {
                files.push(path);
            }
        }
    }
    Ok(files)
}

pub fn remove_dropbox_files_with_content_hash(dropbox_path: &Path, target_hash: &str) {
    let files = match list_files_recursive(dropbox_path) {
        Ok(files) => files,
        Err(err) => {
            eprintln!(
                "[rm] failed to scan '{}' for matching dropbox files: {err:#}",
                dropbox_path.display()
            );
            return;
        }
    };

    for path in files {
        let Ok(bytes) = std::fs::read(&path) else {
            continue; 
        };
        if content_hash(&bytes) != target_hash {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => println!(
                "[rm] removed '{}' from the dropbox folder (matches deleted content)",
                path.display()
            ),
            Err(err) => eprintln!(
                "[rm] warning: failed to remove '{}' from the dropbox folder: {err:#}",
                path.display()
            ),
        }
    }
}

fn hash_is_stable(previous: Option<&str>, current: &str) -> bool {
    previous == Some(current)
}

fn handle_settled_file(
    path: &Path,
    config: &Config,
    batch: &mut Batch,
    hash_history: &mut HashMap<PathBuf, String>,
) -> Result<()> {
    let Some(filename) = path.file_name().and_then(|n| n.to_str()) else {
        return Ok(()); 
    };
    if is_ignored_filename(filename) {
        println!("[watcher] ignoring '{filename}' (OS junk)");
        return Ok(());
    }

    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            println!(
                "[watcher] '{}' vanished before it could be read ({err}), skipping",
                path.display()
            );
            hash_history.remove(path);
            return Ok(());
        }
    };

    let current_hash = content_hash(&bytes);
    let previous_hash = hash_history.insert(path.to_path_buf(), current_hash.clone());

    if !hash_is_stable(previous_hash.as_deref(), &current_hash) {
        println!(
            "[watcher] '{}' hash changed since last check — still being written, will recheck next pass",
            path.display()
        );
        return Ok(());
    }

    println!(
        "[watcher] '{}' hash-stable across two checks ({} bytes), reconciling",
        path.display(),
        bytes.len()
    );

    let notebook = crate::notebook::load()?;
    match reconcile(&notebook, &bytes) {
        Reconciliation::AlreadyKnown { existing_path } => {
            println!(
                "[watcher] '{}' matches content already at '{existing_path}' — no upload needed",
                path.display()
            );
        }
        Reconciliation::New { content_hash } => {
            match batch.offer(
                &notebook,
                path.to_path_buf(),
                filename,
                &config.default_sync_path,
                content_hash,
                bytes,
            ) {
                Offer::Queued => {
                    println!(
                        "[watcher] '{}' is new content, added to the pending batch",
                        path.display()
                    );
                }
                Offer::AlreadyQueued => {
                    println!(
                        "[watcher] '{}' is already queued in the current batch",
                        path.display()
                    );
                }
                Offer::LandingOccupied { path: landing_path } => {
                    println!(
                        "[watcher] ACTION REQUIRED: '{}' would land at '{landing_path}', but that path already holds different content — `wfs mv` it out of the way to free the spot. Retrying every rescan until then.",
                        path.display()
                    );
                }
            }
        }
    }
    Ok(())
}

async fn flush(batch: &mut Batch, config: &Config) -> Result<()> {
    let pending = batch.take();
    if pending.is_empty() {
        return Ok(());
    }

    let total_bytes: u64 = pending.iter().map(|p| p.bytes.len() as u64).sum();
    println!(
        "[watcher] batch flush triggered — {} file(s), {total_bytes} total bytes",
        pending.len()
    );

    crate::timing::timed("batch_flush", total_bytes, store_pending(pending, config)).await
}

async fn store_pending(pending: Vec<PendingUpload>, config: &Config) -> Result<()> {
    let mut landed_anything = false;

    for upload in pending {
        let PendingUpload {
            dropbox_path,
            content_hash,
            bytes,
            landing_path,
        } = upload;

        println!("[watcher] storing '{}' -> '{landing_path}'", dropbox_path.display());
        let byte_count = bytes.len() as u64;
        let outcome = crate::timing::timed(
            "content_store",
            byte_count,
            walrus::store(
                bytes,
                &config.publisher_url,
                &config.aggregator_url,
                config.reservoir_lease_epochs,
                config.network_timeout_secs,
            ),
        )
        .await
        .with_context(|| format!("failed to store '{}'", dropbox_path.display()))?;
        println!(
            "[watcher] stored '{}' as blob '{}' (end_epoch {})",
            dropbox_path.display(),
            outcome.blob_id,
            outcome.end_epoch
        );

        let mut notebook = crate::notebook::load()?;
        ensure_dir_exists(&mut notebook, &config.default_sync_path);
        let final_path = if metadata::exists(&notebook, &landing_path) {
            let disambiguated = format!("{landing_path}-{}", &content_hash[..8]);
            eprintln!(
                "[watcher] '{landing_path}' was claimed by something else while this upload was in flight; landing at '{disambiguated}' instead so the blob isn't orphaned"
            );
            disambiguated
        } else {
            landing_path
        };

        metadata::add_entry(
            &mut notebook,
            &final_path,
            Entry::File {
                blob_id: outcome.blob_id,
                object_id: outcome.object_id,
                end_epoch: outcome.end_epoch,
                content_hash,
            },
        );
        metadata::save_cache(&notebook)?;
        landed_anything = true;
        println!("[watcher] notebook updated locally: '{final_path}'");
    }

    if landed_anything {
        crate::notebook::save(&crate::notebook::load()?, config).await?;
    }

    Ok(())
}

pub async fn run(config: &Config) -> Result<()> {
    std::fs::create_dir_all(&config.dropbox_path).with_context(|| {
        format!(
            "failed to create dropbox folder {}",
            config.dropbox_path.display()
        )
    })?;

    let (tx, mut rx) = mpsc::unbounded_channel::<PathBuf>();
    let mut fs_watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(event) = res else { return };
        if !matches!(
            event.kind,
            notify::EventKind::Create(_) | notify::EventKind::Modify(_)
        ) {
            return;
        }
        for path in event.paths {
            if path.is_file() {
                let _ = tx.send(path);
            }
        }
    })
    .context("failed to create filesystem watcher")?;
    fs_watcher
        .watch(&config.dropbox_path, RecursiveMode::Recursive)
        .with_context(|| format!("failed to watch {}", config.dropbox_path.display()))?;

    println!(
        "[watcher] watching '{}' — batch flushes at {} bytes or {}s, whichever first; new content lands under '{}'",
        config.dropbox_path.display(),
        config.batch_size_bytes,
        config.batch_time_secs,
        config.default_sync_path
    );
    println!(
        "[watcher] real Walrus stores happen on every batch flush from this point on — Ctrl-C to stop"
    );

    let mut touched: HashMap<PathBuf, Instant> = HashMap::new();
    let mut batch = Batch::default();
    let mut hash_history: HashMap<PathBuf, String> = HashMap::new();
    let mut settle_poll = tokio::time::interval(POLL_INTERVAL);
    let mut rescan_tick = tokio::time::interval(Duration::from_secs(config.batch_time_secs.max(1)));

    loop {
        tokio::select! {
            Some(path) = rx.recv() => {
                touched.insert(path, Instant::now());
            }
            _ = settle_poll.tick() => {
                let settled: Vec<PathBuf> = touched
                    .iter()
                    .filter(|(_, seen)| seen.elapsed() >= SETTLE_DURATION)
                    .map(|(path, _)| path.clone())
                    .collect();
                for path in settled {
                    touched.remove(&path);
                    if let Err(err) = handle_settled_file(&path, config, &mut batch, &mut hash_history) {
                        eprintln!("[watcher] failed to process '{}': {err:#}", path.display());
                    }
                }
                if batch.should_flush(Instant::now(), config.batch_size_bytes, config.batch_time_secs)
                    && let Err(err) = flush(&mut batch, config).await
                {
                    eprintln!("[watcher] batch flush failed: {err:#}");
                }
            }
            _ = rescan_tick.tick() => {
                match list_files_recursive(&config.dropbox_path) {
                    Ok(files) => {
                        for path in files {
                            touched.entry(path).or_insert_with(Instant::now);
                        }
                    }
                    Err(err) => eprintln!(
                        "[watcher] rescan of '{}' failed: {err:#}",
                        config.dropbox_path.display()
                    ),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Batch, Offer, Reconciliation, content_hash, ensure_dir_exists, hash_is_stable,
        is_ignored_filename, reconcile,
    };
    use crate::metadata::{self, Entry, Metadata};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    fn file_entry(blob_id: &str, content_hash: &str) -> Entry {
        Entry::File {
            blob_id: blob_id.to_string(),
            object_id: Some("obj".to_string()),
            end_epoch: 100,
            content_hash: content_hash.to_string(),
        }
    }

    #[test]
    fn content_hash_is_deterministic_and_content_sensitive() {
        assert_eq!(content_hash(b"hello"), content_hash(b"hello"));
        assert_ne!(content_hash(b"hello"), content_hash(b"world"));
    }

    #[test]
    fn reconcile_recognizes_already_known_content() {
        let mut notebook = Metadata::new();
        let hash = content_hash(b"hello");
        notebook.insert(
            "/synced/existing.txt".to_string(),
            file_entry("blob1", &hash),
        );

        assert_eq!(
            reconcile(&notebook, b"hello"),
            Reconciliation::AlreadyKnown {
                existing_path: "/synced/existing.txt".to_string()
            }
        );
    }

    #[test]
    fn reconcile_flags_new_content() {
        let notebook = Metadata::new();
        assert_eq!(
            reconcile(&notebook, b"never seen before"),
            Reconciliation::New {
                content_hash: content_hash(b"never seen before")
            }
        );
    }

    #[test]
    fn offer_queues_new_content() {
        let notebook = Metadata::new();
        let mut batch = Batch::default();

        let offer = batch.offer(
            &notebook,
            PathBuf::from("/dropbox/report.pdf"),
            "report.pdf",
            "/synced",
            content_hash(b"report bytes"),
            b"report bytes".to_vec(),
        );

        assert_eq!(offer, Offer::Queued);
    }

    #[test]
    fn offer_dedupes_the_same_content_offered_twice() {
        let notebook = Metadata::new();
        let mut batch = Batch::default();
        let hash = content_hash(b"report bytes");

        batch.offer(
            &notebook,
            PathBuf::from("/dropbox/report.pdf"),
            "report.pdf",
            "/synced",
            hash.clone(),
            b"report bytes".to_vec(),
        );
        let second = batch.offer(
            &notebook,
            PathBuf::from("/dropbox/report.pdf"),
            "report.pdf",
            "/synced",
            hash,
            b"report bytes".to_vec(),
        );

        assert_eq!(second, Offer::AlreadyQueued);
    }

    #[test]
    fn offer_rejects_landing_collision_with_existing_notebook_content() {
        let mut notebook = Metadata::new();
        notebook.insert(
            "/synced/report.pdf".to_string(),
            file_entry("blob1", &content_hash(b"old content")),
        );
        let mut batch = Batch::default();

        let offer = batch.offer(
            &notebook,
            PathBuf::from("/dropbox/report.pdf"),
            "report.pdf",
            "/synced",
            content_hash(b"different new content"),
            b"different new content".to_vec(),
        );

        assert_eq!(
            offer,
            Offer::LandingOccupied {
                path: "/synced/report.pdf".to_string()
            }
        );
    }

    #[test]
    fn offer_rejects_landing_collision_with_another_pending_upload() {
        let notebook = Metadata::new();
        let mut batch = Batch::default();
        batch.offer(
            &notebook,
            PathBuf::from("/dropbox/a/report.pdf"),
            "report.pdf",
            "/synced",
            content_hash(b"first"),
            b"first".to_vec(),
        );

        let offer = batch.offer(
            &notebook,
            PathBuf::from("/dropbox/b/report.pdf"),
            "report.pdf",
            "/synced",
            content_hash(b"second"),
            b"second".to_vec(),
        );

        assert_eq!(
            offer,
            Offer::LandingOccupied {
                path: "/synced/report.pdf".to_string()
            }
        );
    }

    #[test]
    fn should_flush_on_size_threshold() {
        let notebook = Metadata::new();
        let mut batch = Batch::default();
        batch.offer(
            &notebook,
            PathBuf::from("/dropbox/big.bin"),
            "big.bin",
            "/synced",
            content_hash(b"x"),
            vec![0u8; 2048],
        );

        assert!(batch.should_flush(Instant::now(), 1024, 999_999));
    }

    #[test]
    fn should_not_flush_below_size_threshold_before_time_elapses() {
        let notebook = Metadata::new();
        let mut batch = Batch::default();
        batch.offer(
            &notebook,
            PathBuf::from("/dropbox/small.txt"),
            "small.txt",
            "/synced",
            content_hash(b"x"),
            b"x".to_vec(),
        );

        assert!(!batch.should_flush(Instant::now(), 999_999_999, 999_999));
    }

    #[test]
    fn should_flush_on_time_threshold() {
        let notebook = Metadata::new();
        let mut batch = Batch::default();
        batch.offer(
            &notebook,
            PathBuf::from("/dropbox/small.txt"),
            "small.txt",
            "/synced",
            content_hash(b"x"),
            b"x".to_vec(),
        );

        let later = Instant::now() + Duration::from_secs(61);
        assert!(batch.should_flush(later, 999_999_999, 60));
    }

    #[test]
    fn should_not_flush_an_empty_batch() {
        let batch = Batch::default();
        assert!(!batch.should_flush(Instant::now() + Duration::from_secs(999), 1, 1));
    }

    #[test]
    fn take_empties_the_batch_and_resets_state() {
        let notebook = Metadata::new();
        let mut batch = Batch::default();
        batch.offer(
            &notebook,
            PathBuf::from("/dropbox/a.txt"),
            "a.txt",
            "/synced",
            content_hash(b"a"),
            b"a".to_vec(),
        );

        let taken = batch.take();

        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].landing_path, "/synced/a.txt");
        assert!(!batch.should_flush(Instant::now() + Duration::from_secs(999), 1, 1));
    }

    #[test]
    fn ignores_known_os_junk_filenames() {
        assert!(is_ignored_filename(".DS_Store"));
        assert!(is_ignored_filename("Thumbs.db"));
        assert!(!is_ignored_filename("report.pdf"));
    }

    #[test]
    fn hash_is_stable_true_when_current_matches_previous() {
        let hash = content_hash(b"steady content");
        assert!(hash_is_stable(Some(hash.as_str()), &hash));
    }

    #[test]
    fn hash_is_stable_false_when_hash_changed() {
        let before = content_hash(b"partial write...");
        let after = content_hash(b"partial write...more bytes arrived");
        assert!(!hash_is_stable(Some(before.as_str()), &after));
    }

    #[test]
    fn hash_is_stable_false_on_first_ever_check() {
        let current = content_hash(b"brand new file");
        assert!(!hash_is_stable(None, &current));
    }

    #[test]
    fn ensure_dir_exists_creates_missing_ancestor_chain() {
        let mut notebook = Metadata::new();
        notebook.insert("/".to_string(), Entry::Dir);

        ensure_dir_exists(&mut notebook, "/a/b/c");

        assert_eq!(metadata::get_entry(&notebook, "/a"), Some(&Entry::Dir));
        assert_eq!(metadata::get_entry(&notebook, "/a/b"), Some(&Entry::Dir));
        assert_eq!(metadata::get_entry(&notebook, "/a/b/c"), Some(&Entry::Dir));
    }

    #[test]
    fn ensure_dir_exists_is_a_no_op_when_already_present() {
        let mut notebook = Metadata::new();
        notebook.insert("/".to_string(), Entry::Dir);
        notebook.insert("/synced".to_string(), Entry::Dir);

        ensure_dir_exists(&mut notebook, "/synced");

        assert_eq!(notebook.len(), 2);
    }

    #[test]
    fn ensure_dir_exists_handles_root() {
        let mut notebook = Metadata::new();
        notebook.insert("/".to_string(), Entry::Dir);

        ensure_dir_exists(&mut notebook, "/");

        assert_eq!(notebook.len(), 1);
    }

    #[test]
    fn removes_only_dropbox_files_matching_the_target_hash() {
        let dir = std::env::temp_dir().join("wfs_test_removes_only_matching_dropbox_files");
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("match.txt"), b"target content").unwrap();
        std::fs::write(dir.join("sub").join("also-match.txt"), b"target content").unwrap();
        std::fs::write(dir.join("different.txt"), b"different content").unwrap();

        super::remove_dropbox_files_with_content_hash(&dir, &content_hash(b"target content"));

        assert!(!dir.join("match.txt").exists());
        assert!(!dir.join("sub").join("also-match.txt").exists());
        assert!(dir.join("different.txt").exists());

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
