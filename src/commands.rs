use crate::{config, metadata, notebook, walrus, watcher};
use anyhow::{Context, Result, bail};
use metadata::Entry;


fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn validate_path(path: &str) -> Result<()> {
    if path.is_empty() {
        bail!("path cannot be empty");
    }
    if !path.starts_with('/') {
        bail!("'{path}': path must be absolute (start with '/')");
    }
    if path.contains("//") {
        bail!("'{path}': empty path segments ('//') are not allowed");
    }
    if path.split('/').any(|segment| segment == "." || segment == "..") {
        bail!("'{path}': '.' and '..' segments are not allowed");
    }
    Ok(())
}

fn require_parent_exists(notebook: &metadata::Metadata, path: &str) -> Result<()> {
    let Some(parent) = metadata::parent_of(path) else {
        return Ok(());
    };
    if metadata::exists(notebook, &parent) {
        Ok(())
    } else {
        bail!("'{path}': parent directory '{parent}' does not exist")
    }
}

// ── Metadata-only commands ────────────────────────────────────────────────────

pub async fn mkdir(path: &str) -> Result<()> {
    validate_path(path)?;
    let mut notebook = notebook::load()?;
    if metadata::exists(&notebook, path) {
        bail!("'{path}' already exists");
    }
    require_parent_exists(&notebook, path)?;
    metadata::add_entry(&mut notebook, path, Entry::Dir);
    notebook::save(&notebook, &config::load()?).await
}

pub fn ls(path: &str) -> Result<()> {
    let notebook = notebook::load()?;
    match metadata::get_entry(&notebook, path) {
        None => bail!("'{path}': no such file or directory"),
        Some(Entry::File { .. }) => bail!("'{path}': not a directory"),
        Some(Entry::Dir) => {
            let children = metadata::list_children(&notebook, path);
            if children.is_empty() {
                println!("(empty)");
            } else {
                for child_path in &children {
                    let name = basename(child_path);
                    let suffix = match metadata::get_entry(&notebook, child_path) {
                        Some(Entry::Dir) => "/",
                        _ => "",
                    };
                    println!("{name}{suffix}");
                }
            }
        }
    }
    Ok(())
}

pub async fn mv(src: &str, dst: &str) -> Result<()> {
    validate_path(src)?;
    validate_path(dst)?;
    if metadata::normalize(src) == "/" {
        bail!("cannot move the root directory");
    }

    let mut notebook = notebook::load()?;
    if !metadata::exists(&notebook, src) {
        bail!("'{src}': no such file or directory");
    }
    let src = metadata::normalize(src);

    let effective_dst = match metadata::get_entry(&notebook, dst) {
        Some(Entry::Dir) => metadata::join_child(dst, basename(&src)),
        _ => metadata::normalize(dst),
    };

    if effective_dst == src {
        bail!("'{src}' and '{dst}' are the same path");
    }
    if effective_dst.starts_with(&format!("{src}/")) {
        bail!("cannot move '{src}' into its own subtree ('{effective_dst}')");
    }
    if metadata::exists(&notebook, &effective_dst) {
        bail!("cannot move '{src}' to '{effective_dst}': destination already exists");
    }
    require_parent_exists(&notebook, &effective_dst)?;

    let entry = metadata::remove_entry(&mut notebook, &src)
        .expect("existence was just confirmed above, and nothing else can remove it in between");
    metadata::add_entry(&mut notebook, &effective_dst, entry);
    notebook::save(&notebook, &config::load()?).await
}

pub async fn cp(src: &str, dst: &str) -> Result<()> {
    validate_path(src)?;
    validate_path(dst)?;

    let mut notebook = notebook::load()?;
    let (blob_id, object_id, end_epoch, content_hash) = match metadata::get_entry(&notebook, src) {
        None => bail!("'{src}': no such file or directory"),
        Some(Entry::Dir) => bail!("'{src}': is a directory — only files can be copied"),
        Some(Entry::File {
            blob_id,
            object_id,
            end_epoch,
            content_hash,
        }) => (
            blob_id.clone(),
            object_id.clone(),
            *end_epoch,
            content_hash.clone(),
        ),
    };
    let src = metadata::normalize(src);

    let effective_dst = match metadata::get_entry(&notebook, dst) {
        Some(Entry::Dir) => metadata::join_child(dst, basename(&src)),
        _ => metadata::normalize(dst),
    };

    if effective_dst == src {
        bail!("'{src}' and '{dst}' are the same path");
    }
    if metadata::exists(&notebook, &effective_dst) {
        bail!("cannot copy '{src}' to '{effective_dst}': destination already exists");
    }
    require_parent_exists(&notebook, &effective_dst)?;

    metadata::add_entry(
        &mut notebook,
        &effective_dst,
        Entry::File {
            blob_id,
            object_id,
            end_epoch,
            content_hash,
        },
    );
    notebook::save(&notebook, &config::load()?).await
}

