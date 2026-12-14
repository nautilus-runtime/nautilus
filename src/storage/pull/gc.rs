//! Explicit image removal only. Never infer ownership of a blob merely
//! because it is old or absent from today's index. Each retirement marker
//! names a config digest whose last indexed reference was removed.
use super::{blob_path, CachedManifestFile};
use crate::core::{Error, Result};
use std::collections::HashSet;
use std::fs::{self, File};
use std::path::{Path, PathBuf};

const QUEUE: &str = ".retired-images-v1";

fn valid(id: &str) -> bool {
    id.strip_prefix("sha256:").is_some_and(|s| {
        s.len() == 64
            && s.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

pub(crate) fn queued(root: &Path) -> PathBuf {
    root.join(QUEUE)
}

pub(crate) fn mark(root: &Path, id: &str) -> Result<()> {
    // A legacy record without an immutable identity cannot authorize deletion.
    if !valid(id) {
        return Ok(());
    }
    let dir = queued(root);
    fs::create_dir_all(&dir)?;
    if !dir.symlink_metadata()?.is_dir() {
        return Err(Error::Storage("invalid image retirement directory".into()));
    }
    let marker = dir.join(id);
    match File::create_new(marker) {
        Ok(file) => file.sync_all()?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(e) => return Err(e.into()),
    }
    File::open(dir)?.sync_all()?;
    File::open(root)?.sync_all()?;
    Ok(())
}

fn unlink(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => Ok(other?),
    }
}

fn entries(path: &Path) -> Result<Vec<fs::DirEntry>> {
    match fs::read_dir(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        result => Ok(result?.collect::<std::io::Result<_>>()?),
    }
}

// Called with exclusive content and index guards. Delete blobs first, so
// after an interrupted sweep the source manifests still identify every
// outstanding candidate. Re-evaluate shared references on each retry.
pub(crate) fn collect(
    root: &Path,
    indexed: &HashSet<String>,
    active: &HashSet<String>,
) -> Result<()> {
    let dir = queued(root);
    for path in [&dir, &root.join("layers"), &root.join("manifests")] {
        match path.symlink_metadata() {
            Ok(meta) if meta.is_dir() => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            _ => {
                return Err(Error::Storage(format!(
                    "invalid content directory {}",
                    path.display()
                )))
            }
        }
    }
    let mut retired = HashSet::new();
    for entry in entries(&dir)? {
        let name = entry.file_name();
        let Some(id) = name.to_str().filter(|id| valid(id)) else {
            continue;
        };
        if !entry.file_type()?.is_file() {
            return Err(Error::Storage("unexpected retirement marker".into()));
        }
        if indexed.contains(id) {
            // A re-pull, or an interrupted removal before the index commit.
            unlink(&entry.path())?;
        } else if !active.contains(id) {
            retired.insert(id.to_owned());
        }
    }
    if retired.is_empty() {
        return Ok(());
    }
    // Persist the removal of the index file before any data it named.
    File::open(root)?.sync_all()?;
    let mut retained_layers = HashSet::new();
    let mut candidates = HashSet::new();
    let mut obsolete = Vec::new();
    let manifests = root.join("manifests");
    for entry in entries(&manifests)? {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        if !entry.file_type()?.is_file() {
            return Err(Error::Storage("unexpected manifest type".into()));
        }
        let file: CachedManifestFile = serde_json::from_reader(File::open(&path)?)?;
        let id = if file.image_id.is_empty() {
            file.manifest.config.digest
        } else {
            file.image_id
        };
        if !valid(&id) {
            return Err(Error::Storage("unknown cached image identity".into()));
        }
        let layers = if retired.contains(&id) {
            obsolete.push(path);
            &mut candidates
        } else {
            &mut retained_layers
        };
        for layer in file.manifest.layers {
            if !valid(&layer.digest) {
                return Err(Error::Storage("unrecognized cached layer digest".into()));
            }
            layers.insert(layer.digest);
        }
    }
    let layers = root.join("layers");
    for digest in candidates.difference(&retained_layers) {
        unlink(&blob_path(&layers, digest))?;
    }
    if layers.try_exists()? {
        File::open(&layers)?.sync_all()?;
    }
    for path in obsolete {
        unlink(&path)?;
    }
    if manifests.try_exists()? {
        File::open(manifests)?.sync_all()?;
    }
    for id in &retired {
        unlink(&root.join(format!(
            "{}.nmeta",
            crate::storage::image::safe_image_name(id)
        )))?;
    }
    File::open(root)?.sync_all()?;
    for id in retired {
        unlink(&dir.join(id))?;
    }
    File::open(&dir)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(c: char) -> String {
        format!("sha256:{}", c.to_string().repeat(64))
    }

    fn manifest(dir: &Path, name: &str, image: &str, layers: &[&str]) -> PathBuf {
        let path = dir.join("manifests").join(format!("{name}.json"));
        let mut manifest = super::super::OciImageManifest::default();
        manifest.config.digest = image.to_owned();
        for layer in layers {
            let mut desc = manifest.config.clone();
            desc.digest = layer.to_string();
            manifest.layers.push(desc);
        }
        let file = CachedManifestFile {
            originals: None,
            image_id: image.to_owned(),
            manifest_digest: String::new(),
            config: Default::default(),
            manifest,
        };
        fs::write(&path, serde_json::to_vec(&file).unwrap()).unwrap();
        path
    }

    #[test]
    fn retry_rechecks_shared_layers_without_sweeping_unknown_files() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let layers = root.join("layers");
        fs::create_dir(&layers).unwrap();
        fs::create_dir(root.join("manifests")).unwrap();
        let (a, b, common, private, unknown) = (id('a'), id('b'), id('1'), id('2'), id('3'));
        let first = manifest(root, "one", &a, &[&common, &private]);
        let alias = manifest(root, "alias", &a, &[&common, &private]);
        let other = manifest(root, "other", &b, &[&common]);
        for digest in [&common, &private, &unknown] {
            fs::write(blob_path(&layers, digest), b"layer").unwrap();
        }
        mark(root, &a).unwrap();
        let none = HashSet::new();
        collect(root, &none, &HashSet::from([a.clone()])).unwrap();
        assert!(first.exists() && alias.exists() && queued(root).join(&a).exists());
        // Simulate interruption after the exclusive blob and one alias are gone.
        fs::remove_file(blob_path(&layers, &private)).unwrap();
        fs::remove_file(alias).unwrap();
        collect(root, &none, &none).unwrap();
        assert!(!first.exists() && other.exists() && blob_path(&layers, &common).exists());
        assert!(!queued(root).join(&a).exists());
        // Re-pulling the same config cancels an earlier retirement.
        mark(root, &b).unwrap();
        collect(root, &HashSet::from([b.clone()]), &none).unwrap();
        assert!(!queued(root).join(&b).exists() && other.exists());
        mark(root, &b).unwrap();
        collect(root, &none, &none).unwrap();
        collect(root, &none, &none).unwrap();
        assert!(!other.exists() && !blob_path(&layers, &common).exists());
        assert!(blob_path(&layers, &unknown).exists());
    }

    #[test]
    fn unreadable_graph_or_redirected_cache_preserves_retirement() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let (image, layer) = (id('a'), id('1'));
        mark(root, &image).unwrap();
        fs::create_dir(root.join("manifests")).unwrap();
        let path = manifest(root, "one", &image, &[&layer]);
        let blocked = root.join("manifests/broken.json");
        fs::write(&blocked, b"{").unwrap();
        let run = || collect(root, &HashSet::new(), &HashSet::new());
        assert!(run().is_err() && path.exists());
        fs::remove_file(blocked).unwrap();
        let external = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(external.path(), root.join("layers")).unwrap();
        let blob = blob_path(external.path(), &layer);
        fs::write(&blob, b"layer").unwrap();
        assert!(run().is_err() && blob.exists() && path.exists());
        assert!(queued(root).join(image).exists());
    }
}
