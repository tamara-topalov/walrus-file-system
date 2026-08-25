use crate::config::Config;
use crate::metadata::{Entry, Metadata};
use crate::notebook;
use crate::walrus;
use anyhow::Result;
use std::collections::HashSet;
use std::time::Duration;

#[derive(Debug, PartialEq, Eq)]
struct DueForRenewal {
    path: String,
    object_id: String,
    end_epoch: u64,
    extend_by_epochs: u64,
}

const fn extended_end_epoch(end_epoch: u64, extend_by_epochs: u64) -> u64 {
    end_epoch + extend_by_epochs
}

fn record_extension(notebook: &mut Metadata, object_id: &str, new_end_epoch: u64) -> bool {
    let mut changed = false;
    for entry in notebook.values_mut() {
        if let Entry::File {
            object_id: Some(id),
            end_epoch,
            ..
        } = entry
            && id == object_id
            && *end_epoch != new_end_epoch
        {
            *end_epoch = new_end_epoch;
            changed = true;
        }
    }
    changed
}

fn blobs_due_for_renewal(
    notebook: &Metadata,
    current_epoch: u64,
    threshold_epochs: u64,
    extend_by_epochs: u64,
) -> Vec<DueForRenewal> {
    let mut seen_object_ids = HashSet::new();
    let mut due = Vec::new();

    for (path, entry) in notebook {
        let Entry::File {
            object_id: Some(object_id),
            end_epoch,
            ..
        } = entry
        else {
            continue;
        };
        if end_epoch.saturating_sub(current_epoch) > threshold_epochs {
            continue;
        }
        if !seen_object_ids.insert(object_id.clone()) {
            continue;
        }
        due.push(DueForRenewal {
            path: path.clone(),
            object_id: object_id.clone(),
            end_epoch: *end_epoch,
            extend_by_epochs,
        });
    }

    due
}

pub async fn check_once(config: &Config) -> Result<()> {
    let current_epoch = walrus::current_epoch(config.network_timeout_secs).await?;

    let mut notebook = notebook::load()?;
    let due = blobs_due_for_renewal(
        &notebook,
        current_epoch,
        config.renewal_threshold_epochs,
        config.reservoir_lease_epochs,
    );

    if due.is_empty() {
        println!("[renewal] nothing due (current epoch {current_epoch})");
    }

    let mut notebook_changed = false;
    for item in due {
        match crate::timing::timed(
            "content_extend",
            0,
            walrus::extend(
                &item.object_id,
                item.extend_by_epochs,
                config.network_timeout_secs,
            ),
        )
        .await
        {
            Ok(()) => {
                let new_end_epoch = extended_end_epoch(item.end_epoch, item.extend_by_epochs);
                notebook_changed |=
                    record_extension(&mut notebook, &item.object_id, new_end_epoch);
                println!(
                    "[renewal] extended '{}' (object {}) by {} epochs, now expiring at {new_end_epoch}",
                    item.path, item.object_id, item.extend_by_epochs
                );
            }
            Err(err) => eprintln!(
                "[renewal] failed to extend '{}' (object {}): {err:#}",
                item.path, item.object_id
            ),
        }
    }

    if notebook_changed {
        notebook::save(&notebook, config).await?;
    }

    renew_notebook_lease(config, current_epoch).await;

    Ok(())
}

async fn renew_notebook_lease(config: &Config, current_epoch: u64) {
    let pointer = match notebook::read_pointer() {
        Ok(Some(pointer)) => pointer,
        Ok(None) => return,
        Err(err) => {
            eprintln!("[renewal] could not read the notebook pointer: {err:#}");
            return;
        }
    };

    if pointer.end_epoch.saturating_sub(current_epoch) > config.renewal_threshold_epochs {
        return;
    }

    let Some(object_id) = pointer.object_id.as_deref() else {
        eprintln!(
            "[renewal] warning: the notebook blob '{}' is not owned by us, so its lease cannot be \
             extended — it will expire at epoch {}. Making any change to the notebook republishes \
             it under a fresh lease.",
            pointer.blob_id, pointer.end_epoch
        );
        return;
    };

    match crate::timing::timed(
        "notebook_extend",
        0,
        walrus::extend(
            object_id,
            config.reservoir_lease_epochs,
            config.network_timeout_secs,
        ),
    )
    .await
    {
        Ok(()) => {
            let new_end_epoch =
                extended_end_epoch(pointer.end_epoch, config.reservoir_lease_epochs);
            if let Err(err) = notebook::record_pointer_renewal(new_end_epoch) {
                eprintln!("[renewal] extended the notebook blob but could not record it: {err:#}");
                return;
            }
            println!(
                "[renewal] extended the notebook blob '{}' by {} epochs, now expiring at {new_end_epoch}",
                pointer.blob_id, config.reservoir_lease_epochs
            );
        }
        Err(err) => eprintln!(
            "[renewal] failed to extend the notebook blob '{}': {err:#}",
            pointer.blob_id
        ),
    }
}

