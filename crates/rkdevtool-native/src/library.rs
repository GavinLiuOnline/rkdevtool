//! Local collection of Loader files and disk images.
//!
//! Entries are copied (hard-linked when the filesystem allows it) into the
//! collection, so a later flash never depends on where the original download
//! happened to live. The index is a single JSON file rewritten atomically.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use crate::{NativeError, Result};

pub const LOADER_KIND: &str = "loader";
pub const IMAGE_KIND: &str = "image";

const INDEX_FILE: &str = "index.json";
const HASH_BUFFER: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LibraryEntry {
    pub kind: String,
    pub name: String,
    pub path: PathBuf,
    pub size: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub board: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Seconds since the Unix epoch.
    #[serde(default)]
    pub added_at: u64,
}

impl LibraryEntry {
    /// A stored file that is still on disk.
    pub fn present(&self) -> bool {
        self.path.is_file()
    }
}

/// A directory of collected entries: `<root>/loaders` and `<root>/images`.
#[derive(Debug, Clone)]
pub struct Library {
    root: PathBuf,
}

impl Library {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: absolute(root.into()),
        }
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn kind_dir(&self, kind: &str) -> PathBuf {
        self.root.join(match kind {
            LOADER_KIND => "loaders",
            _ => "images",
        })
    }
    fn index_path(&self) -> PathBuf {
        self.root.join(INDEX_FILE)
    }
    fn read_index(&self) -> Result<Vec<LibraryEntry>> {
        let path = self.index_path();
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => {
                return Err(NativeError::new(
                    "io",
                    format!("Read library index {}: {error}", path.display()),
                ))
            }
        };
        serde_json::from_slice(&bytes).map_err(|error| {
            NativeError::new(
                "library",
                format!("Library index {} is corrupt: {error}", path.display()),
            )
        })
    }
    fn write_index(&self, entries: &[LibraryEntry]) -> Result<()> {
        fs::create_dir_all(&self.root).map_err(|error| {
            NativeError::new(
                "io",
                format!("Create library {}: {error}", self.root.display()),
            )
        })?;
        let index = self.index_path();
        let temporary = self.root.join(format!("{INDEX_FILE}.tmp"));
        let json = serde_json::to_vec_pretty(entries)
            .map_err(|error| NativeError::new("library", error.to_string()))?;
        fs::write(&temporary, json).map_err(|error| {
            NativeError::new(
                "io",
                format!("Write library index {}: {error}", temporary.display()),
            )
        })?;
        fs::rename(&temporary, &index).map_err(|error| {
            NativeError::new(
                "io",
                format!("Replace library index {}: {error}", index.display()),
            )
        })
    }
    /// Every recorded entry of the selected kinds, including missing files.
    pub fn entries(&self, kinds: &[&str]) -> Result<Vec<LibraryEntry>> {
        let mut entries: Vec<_> = self
            .read_index()?
            .into_iter()
            .filter(|entry| kinds.contains(&entry.kind.as_str()))
            .collect();
        entries.sort_by(|a, b| a.kind.cmp(&b.kind).then_with(|| a.name.cmp(&b.name)));
        Ok(entries)
    }
    /// Match a reference by exact name, case-insensitive name, file stem or a
    /// SHA-256 prefix of at least eight characters. Missing files are ignored.
    pub fn lookup(&self, kinds: &[&str], reference: &str) -> Result<Option<LibraryEntry>> {
        let reference = reference.trim();
        if reference.is_empty() {
            return Ok(None);
        }
        let entries: Vec<_> = self
            .entries(kinds)?
            .into_iter()
            .filter(LibraryEntry::present)
            .collect();
        let by_name = |candidate: &LibraryEntry, value: &str| candidate.name == value;
        if let Some(entry) = entries.iter().find(|entry| by_name(entry, reference)) {
            return Ok(Some(entry.clone()));
        }
        if let Some(entry) = entries
            .iter()
            .find(|entry| entry.name.eq_ignore_ascii_case(reference))
        {
            return Ok(Some(entry.clone()));
        }
        if let Some(entry) = entries.iter().find(|entry| {
            Path::new(&entry.name)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| stem.eq_ignore_ascii_case(reference))
        }) {
            return Ok(Some(entry.clone()));
        }
        if reference.len() >= 8 && reference.chars().all(|c| c.is_ascii_hexdigit()) {
            let prefix = reference.to_ascii_lowercase();
            if let Some(entry) = entries
                .iter()
                .find(|entry| entry.sha256.starts_with(&prefix))
            {
                return Ok(Some(entry.clone()));
            }
        }
        Ok(None)
    }
    pub fn resolve(&self, kinds: &[&str], reference: &str) -> Result<Option<PathBuf>> {
        Ok(self.lookup(kinds, reference)?.map(|entry| entry.path))
    }
    /// Validate a possible import without touching the collection.
    pub fn plan_add(
        &self,
        kind: &str,
        source: &Path,
        name: Option<&str>,
    ) -> Result<(String, PathBuf, bool)> {
        ensure_kind(kind)?;
        let metadata = fs::metadata(source).map_err(|error| {
            NativeError::invalid(format!("Cannot read {}: {error}", source.display()))
        })?;
        if !metadata.is_file() || metadata.len() == 0 {
            return Err(NativeError::invalid(format!(
                "Collected files must be nonempty regular files: {}",
                source.display()
            )));
        }
        let name = match name {
            Some(name) => sanitize(name)?,
            None => source
                .file_name()
                .and_then(|name| name.to_str())
                .map(sanitize)
                .transpose()?
                .ok_or_else(|| {
                    NativeError::invalid("Cannot derive a name from the path; use --name")
                })?,
        };
        let exists = self
            .read_index()?
            .iter()
            .any(|entry| entry.kind == kind && entry.name == name);
        Ok((name.clone(), self.kind_dir(kind).join(name), exists))
    }
    /// Copy `source` into the collection, replacing an entry of the same name
    /// only when `force` is set.
    pub async fn add(
        &self,
        kind: &str,
        source: &Path,
        name: Option<&str>,
        board: Option<&str>,
        version: Option<&str>,
        force: bool,
    ) -> Result<LibraryEntry> {
        let (name, destination, existing) = self.plan_add(kind, source, name)?;
        if existing && !force {
            return Err(NativeError::new(
                "already_exists",
                format!("{kind} {name} is already collected; pass --force to replace it"),
            ));
        }
        let directory = self.kind_dir(kind);
        tokio::fs::create_dir_all(&directory)
            .await
            .map_err(|error| {
                NativeError::new("io", format!("Create {}: {error}", directory.display()))
            })?;
        let already_stored = tokio::fs::canonicalize(source)
            .await
            .ok()
            .zip(tokio::fs::canonicalize(&destination).await.ok())
            .is_some_and(|(source, destination)| source == destination);
        if !already_stored {
            if destination.exists() {
                tokio::fs::remove_file(&destination)
                    .await
                    .map_err(|error| {
                        NativeError::new(
                            "io",
                            format!("Replace {}: {error}", destination.display()),
                        )
                    })?;
            }
            // Hard links keep multi-gigabyte images from being duplicated when
            // the source already sits on the same filesystem.
            if tokio::fs::hard_link(source, &destination).await.is_err() {
                tokio::fs::copy(source, &destination)
                    .await
                    .map_err(|error| {
                        NativeError::new(
                            "io",
                            format!(
                                "Copy {} to {}: {error}",
                                source.display(),
                                destination.display()
                            ),
                        )
                    })?;
            }
        }
        let size = tokio::fs::metadata(&destination).await?.len();
        let sha256 = hash_file(&destination).await?;
        let entry = LibraryEntry {
            kind: kind.into(),
            name,
            path: destination,
            size,
            sha256,
            board: label(board),
            version: label(version),
            added_at: unix_now(),
        };
        match existing {
            true => {
                let mut entries = self.read_index()?;
                if let Some(slot) = entries
                    .iter_mut()
                    .find(|item| item.kind == kind && item.name == entry.name)
                {
                    *slot = entry.clone();
                }
                self.write_index(&entries)?;
            }
            false => {
                let mut entries = self.read_index()?;
                entries.push(entry.clone());
                self.write_index(&entries)?;
            }
        }
        Ok(entry)
    }
    /// Remove an entry by name and delete the file it owns.
    pub async fn remove(&self, kind: &str, reference: &str) -> Result<LibraryEntry> {
        ensure_kind(kind)?;
        let mut entries = self.read_index()?;
        let reference = reference.trim();
        let index = entries
            .iter()
            .position(|entry| {
                entry.kind == kind
                    && (entry.name == reference
                        || entry.name.eq_ignore_ascii_case(reference)
                        || (reference.len() >= 8
                            && entry.sha256.starts_with(&reference.to_ascii_lowercase())))
            })
            .ok_or_else(|| {
                NativeError::new("not_found", format!("{kind} {reference} is not collected"))
            })?;
        let entry = entries.remove(index);
        // Never delete outside the collection, even if the index was edited.
        if entry.path.starts_with(self.kind_dir(kind)) && entry.path.exists() {
            tokio::fs::remove_file(&entry.path).await.map_err(|error| {
                NativeError::new("io", format!("Remove {}: {error}", entry.path.display()))
            })?;
        }
        self.write_index(&entries)?;
        Ok(entry)
    }
}

