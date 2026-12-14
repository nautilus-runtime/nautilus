//! Single-platform OCI layout archives. Never extract caller-controlled paths.
//! Only validated content-addressed objects enter the daemon's image store.
use super::*;
use crate::storage::{image::ContentLease, snapshot::StagedTree};
use oci_distribution::manifest::OciDescriptor;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;

const MAX_JSON: u64 = 16 << 20;
const MAX_ENTRIES: usize = 4096;

fn invalid(msg: &str) -> Error {
    Error::Image(format!("OCI archive: {msg}"))
}

fn blob(digest: &str) -> Result<String> {
    check_descriptor_digest(digest)?;
    Ok(format!("blobs/{}", digest.replace(':', "/")))
}

fn append(out: &mut tar::Builder<File>, name: &str, size: u64, input: impl Read) -> Result<()> {
    let mut header = tar::Header::new_gnu();
    header.set_size(size);
    header.set_mode(0o644);
    header.set_cksum();
    out.append_data(&mut header, name, input)?;
    Ok(())
}

pub(super) fn check_layer(mut input: impl Read, desc: &OciDescriptor) -> Result<()> {
    let mut hasher = Sha256::new();
    let size = std::io::copy(&mut input, &mut hasher)?;
    if size != desc.size as u64 || format!("sha256:{:x}", hasher.finalize()) != desc.digest {
        return Err(invalid("layer digest or length mismatch"));
    }
    Ok(())
}

fn check_manifest(config: &Config, image: &OciImageManifest) -> Result<()> {
    check_size(config, image)?;
    if image.schema_version != 2
        || image
            .media_type
            .as_deref()
            .is_some_and(|m| !matches!(m, OCI_IMAGE_MEDIA_TYPE | IMAGE_MANIFEST_MEDIA_TYPE))
        || image.layers.len() > MAX_ENTRIES - 6
        || image.config.size as u64 > MAX_JSON
    {
        return Err(invalid("unsupported image manifest or metadata size"));
    }
    for layer in &image.layers {
        check_descriptor_digest(&layer.digest)?;
        if !layer.digest.starts_with("sha256:") {
            return Err(invalid("expected SHA256 layers"));
        }
    }
    Ok(())
}

fn check_platform(parsed: &oci_distribution::config::ConfigFile) -> Result<()> {
    use oci_distribution::config::{Architecture, Os};
    if parsed.os != Os::Linux
        || !matches!(
            (&parsed.architecture, std::env::consts::ARCH),
            (Architecture::Amd64, "x86_64") | (Architecture::Arm64, "aarch64")
        )
    {
        return Err(invalid("platform does not match Linux node"));
    }
    Ok(())
}

pub(in crate::storage) fn export(config: &Config, id: &str, pinned: &str) -> Result<File> {
    let reference = resolve_ref(config, pinned)?;
    let cached: CachedManifestFile = serde_json::from_reader(BufReader::new(File::open(
        manifest_cache_path(config, &reference),
    )?))?;
    let raw = cached
        .originals
        .ok_or_else(|| invalid("legacy cache entry, pull the image by tag before exporting"))?;
    let digest = cached.manifest_digest;
    if raw.manifest.len() as u64 > MAX_JSON || reference.digest() != Some(&digest) {
        return Err(invalid("unexpected manifest size or digest"));
    }
    verify_digest(raw.manifest.as_bytes(), &digest)?;
    let manifest: OciImageManifest = serde_json::from_str(&raw.manifest)?;
    check_manifest(config, &manifest)?;
    verify_size(raw.config.as_bytes(), manifest.config.size)?;
    verify_digest(raw.config.as_bytes(), &manifest.config.digest)?;
    verify_digest(raw.config.as_bytes(), id)?;
    check_platform(&serde_json::from_str(&raw.config)?)?;
    let index = serde_json::to_vec(&serde_json::json!({
        "schemaVersion": 2, "mediaType": OCI_IMAGE_INDEX_MEDIA_TYPE,
        "manifests": [{"mediaType": manifest.media_type.as_deref().unwrap_or(OCI_IMAGE_MEDIA_TYPE),
                       "size": raw.manifest.len(), "digest": digest}]
    }))?;
    let mut out = tar::Builder::new(tempfile::tempfile_in(&config.storage.image_dir)?);
    let layout = br#"{"imageLayoutVersion":"1.0.0"}"#;
    append(&mut out, "oci-layout", layout.len() as u64, &layout[..])?;
    append(&mut out, "index.json", index.len() as u64, &index[..])?;
    append(
        &mut out,
        &blob(&digest)?,
        raw.manifest.len() as u64,
        raw.manifest.as_bytes(),
    )?;
    append(
        &mut out,
        &blob(&manifest.config.digest)?,
        raw.config.len() as u64,
        raw.config.as_bytes(),
    )?;
    let dir = layer_cache_dir(config);
    let mut seen = HashSet::new();
    for desc in &manifest.layers {
        if seen.insert(&desc.digest) {
            let mut layer = File::open(blob_path(&dir, &desc.digest))?;
            check_layer(&layer, desc)?;
            layer.rewind()?;
            append(&mut out, &blob(&desc.digest)?, desc.size as u64, layer)?;
        }
    }
    let mut file = out.into_inner()?;
    file.rewind()?;
    Ok(file)
}

