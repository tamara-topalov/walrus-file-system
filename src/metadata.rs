use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Entry {
    Dir,
    File {
        blob_id: String,
        object_id: Option<String>,
        end_epoch: u64,
        content_hash: String,
    },
}

pub type Metadata = HashMap<String, Entry>;

pub const CACHE_FILENAME: &str = "metadata.json";

pub fn empty() -> Metadata {
    let mut metadata = Metadata::new();
    metadata.insert("/".to_string(), Entry::Dir);
    metadata
}

pub fn wfs_dir() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME environment variable is not set")?;
    Ok(PathBuf::from(home).join(".wfs"))
}

pub fn cache_path_in(dir: &Path) -> PathBuf {
    dir.join(CACHE_FILENAME)
}

pub fn serialize(metadata: &Metadata) -> Result<Vec<u8>> {
    let ordered: BTreeMap<&String, &Entry> = metadata.iter().collect();
    let json = serde_json::to_string_pretty(&ordered).context("failed to serialize notebook")?;
    Ok(json.into_bytes())
}

pub fn deserialize(bytes: &[u8]) -> Result<Metadata> {
    serde_json::from_slice(bytes).context("failed to parse notebook as JSON")
}

pub fn normalize(path: &str) -> String {
    if path == "/" {
        "/".to_string()
    } else {
        path.trim_end_matches('/').to_string()
    }
}

pub fn join_child(dir_path: &str, name: &str) -> String {
    let dir_path = normalize(dir_path);
    if dir_path == "/" {
        format!("/{name}")
    } else {
        format!("{dir_path}/{name}")
    }
}

pub fn parent_of(path: &str) -> Option<String> {
    let path = normalize(path);
    if path == "/" {
        return None;
    }
    match path.rfind('/') {
        Some(0) => Some("/".to_string()),
        Some(idx) => Some(path[..idx].to_string()),
        None => None,
    }
}

pub fn load_cache_in(dir: &Path) -> Result<Option<Metadata>> {
    let path = cache_path_in(dir);

    if !path.exists() {
        return Ok(None);
    }

    let bytes =
        std::fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?;
    deserialize(&bytes)
        .map(Some)
        .with_context(|| format!("failed to parse {}", path.display()))
}

pub fn save_cache(metadata: &Metadata) -> Result<()> {
    let dir = wfs_dir()?;
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create directory {}", dir.display()))?;

    let path = cache_path_in(&dir);
    std::fs::write(&path, serialize(metadata)?)
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(())
}

pub fn exists(metadata: &Metadata, path: &str) -> bool {
    metadata.contains_key(&normalize(path))
}

pub fn find_path_by_content_hash(metadata: &Metadata, content_hash: &str) -> Option<String> {
    metadata.iter().find_map(|(path, entry)| match entry {
        Entry::File { content_hash: h, .. } if h == content_hash => Some(path.clone()),
        _ => None,
    })
}

pub fn get_entry<'a>(metadata: &'a Metadata, path: &str) -> Option<&'a Entry> {
    metadata.get(&normalize(path))
}

pub fn add_entry(metadata: &mut Metadata, path: &str, entry: Entry) {
    metadata.insert(normalize(path), entry);
}

pub fn remove_entry(metadata: &mut Metadata, path: &str) -> Option<Entry> {
    metadata.remove(&normalize(path))
}

pub fn list_children(metadata: &Metadata, dir_path: &str) -> Vec<String> {
    let dir_path = normalize(dir_path);
    let mut children: Vec<String> = metadata
        .keys()
        .filter(|path| parent_of(path).as_deref() == Some(dir_path.as_str()))
        .cloned()
        .collect();
    children.sort();
    children
}

pub fn any_path_references(metadata: &Metadata, blob_id: &str) -> bool {
    metadata.values().any(|entry| match entry {
        Entry::File { blob_id: id, .. } => id == blob_id,
        Entry::Dir => false,
    })
}

pub fn list_subtree(metadata: &Metadata, dir_path: &str) -> Vec<String> {
    let dir_path = normalize(dir_path);
    let prefix = if dir_path == "/" {
        "/".to_string()
    } else {
        format!("{dir_path}/")
    };
    let mut descendants: Vec<String> = metadata
        .keys()
        .filter(|path| path.starts_with(&prefix) && path.as_str() != dir_path)
        .cloned()
        .collect();
    descendants.sort();
    descendants
}