pub async fn run(config: &Config) -> Result<()> {
    let mut interval = tokio::time::interval(Duration::from_secs(config.renewal_check_interval_secs));
    loop {
        interval.tick().await;
        if let Err(err) = check_once(config).await {
            eprintln!("[renewal] check failed: {err:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DueForRenewal, Entry, Metadata, blobs_due_for_renewal, extended_end_epoch,
        record_extension,
    };

    fn end_epoch_of(notebook: &Metadata, path: &str) -> u64 {
        match &notebook[path] {
            Entry::File { end_epoch, .. } => *end_epoch,
            Entry::Dir => panic!("{path} is a directory"),
        }
    }

    #[test]
    fn an_extension_pushes_the_expiry_out_from_where_it_was() {
        assert_eq!(extended_end_epoch(470, 5), 475);
    }

    #[test]
    fn recording_an_extension_stops_the_blob_looking_due_again() {
        let mut notebook = Metadata::new();
        notebook.insert("/near.txt".to_string(), file_entry("b1", Some("obj1"), 10));

        let due = blobs_due_for_renewal(&notebook, 9, 1, 5);
        assert_eq!(due.len(), 1, "should be due before renewal");

        let item = &due[0];
        let new_end = extended_end_epoch(item.end_epoch, item.extend_by_epochs);
        assert!(record_extension(&mut notebook, &item.object_id, new_end));

        assert_eq!(end_epoch_of(&notebook, "/near.txt"), 15);
        assert!(
            blobs_due_for_renewal(&notebook, 9, 1, 5).is_empty(),
            "must not be due again immediately after being renewed"
        );
    }

    #[test]
    fn recording_an_extension_updates_every_path_aliasing_the_object() {
        let mut notebook = Metadata::new();
        notebook.insert("/a.txt".to_string(), file_entry("b1", Some("obj1"), 10));
        notebook.insert("/copy.txt".to_string(), file_entry("b1", Some("obj1"), 10));

        assert!(record_extension(&mut notebook, "obj1", 15));

        assert_eq!(end_epoch_of(&notebook, "/a.txt"), 15);
        assert_eq!(end_epoch_of(&notebook, "/copy.txt"), 15);
    }

    #[test]
    fn recording_a_no_op_extension_reports_no_change() {
        let mut notebook = Metadata::new();
        notebook.insert("/a.txt".to_string(), file_entry("b1", Some("obj1"), 15));

        assert!(!record_extension(&mut notebook, "obj1", 15));
        assert!(!record_extension(&mut notebook, "unrelated-object", 99));
    }

    #[test]
    fn recording_an_extension_leaves_unrelated_entries_alone() {
        let mut notebook = Metadata::new();
        notebook.insert("/a.txt".to_string(), file_entry("b1", Some("obj1"), 10));
        notebook.insert("/b.txt".to_string(), file_entry("b2", Some("obj2"), 10));
        notebook.insert("/dir".to_string(), Entry::Dir);

        assert!(record_extension(&mut notebook, "obj1", 15));

        assert_eq!(end_epoch_of(&notebook, "/a.txt"), 15);
        assert_eq!(end_epoch_of(&notebook, "/b.txt"), 10);
    }

    fn file_entry(blob_id: &str, object_id: Option<&str>, end_epoch: u64) -> Entry {
        Entry::File {
            blob_id: blob_id.to_string(),
            object_id: object_id.map(str::to_string),
            end_epoch,
            content_hash: "irrelevant-for-renewal-tests".to_string(),
        }
    }

    #[test]
    fn flags_blobs_within_threshold_and_skips_ones_far_from_expiry() {
        let mut notebook = Metadata::new();
        notebook.insert("/near.txt".to_string(), file_entry("b1", Some("obj1"), 10));
        notebook.insert("/far.txt".to_string(), file_entry("b2", Some("obj2"), 1000));

        let due = blobs_due_for_renewal(&notebook, 8, 5, 3);

        assert_eq!(
            due,
            vec![DueForRenewal {
                path: "/near.txt".to_string(),
                object_id: "obj1".to_string(),
                end_epoch: 10,
                extend_by_epochs: 3,
            }]
        );
    }

    #[test]
    fn skips_entries_with_no_owned_object() {
        let mut notebook = Metadata::new();
        notebook.insert("/not-ours.txt".to_string(), file_entry("b1", None, 0));

        assert!(blobs_due_for_renewal(&notebook, 0, 100, 3).is_empty());
    }

    #[test]
    fn skips_directories() {
        let mut notebook = Metadata::new();
        notebook.insert("/dir".to_string(), Entry::Dir);

        assert!(blobs_due_for_renewal(&notebook, 0, 100, 3).is_empty());
    }

    #[test]
    fn dedupes_paths_aliasing_the_same_object() {
        let mut notebook = Metadata::new();
        notebook.insert("/a.txt".to_string(), file_entry("b1", Some("obj1"), 0));
        notebook.insert(
            "/copy-of-a.txt".to_string(),
            file_entry("b1", Some("obj1"), 0),
        );

        assert_eq!(blobs_due_for_renewal(&notebook, 0, 100, 3).len(), 1);
    }

    #[test]
    fn already_expired_blob_is_flagged_not_skipped_or_panicking() {
        let mut notebook = Metadata::new();
        notebook.insert("/expired.txt".to_string(), file_entry("b1", Some("obj1"), 2));

        assert_eq!(blobs_due_for_renewal(&notebook, 10, 5, 3).len(), 1);
    }
}