struct Layout {
    file: File,
    files: HashMap<String, (u64, u64)>,
}

impl Layout {
    fn open(mut file: File) -> Result<Self> {
        file.rewind()?;
        let len = file.metadata()?.len();
        let mut files = HashMap::new();
        let mut end = 0;
        for (idx, entry) in tar::Archive::new(&mut file)
            .entries_with_seek()?
            .raw(true)
            .enumerate()
        {
            let entry = entry?;
            let path = entry.path()?;
            let kind = entry.header().entry_type();
            if idx >= MAX_ENTRIES
                || !(kind.is_file() || kind.is_dir())
                || path.components().any(|c| {
                    !matches!(
                        c,
                        std::path::Component::Normal(_) | std::path::Component::CurDir
                    )
                })
            {
                return Err(invalid("invalid archive entry"));
            }
            let size = entry.size();
            end = entry
                .raw_file_position()
                .checked_add(size)
                .filter(|&n| n <= len)
                .ok_or_else(|| invalid("truncated archive entry"))?;
            if kind.is_file() {
                let path = path
                    .strip_prefix(".")
                    .unwrap_or(&path)
                    .to_str()
                    .ok_or_else(|| invalid("invalid path"))?;
                if files
                    .insert(path.to_owned(), (entry.raw_file_position(), size))
                    .is_some()
                {
                    return Err(invalid("duplicate archive entry"));
                }
            }
        }
        if len % 512 != 0 || len < end.next_multiple_of(512) + 1024 {
            return Err(invalid("missing archive terminator"));
        }
        file.seek(SeekFrom::Start(end))?;
        let mut tail = [0u8; 8192];
        loop {
            let n = file.read(&mut tail)?;
            if n == 0 {
                break;
            }
            if tail[..n].iter().any(|b| *b != 0) {
                return Err(invalid("unexpected data after archive"));
            }
        }
        Ok(Self { file, files })
    }

    fn read(&mut self, path: &str, max: u64) -> Result<std::io::Take<&mut File>> {
        let &(offset, size) = self
            .files
            .get(path)
            .ok_or_else(|| invalid("missing content"))?;
        if size > max {
            return Err(invalid("entry exceeds size limit"));
        }
        self.file.seek(SeekFrom::Start(offset))?;
        Ok(Read::take(&mut self.file, size))
    }

