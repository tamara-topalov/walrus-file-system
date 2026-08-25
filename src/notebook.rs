//! The notebook as a Walrus blob, with a local pointer and a local cache

use crate::config::Config;
use crate::metadata::{self, Metadata};
use crate::walrus;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::path::{Path, PathBuf};

pub const POINTER_FILENAME: &str = "notebook_pointer.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct NotebookPointer {
    pub blob_id: String,
    pub object_id: Option<String>,
    pub end_epoch: u64,
}

fn pointer_path_in(dir: &Path) -> PathBuf {
    dir.join(POINTER_FILENAME)
}

fn staging_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    path.with_file_name(name)
}

fn stage(path: &Path, bytes: &[u8]) -> Result<PathBuf> {
    let staged = staging_path(path);
    if let Some(dir) = staged.parent() {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("failed to create directory {}", dir.display()))?;
    }
    std::fs::write(&staged, bytes)
        .with_context(|| format!("failed to write {}", staged.display()))?;
    Ok(staged)
}

fn commit(staged: &Path, path: &Path) -> Result<()> {
    std::fs::rename(staged, path)
        .with_context(|| format!("failed to move {} into place", staged.display()))
}

fn write_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let staged = stage(path, bytes)?;
    commit(&staged, path)
}

pub fn read_pointer_in(dir: &Path) -> Result<Option<NotebookPointer>> {
    let path = pointer_path_in(dir);
    if !path.exists() {
        return Ok(None);
    }
    let bytes =
        std::fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_slice(&bytes)
        .map(Some)
        .with_context(|| format!("failed to parse {}", path.display()))
}

pub fn read_pointer() -> Result<Option<NotebookPointer>> {
    read_pointer_in(&metadata::wfs_dir()?)
}

fn write_pointer_in(dir: &Path, pointer: &NotebookPointer) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(pointer).context("failed to serialize notebook pointer")?;
    write_atomically(&pointer_path_in(dir), &bytes)
}

// ── Reading ───────────────────────────────────────────────────────────────

pub fn load() -> Result<Metadata> {
    load_in(&metadata::wfs_dir()?)
}

fn load_in(dir: &Path) -> Result<Metadata> {
    let pointer = read_pointer_in(dir)?;

    match (metadata::load_cache_in(dir)?, pointer) {
        (Some(notebook), _) => Ok(notebook),

        (None, None) => Ok(metadata::empty()),

        (None, Some(pointer)) => bail!(
            "the local notebook cache ({}) is missing, but a notebook is published on Walrus \
             (blob '{}').\nRefusing to continue: treating this as an empty notebook would \
             publish nothing over your real notebook on the next change.\nRun `wfs refresh` to \
             restore the cache from Walrus.",
            metadata::cache_path_in(dir).display(),
            pointer.blob_id
        ),
    }
}

// ── Writing ───────────────────────────────────────────────────────────────

type Superseded = Option<NotebookPointer>;

async fn publish_in<F, Fut>(dir: &Path, notebook: &Metadata, store: F) -> Result<Superseded>
where
    F: FnOnce(Vec<u8>) -> Fut,
    Fut: Future<Output = Result<walrus::StoreOutcome>>,
{
    let bytes = metadata::serialize(notebook)?;
    let cache_path = metadata::cache_path_in(dir);
    let previous = read_pointer_in(dir)?;

    let staged = stage(&cache_path, &bytes)?;

    println!(
        "[notebook] publishing new notebook blob ({} entries, {} bytes)",
        notebook.len(),
        bytes.len()
    );
    let byte_count = bytes.len() as u64;
    let outcome = match crate::timing::timed("notebook_publish", byte_count, store(bytes)).await {
        Ok(outcome) => outcome,
        Err(err) => {
            let _ = std::fs::remove_file(&staged);
            return Err(err).context("failed to publish notebook to walrus");
        }
    };
    println!(
        "[notebook] published blob '{}' (end_epoch {})",
        outcome.blob_id, outcome.end_epoch
    );

    let republished_identical_content =
        previous.as_ref().is_some_and(|p| p.blob_id == outcome.blob_id);
    let (object_id, superseded) = if republished_identical_content {
        println!("[notebook] content is unchanged — same blob, keeping the existing lease");
        let carried_forward = outcome
            .object_id
            .or_else(|| previous.as_ref().and_then(|p| p.object_id.clone()));
        (carried_forward, None)
    } else {
        (outcome.object_id, previous)
    };

    commit(&staged, &cache_path)?;
    write_pointer_in(
        dir,
        &NotebookPointer {
            blob_id: outcome.blob_id,
            object_id,
            end_epoch: outcome.end_epoch,
        },
    )?;
    println!("[notebook] pointer updated");

    Ok(superseded)
}

