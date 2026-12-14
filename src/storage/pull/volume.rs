//! Private image sources live alongside rootfs and follow bundle cleanup,
//! including failed creates. Removing an image cannot invalidate an OCI spec.
use super::{load_cached, resolve_ref};
use crate::core::{Config, Error, Result};
use crate::sandbox::VolumeMount;
use pathrs::{flags::OpenFlags, Root};
use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};

pub(crate) async fn prepare(
    config: &Config,
    bundle: &Path,
    volumes: &mut [VolumeMount],
) -> Result<()> {
    let mut roots = HashMap::new();
    for (slot, volume) in volumes.iter_mut().enumerate() {
        let Some(image) = &volume.image else { continue };
        let root = match roots.entry(&image.manifest) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                let reference = resolve_ref(config, &image.manifest)?;
                let cached = load_cached(config, &reference)
                    .await
                    .filter(|c| {
                        c.image_id == image.image_id && c.manifest.config.digest == image.image_id
                    })
                    .ok_or_else(|| {
                        Error::Image(format!(
                            "missing or mismatched volume image {}",
                            image.image_id
                        ))
                    })?;
                super::signature::admit(config, &image.manifest, &cached.manifest_digest).await?;
                cached.check_limit(config).await?;
                let root = bundle.join(format!("image-volume-{slot}"));
                let image_dir = config.storage.image_dir.clone();
                let root = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
                    std::fs::create_dir(&root)?;
                    cached.unpack(&root, &image_dir)?;
                    Ok(std::fs::canonicalize(root)?)
                })
                .await
                .map_err(|e| Error::Runtime(format!("unpack image volume: {e}")))??;
                e.insert(root)
            }
        };
        volume.host_path = source(root, &image.sub_path)?;
    }
    Ok(())
}

// Resolve links with image-root semantics, never against the host. Only the
// daemon owns this tree between resolution and the OCI runtime's bind mount.
fn source(root: &Path, sub: &str) -> Result<PathBuf> {
    if sub.is_empty() {
        return Ok(root.to_owned());
    }
    let invalid = || Error::Config(format!("invalid or missing image volume subPath {sub:?}"));
    let file = Root::open(root)?
        .open_subpath(sub, OpenFlags::O_PATH)
        .map_err(|_| invalid())?;
    let metadata = file.metadata()?;
    let path = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
    if !(metadata.is_dir() || metadata.is_file())
        || !path.starts_with(root)
        || path.to_str().is_none()
    {
        return Err(invalid());
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn volume_links_are_resolved_inside_the_image() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("image");
        std::fs::create_dir_all(root.join("etc")).unwrap();
        std::fs::write(root.join("etc/passwd"), "image").unwrap();
        symlink("/etc", root.join("accounts")).unwrap();
        assert_eq!(
            source(&root, "accounts/passwd").unwrap(),
            root.join("etc/passwd")
        );

        std::fs::write(temp.path().join("outside"), "host").unwrap();
        symlink("../outside", root.join("escape")).unwrap();
        assert!(source(&root, "escape").is_err());
        symlink(temp.path(), root.join("absolute")).unwrap();
        assert!(source(&root, "absolute/outside").is_err());
        std::os::unix::net::UnixListener::bind(root.join("sock")).unwrap();
        assert!(source(&root, "sock").is_err());
    }
}