    fn metadata(&mut self, desc: &OciDescriptor) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.read(&blob(&desc.digest)?, MAX_JSON)?
            .read_to_end(&mut bytes)?;
        verify_size(&bytes, desc.size)?;
        verify_digest(&bytes, &desc.digest)?;
        Ok(bytes)
    }

    fn verify(&mut self, config: &Config) -> Result<CachedManifestFile> {
        let layout: serde_json::Value =
            serde_json::from_reader(self.read("oci-layout", MAX_JSON)?)?;
        if layout["imageLayoutVersion"] != "1.0.0" {
            return Err(invalid("unsupported layout"));
        }
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Index {
            schema_version: u32,
            manifests: Vec<OciDescriptor>,
        }
        let index: Index = serde_json::from_reader(self.read("index.json", MAX_JSON)?)?;
        let [entry] = index.manifests.as_slice() else {
            return Err(invalid("expected one platform manifest"));
        };
        if index.schema_version != 2
            || !matches!(
                entry.media_type.as_str(),
                OCI_IMAGE_MEDIA_TYPE | IMAGE_MANIFEST_MEDIA_TYPE
            )
        {
            return Err(invalid("invalid image index"));
        }
        let body = self.metadata(entry)?;
        let manifest: OciImageManifest = serde_json::from_slice(&body)?;
        check_manifest(config, &manifest)?;
        if manifest
            .media_type
            .as_ref()
            .is_some_and(|m| m != &entry.media_type)
        {
            return Err(invalid("inconsistent manifest media type"));
        }
        let cfg = self.metadata(&manifest.config)?;
        let parsed: oci_distribution::config::ConfigFile = serde_json::from_slice(&cfg)?;
        check_platform(&parsed)?;
        for desc in &manifest.layers {
            check_layer(self.read(&blob(&desc.digest)?, desc.size as u64)?, desc)?;
        }
        Ok(CachedManifestFile {
            manifest,
            config: parsed,
            image_id: format!("sha256:{:x}", Sha256::digest(&cfg)),
            manifest_digest: entry.digest.clone(),
            originals: Some(Originals::new(body, cfg)?),
        })
    }

    fn install(&mut self, config: &Config, image: &CachedManifestFile) -> Result<()> {
        let dir = layer_cache_dir(config);
        for desc in &image.manifest.layers {
            let path = blob_path(&dir, &desc.digest);
            if path.exists() {
                check_layer(File::open(path)?, desc)?;
                continue;
            }
            let mut layer = tempfile::NamedTempFile::new_in(&dir)?;
            let mut data = self.read(&blob(&desc.digest)?, desc.size as u64)?;
            if std::io::copy(&mut data, &mut layer)? != desc.size as u64 {
                return Err(invalid("incomplete layer"));
            }
            layer.persist(path).map_err(|e| e.error)?;
        }
        Ok(())
    }
}

pub(in crate::storage) async fn stage(
    lease: ContentLease,
    config: Arc<Config>,
    image_ref: &str,
    file: File,
) -> Result<(String, Option<StagedTree>)> {
    let reference = resolve_ref(&config, image_ref)?;
    let image_ref = image_ref.to_owned();
    let cfg = config.clone();
    let guard = lease.clone();
    let (digest, json) = tokio::task::spawn_blocking(move || -> Result<_> {
        let _guard = guard;
        let mut layout = Layout::open(file)?;
        let image = layout.verify(&cfg)?;
        signature::verify(&cfg, &image_ref, &image.manifest_digest)?;
        layout.install(&cfg, &image)?;
        let json = serde_json::to_vec(&image)?;
        Ok((image.manifest_digest, json))
    })
    .await
    .map_err(|e| Error::Storage(format!("read OCI archive: {e}")))??;
    let pinned = Reference::with_digest(
        reference.registry().into(),
        reference.repository().into(),
        digest,
    );
    crate::storage::atomic_write(&manifest_cache_path(&config, &pinned), &json).await?;
    let cached = load_cached(&config, &pinned)
        .await
        .ok_or_else(|| invalid("incomplete staged image"))?;
    stage_cached(lease, &config, pinned.whole(), cached).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn archive(names: &[&str]) -> File {
        let mut writer = tar::Builder::new(tempfile::tempfile().unwrap());
        for name in names {
            append(&mut writer, name, 2, &b"{}"[..]).unwrap();
        }
        writer.into_inner().unwrap()
    }

    #[test]
    fn reject_duplicate_or_truncated_entries() {
        assert!(Layout::open(archive(&["index.json", "index.json"])).is_err());
        let file = archive(&["oci-layout"]);
        file.set_len(1024).unwrap();
        assert!(Layout::open(file).is_err());
        assert!(Layout::open(archive(&["oci-layout", "index.json"])).is_ok());
    }

    #[test]
    fn reject_links_without_extracting_any_path() {
        let mut writer = tar::Builder::new(tempfile::tempfile().unwrap());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        writer
            .append_link(&mut header, "index.json", "elsewhere")
            .unwrap();
        assert!(Layout::open(writer.into_inner().unwrap()).is_err());
    }

    #[test]
    fn verify_layer_size_and_content_independently() {
        let mut desc = OciDescriptor {
            digest: format!("sha256:{:x}", Sha256::digest(b"first")),
            size: 5,
            ..Default::default()
        };
        check_layer(&b"first"[..], &desc).unwrap();
        assert!(check_layer(&b"other"[..], &desc).is_err());
        desc.size = 4;
        assert!(check_layer(&b"first"[..], &desc).is_err());
    }
}