pub async fn rm(path: &str, recursive: bool) -> Result<()> {
    validate_path(path)?;
    if metadata::normalize(path) == "/" {
        bail!("cannot remove the root directory");
    }

    let config = config::load()?;
    let mut notebook = notebook::load()?;
    let removed_paths: Vec<String> = match metadata::get_entry(&notebook, path) {
        None => bail!("'{path}': no such file or directory"),
        Some(Entry::File { .. }) => vec![metadata::normalize(path)],
        Some(Entry::Dir) => {
            let descendants = metadata::list_subtree(&notebook, path);
            if !descendants.is_empty() && !recursive {
                bail!(
                    "'{path}': directory is not empty (pass --recursive to remove it and everything inside)"
                );
            }
            let mut paths = descendants;
            paths.push(metadata::normalize(path));
            paths
        }
    };

    #[allow(clippy::needless_collect)]
    let removed_blobs: Vec<(String, Option<String>, String)> = removed_paths
        .iter()
        .filter_map(
            |removed_path| match metadata::get_entry(&notebook, removed_path) {
                Some(Entry::File {
                    blob_id,
                    object_id,
                    content_hash,
                    ..
                }) => Some((blob_id.clone(), object_id.clone(), content_hash.clone())),
                _ => None,
            },
        )
        .collect();

    for removed_path in &removed_paths {
        metadata::remove_entry(&mut notebook, removed_path);
    }
    notebook::save(&notebook, &config).await?;

    let mut seen_blob_ids = std::collections::HashSet::new();
    let orphaned: Vec<(String, Option<String>, String)> = removed_blobs
        .into_iter()
        .filter(|(blob_id, _, _)| {
            seen_blob_ids.insert(blob_id.clone()) && !metadata::any_path_references(&notebook, blob_id)
        })
        .collect();

    for (_, _, content_hash) in &orphaned {
        watcher::remove_dropbox_files_with_content_hash(&config.dropbox_path, content_hash);
    }

    for (blob_id, object_id, _) in orphaned {
        match object_id {
            Some(_) => match walrus::delete(&blob_id, config.network_timeout_secs).await {
                Ok(()) => {
                    println!(
                        "[rm] deleted blob '{blob_id}' from Walrus (last reference removed)"
                    );
                }
                Err(err) => {
                    eprintln!(
                        "[rm] warning: '{blob_id}' has no remaining references but failed to delete from Walrus: {err:#}"
                    );
                }
            },
            None => {
                println!(
                    "[rm] '{blob_id}' has no remaining references, but we don't own a Walrus object for it — nothing to delete from Walrus"
                );
            }
        }
    }

    Ok(())
}

// ── Walrus-touching commands ──────────────────────────────────────────────────

#[allow(dead_code)]
pub async fn put(local_path: &str, fs_path: &str) -> Result<()> {
    let bytes = std::fs::read(local_path)
        .with_context(|| format!("cannot read local file '{local_path}'"))?;
    let content_hash = crate::watcher::content_hash(&bytes);
    let config = config::load()?;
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
    .await?;
    let mut notebook = notebook::load()?;
    metadata::add_entry(
        &mut notebook,
        fs_path,
        Entry::File {
            blob_id: outcome.blob_id,
            object_id: outcome.object_id,
            end_epoch: outcome.end_epoch,
            content_hash,
        },
    );
    notebook::save(&notebook, &config).await
}

pub async fn refresh() -> Result<()> {
    notebook::refresh(&config::load()?).await
}

pub async fn get(fs_path: &str, local_path: &str) -> Result<()> {
    let notebook = notebook::load()?;
    let blob_id = match metadata::get_entry(&notebook, fs_path) {
        None => bail!("'{fs_path}': no such file or directory"),
        Some(Entry::Dir) => bail!("'{fs_path}': is a directory"),
        Some(Entry::File { blob_id, .. }) => blob_id.clone(),
    };
    if std::path::Path::new(local_path).exists() {
        bail!("cannot write '{local_path}': destination already exists");
    }
    let config = config::load()?;
    let bytes = crate::timing::timed_sized(
        "content_fetch",
        walrus::fetch(
            &blob_id,
            &config.publisher_url,
            &config.aggregator_url,
            config.network_timeout_secs,
        ),
        |bytes: &Vec<u8>| bytes.len() as u64,
    )
    .await?;
    std::fs::write(local_path, &bytes)
        .with_context(|| format!("cannot write local file '{local_path}'"))
}