/// Entries store absolute paths, so a collection stays usable from any working
/// directory. Canonicalizing also folds symlinked library roots.
fn absolute(path: PathBuf) -> PathBuf {
    if let Ok(canonical) = fs::canonicalize(&path) {
        return canonical;
    }
    if path.is_absolute() {
        return path;
    }
    std::env::current_dir()
        .map(|directory| directory.join(&path))
        .unwrap_or(path)
}

pub fn ensure_kind(kind: &str) -> Result<()> {
    if kind == LOADER_KIND || kind == IMAGE_KIND {
        Ok(())
    } else {
        Err(NativeError::invalid(format!("Unknown library kind {kind}")))
    }
}

/// Names are single path components so an entry can never escape its directory.
fn sanitize(raw: &str) -> Result<String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(NativeError::invalid("A library name cannot be empty"));
    }
    if name == "." || name == ".." || name.len() > 200 {
        return Err(NativeError::invalid(format!("Invalid library name {name}")));
    }
    if name.contains(['/', '\\']) || name.chars().any(char::is_control) {
        return Err(NativeError::invalid(format!(
            "Library names cannot contain path separators: {name}"
        )));
    }
    Ok(name.to_owned())
}

fn label(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// SHA-256 of a file, streamed so images of any size stay in memory bounds.
pub async fn hash_file(path: &Path) -> Result<String> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|error| NativeError::new("io", format!("Open {}: {error}", path.display())))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; HASH_BUFFER];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|error| NativeError::new("io", format!("Read {}: {error}", path.display())))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn collected_entries_round_trip_through_the_index() {
        let directory = tempfile::tempdir().unwrap();
        let library = Library::new(directory.path());
        let source = directory.path().join("rk3399_loader_v1.30.130.bin");
        tokio::fs::write(&source, [7u8; 4096]).await.unwrap();
        let entry = library
            .add(
                LOADER_KIND,
                &source,
                None,
                Some("rk3399"),
                Some("1.30.130"),
                false,
            )
            .await
            .unwrap();
        assert_eq!(entry.name, "rk3399_loader_v1.30.130.bin");
        assert_eq!(entry.size, 4096);
        assert_eq!(entry.board.as_deref(), Some("rk3399"));
        assert!(entry.path.starts_with(library.kind_dir(LOADER_KIND)));
        assert_eq!(entry.sha256, hash_file(&source).await.unwrap());
        assert_eq!(library.entries(&[LOADER_KIND]).unwrap().len(), 1);
        assert!(library.entries(&[IMAGE_KIND]).unwrap().is_empty());
        let reopened = Library::new(directory.path());
        assert_eq!(
            reopened
                .lookup(&[LOADER_KIND], entry.name.as_str())
                .unwrap(),
            Some(entry.clone())
        );
        assert_eq!(
            reopened
                .lookup(&[LOADER_KIND], "rk3399_loader_v1.30.130")
                .unwrap()
                .map(|found| found.path),
            Some(entry.path.clone())
        );
        assert_eq!(
            reopened
                .lookup(&[LOADER_KIND], &entry.sha256[..12])
                .unwrap()
                .map(|found| found.name),
            Some(entry.name.clone())
        );
        assert!(reopened
            .lookup(&[IMAGE_KIND], &entry.name)
            .unwrap()
            .is_none());
        let removed = reopened.remove(LOADER_KIND, &entry.name).await.unwrap();
        assert!(!removed.path.exists());
        assert!(reopened.entries(&[LOADER_KIND]).unwrap().is_empty());
    }

    #[tokio::test]
    async fn duplicate_names_require_force_and_replace_content() {
        let directory = tempfile::tempdir().unwrap();
        let library = Library::new(directory.path());
        let first = directory.path().join("first.img");
        let second = directory.path().join("second.img");
        tokio::fs::write(&first, [1u8; 512]).await.unwrap();
        tokio::fs::write(&second, [2u8; 1024]).await.unwrap();
        let entry = library
            .add(IMAGE_KIND, &first, Some("p710.img"), None, None, false)
            .await
            .unwrap();
        let error = library
            .add(IMAGE_KIND, &second, Some("p710.img"), None, None, false)
            .await
            .unwrap_err();
        assert_eq!(error.code, "already_exists");
        let replaced = library
            .add(IMAGE_KIND, &second, Some("p710.img"), None, None, true)
            .await
            .unwrap();
        assert_eq!(replaced.size, 1024);
        assert_ne!(replaced.sha256, entry.sha256);
        assert_eq!(library.entries(&[IMAGE_KIND]).unwrap(), vec![replaced]);
    }

    #[tokio::test]
    async fn names_cannot_escape_the_collection_and_missing_files_are_not_resolved() {
        let directory = tempfile::tempdir().unwrap();
        let library = Library::new(directory.path());
        let source = directory.path().join("image.img");
        tokio::fs::write(&source, [3u8; 512]).await.unwrap();
        for name in ["../image.img", "nested/image.img", ""] {
            assert!(library
                .add(IMAGE_KIND, &source, Some(name), None, None, false)
                .await
                .is_err());
        }
        let entry = library
            .add(IMAGE_KIND, &source, Some("image.img"), None, None, false)
            .await
            .unwrap();
        tokio::fs::remove_file(&entry.path).await.unwrap();
        assert!(library
            .lookup(&[IMAGE_KIND], "image.img")
            .unwrap()
            .is_none());
        assert!(library.entries(&[IMAGE_KIND]).unwrap().len() == 1);
    }

    #[test]
    fn relative_roots_become_absolute() {
        assert!(absolute(PathBuf::from("relative/library")).is_absolute());
        let directory = tempfile::tempdir().unwrap();
        assert_eq!(
            Library::new(directory.path().join("missing")).root(),
            directory.path().join("missing").as_path()
        );
    }

    #[tokio::test]
    async fn corrupt_indexes_are_reported_instead_of_ignored() {
        let directory = tempfile::tempdir().unwrap();
        tokio::fs::write(directory.path().join(INDEX_FILE), b"not json")
            .await
            .unwrap();
        let library = Library::new(directory.path());
        assert_eq!(library.entries(&[LOADER_KIND]).unwrap_err().code, "library");
    }
}