pub async fn save(notebook: &Metadata, config: &Config) -> Result<()> {
    let dir = metadata::wfs_dir()?;

    let superseded = publish_in(&dir, notebook, |bytes| {
        walrus::store(
            bytes,
            &config.publisher_url,
            &config.aggregator_url,
            config.reservoir_lease_epochs,
            config.network_timeout_secs,
        )
    })
    .await?;

    if let Some(previous) = superseded {
        delete_superseded(&previous, config).await;
    }
    Ok(())
}

async fn delete_superseded(previous: &NotebookPointer, config: &Config) {
    if previous.object_id.is_none() {
        println!(
            "[notebook] previous blob '{}' isn't owned by us — nothing to delete",
            previous.blob_id
        );
        return;
    }

    match walrus::delete(&previous.blob_id, config.network_timeout_secs).await {
        Ok(()) => println!(
            "[notebook] deleted superseded blob '{}'",
            previous.blob_id
        ),
        Err(err) => eprintln!(
            "[notebook] warning: could not delete superseded blob '{}' (it will keep costing WAL until cleaned up): {err:#}",
            previous.blob_id
        ),
    }
}

pub fn record_pointer_renewal(new_end_epoch: u64) -> Result<()> {
    let dir = metadata::wfs_dir()?;
    let Some(mut pointer) = read_pointer_in(&dir)? else {
        return Ok(());
    };
    pointer.end_epoch = new_end_epoch;
    write_pointer_in(&dir, &pointer)
}

// ── Refresh ───────────────────────────────────────────────────────────────

pub async fn refresh(config: &Config) -> Result<()> {
    let dir = metadata::wfs_dir()?;
    let Some(pointer) = read_pointer_in(&dir)? else {
        bail!(
            "no notebook has been published yet, so there is nothing to refresh from \
             (it is published on the first change you make)"
        );
    };

    println!("[refresh] fetching notebook blob '{}'", pointer.blob_id);
    let bytes = crate::timing::timed_sized(
        "notebook_fetch",
        walrus::fetch(
            &pointer.blob_id,
            &config.publisher_url,
            &config.aggregator_url,
            config.network_timeout_secs,
        ),
        |bytes: &Vec<u8>| bytes.len() as u64,
    )
    .await?;

    let notebook = metadata::deserialize(&bytes)
        .with_context(|| format!("blob '{}' is not a valid notebook", pointer.blob_id))?;

    write_atomically(&metadata::cache_path_in(&dir), &bytes)?;
    println!(
        "[refresh] local cache rebuilt from blob '{}' ({} entries)",
        pointer.blob_id,
        notebook.len()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        NotebookPointer, load_in, publish_in, read_pointer_in, staging_path, write_pointer_in,
    };
    use crate::metadata::{self, Entry, Metadata};
    use crate::walrus::StoreOutcome;
    use std::path::{Path, PathBuf};

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("wfs_test_notebook_{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn notebook_with(path: &str) -> Metadata {
        let mut notebook = metadata::empty();
        notebook.insert(path.to_string(), Entry::Dir);
        notebook
    }

    fn outcome(blob_id: &str, object_id: Option<&str>) -> StoreOutcome {
        StoreOutcome {
            blob_id: blob_id.to_string(),
            object_id: object_id.map(str::to_string),
            end_epoch: 500,
            newly_created: true,
        }
    }

    fn write_cache(dir: &Path, notebook: &Metadata) {
        std::fs::write(
            metadata::cache_path_in(dir),
            metadata::serialize(notebook).unwrap(),
        )
        .unwrap();
    }

    // ── serialization ────────────────────────────────────────────────────

    #[test]
    fn serialization_is_deterministic_regardless_of_map_order() {
        let mut one = metadata::empty();
        for path in ["/a", "/b", "/c", "/d", "/e"] {
            one.insert(path.to_string(), Entry::Dir);
        }
        let mut two = metadata::empty();
        for path in ["/e", "/d", "/c", "/b", "/a"] {
            two.insert(path.to_string(), Entry::Dir);
        }

        assert_eq!(
            metadata::serialize(&one).unwrap(),
            metadata::serialize(&two).unwrap()
        );
    }

    #[test]
    fn notebook_survives_a_serialize_deserialize_round_trip() {
        let mut notebook = metadata::empty();
        notebook.insert(
            "/report.txt".to_string(),
            Entry::File {
                blob_id: "blob-1".to_string(),
                object_id: Some("0xobj".to_string()),
                end_epoch: 470,
                content_hash: "abc123".to_string(),
            },
        );

        let bytes = metadata::serialize(&notebook).unwrap();
        assert_eq!(metadata::deserialize(&bytes).unwrap(), notebook);
    }

    // ── pointer file ─────────────────────────────────────────────────────

    #[test]
    fn pointer_round_trips_through_its_file() {
        let dir = test_dir("pointer_round_trip");
        let pointer = NotebookPointer {
            blob_id: "blob-1".to_string(),
            object_id: Some("0xobj".to_string()),
            end_epoch: 479,
        };

        write_pointer_in(&dir, &pointer).unwrap();

        assert_eq!(read_pointer_in(&dir).unwrap(), Some(pointer));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unowned_pointer_round_trips_with_a_null_object_id() {
        let dir = test_dir("pointer_unowned");
        let pointer = NotebookPointer {
            blob_id: "blob-1".to_string(),
            object_id: None,
            end_epoch: 479,
        };

        write_pointer_in(&dir, &pointer).unwrap();

        assert_eq!(read_pointer_in(&dir).unwrap(), Some(pointer));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn absent_pointer_reads_as_none_not_an_error() {
        let dir = test_dir("pointer_absent");
        assert_eq!(read_pointer_in(&dir).unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn staging_path_keeps_the_full_filename() {
        assert_eq!(
            staging_path(Path::new("/x/metadata.json")),
            PathBuf::from("/x/metadata.json.tmp")
        );
    }

    // ── load ─────────────────────────────────────────────────────────────

    #[test]
    fn load_on_a_first_ever_run_returns_just_the_root() {
        let dir = test_dir("load_first_run");

        let notebook = load_in(&dir).unwrap();

        assert_eq!(notebook, metadata::empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_returns_the_cache_without_consulting_walrus() {
        let dir = test_dir("load_from_cache");
        let expected = notebook_with("/docs");
        write_cache(&dir, &expected);
        write_pointer_in(
            &dir,
            &NotebookPointer {
                blob_id: "blob-1".to_string(),
                object_id: Some("0xobj".to_string()),
                end_epoch: 479,
            },
        )
        .unwrap();

        assert_eq!(load_in(&dir).unwrap(), expected);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_refuses_to_invent_an_empty_notebook_when_the_cache_is_missing() {
        let dir = test_dir("load_cache_missing");
        write_pointer_in(
            &dir,
            &NotebookPointer {
                blob_id: "blob-live".to_string(),
                object_id: Some("0xobj".to_string()),
                end_epoch: 479,
            },
        )
        .unwrap();

        let err = load_in(&dir).unwrap_err().to_string();

        assert!(err.contains("blob-live"), "got: {err}");
        assert!(err.contains("wfs refresh"), "got: {err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    // ── publish: the failure ordering ────────────────────────────────────

    #[tokio::test]
    async fn failed_publish_leaves_cache_and_pointer_exactly_as_they_were() {
        let dir = test_dir("publish_failure");
        let original = notebook_with("/docs");
        write_cache(&dir, &original);
        let original_pointer = NotebookPointer {
            blob_id: "blob-old".to_string(),
            object_id: Some("0xold".to_string()),
            end_epoch: 479,
        };
        write_pointer_in(&dir, &original_pointer).unwrap();
        let cache_before = std::fs::read(metadata::cache_path_in(&dir)).unwrap();

        let result = publish_in(&dir, &notebook_with("/new"), |_| async {
            anyhow::bail!("walrus store timed out")
        })
        .await;

        assert!(result.is_err());
        assert_eq!(
            std::fs::read(metadata::cache_path_in(&dir)).unwrap(),
            cache_before,
            "a failed publish must not have modified the cache"
        );
        assert_eq!(read_pointer_in(&dir).unwrap(), Some(original_pointer));
        assert!(
            !staging_path(&metadata::cache_path_in(&dir)).exists(),
            "staging file was left behind after a failed publish"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn successful_publish_updates_cache_and_pointer_and_reports_what_it_superseded() {
        let dir = test_dir("publish_success");
        let original = notebook_with("/docs");
        write_cache(&dir, &original);
        let old_pointer = NotebookPointer {
            blob_id: "blob-old".to_string(),
            object_id: Some("0xold".to_string()),
            end_epoch: 479,
        };
        write_pointer_in(&dir, &old_pointer).unwrap();

        let updated = notebook_with("/new");
        let superseded = publish_in(&dir, &updated, |_| async {
            Ok(outcome("blob-new", Some("0xnew")))
        })
        .await
        .unwrap();

        assert_eq!(superseded, Some(old_pointer));
        assert_eq!(load_in(&dir).unwrap(), updated);
        assert_eq!(
            read_pointer_in(&dir).unwrap(),
            Some(NotebookPointer {
                blob_id: "blob-new".to_string(),
                object_id: Some("0xnew".to_string()),
                end_epoch: 500,
            })
        );
        assert!(!staging_path(&metadata::cache_path_in(&dir)).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn bootstrap_publishes_the_existing_cache_and_supersedes_nothing() {
        let dir = test_dir("publish_bootstrap");
        let existing = notebook_with("/docs");
        write_cache(&dir, &existing);

        let mut grown = existing.clone();
        grown.insert("/docs/new".to_string(), Entry::Dir);
        let superseded = publish_in(&dir, &grown, |bytes| async move {
            assert_eq!(metadata::deserialize(&bytes).unwrap(), grown_expected());
            Ok(outcome("blob-first", Some("0xfirst")))
        })
        .await
        .unwrap();

        assert_eq!(superseded, None, "nothing existed to supersede");
        assert_eq!(
            read_pointer_in(&dir).unwrap().unwrap().blob_id,
            "blob-first"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn grown_expected() -> Metadata {
        let mut notebook = notebook_with("/docs");
        notebook.insert("/docs/new".to_string(), Entry::Dir);
        notebook
    }

    #[tokio::test]
    async fn republishing_identical_content_supersedes_nothing() {
        let dir = test_dir("publish_identical");
        let notebook = notebook_with("/docs");
        write_cache(&dir, &notebook);
        write_pointer_in(
            &dir,
            &NotebookPointer {
                blob_id: "blob-same".to_string(),
                object_id: Some("0xobj".to_string()),
                end_epoch: 479,
            },
        )
        .unwrap();

        let superseded = publish_in(&dir, &notebook, |_| async {
            Ok(StoreOutcome {
                blob_id: "blob-same".to_string(),
                object_id: None,
                end_epoch: 500,
                newly_created: false,
            })
        })
        .await
        .unwrap();

        assert_eq!(
            superseded, None,
            "must not report the blob we still point at as deletable"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn republishing_identical_content_keeps_the_object_id_we_already_own() {
        let dir = test_dir("publish_identical_object_id");
        let notebook = notebook_with("/docs");
        write_cache(&dir, &notebook);
        write_pointer_in(
            &dir,
            &NotebookPointer {
                blob_id: "blob-same".to_string(),
                object_id: Some("0xkeepme".to_string()),
                end_epoch: 479,
            },
        )
        .unwrap();

        publish_in(&dir, &notebook, |_| async {
            Ok(StoreOutcome {
                blob_id: "blob-same".to_string(),
                object_id: None,
                end_epoch: 500,
                newly_created: false,
            })
        })
        .await
        .unwrap();

        assert_eq!(
            read_pointer_in(&dir).unwrap().unwrap().object_id,
            Some("0xkeepme".to_string()),
            "the object we own must survive a dedup response"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_batch_that_updated_the_cache_first_still_publishes() {
        let dir = test_dir("publish_after_cache_write");
        let landed = notebook_with("/synced/report.txt");
        write_cache(&dir, &landed);
        write_pointer_in(
            &dir,
            &NotebookPointer {
                blob_id: "blob-stale".to_string(),
                object_id: Some("0xold".to_string()),
                end_epoch: 479,
            },
        )
        .unwrap();

        let superseded = publish_in(&dir, &landed, |_| async {
            Ok(outcome("blob-fresh", Some("0xnew")))
        })
        .await
        .unwrap();

        assert_eq!(superseded.unwrap().blob_id, "blob-stale");
        assert_eq!(
            read_pointer_in(&dir).unwrap().unwrap().blob_id,
            "blob-fresh"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn publish_reports_an_unowned_superseded_pointer_so_delete_can_be_skipped() {
        let dir = test_dir("publish_unowned_previous");
        write_cache(&dir, &notebook_with("/docs"));
        let unowned = NotebookPointer {
            blob_id: "blob-old".to_string(),
            object_id: None,
            end_epoch: 479,
        };
        write_pointer_in(&dir, &unowned).unwrap();

        let superseded = publish_in(&dir, &notebook_with("/new"), |_| async {
            Ok(outcome("blob-new", Some("0xnew")))
        })
        .await
        .unwrap();

        assert_eq!(superseded.unwrap().object_id, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn publish_records_a_dedup_result_that_we_do_not_own() {
        let dir = test_dir("publish_dedup");
        write_cache(&dir, &notebook_with("/docs"));

        publish_in(&dir, &notebook_with("/new"), |_| async {
            Ok(StoreOutcome {
                blob_id: "blob-dedup".to_string(),
                object_id: None,
                end_epoch: 500,
                newly_created: false,
            })
        })
        .await
        .unwrap();

        assert_eq!(read_pointer_in(&dir).unwrap().unwrap().object_id, None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
