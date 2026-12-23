//! Physical usage of the image cache and immutable snapshots. Count a
//! hard-linked inode only once, including snapshot pins in live bundles.
use super::snapshot::STORE;
use nix::dir::Dir;
use nix::fcntl::{AtFlags, OFlag};
use nix::sys::stat::{fstat, fstatat, FileStat, Mode};
use std::collections::HashSet;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Usage {
    pub bytes: u64,
    pub inodes: u64,
}

pub(crate) struct Sample {
    pub path: PathBuf,
    pub usage: Option<Usage>,
}

pub(crate) struct Report {
    pub images: Vec<Sample>,
    pub containers: Vec<Sample>,
}

struct Scan {
    deadline: Instant,
    seen: HashSet<(u64, u64)>,
}

fn open(path: &Path) -> std::io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

impl Scan {
    fn charge(&mut self, meta: &FileStat, usage: &mut Usage) -> Option<bool> {
        // Single-link files cannot be duplicated by hard links. Bound the
        // working set primarily by directory and multi-link inode counts.
        if (meta.st_mode & libc::S_IFMT == libc::S_IFDIR || meta.st_nlink > 1)
            && !self.seen.insert((meta.st_dev, meta.st_ino))
        {
            return Some(false);
        }
        usage.bytes = usage
            .bytes
            .checked_add(u64::try_from(meta.st_blocks).ok()?.checked_mul(512)?)?;
        usage.inodes = usage.inodes.checked_add(1)?;
        Some(true)
    }

    // Pin each ancestor while iterating it. Do not follow a symlink or
    // return a partial count when a directory disappears during a scan.
    fn walk(&mut self, file: File, skip: Option<(u64, u64)>) -> Option<Usage> {
        let mut usage = Usage::default();
        let meta = fstat(file.as_raw_fd()).ok()?;
        if !self.charge(&meta, &mut usage)? {
            return Some(usage);
        }
        let mut stack = vec![Dir::from(file).ok()?.into_iter()];
        while let Some(dir) = stack.last_mut() {
            if Instant::now() >= self.deadline {
                return None;
            }
            let Some(entry) = dir.next() else {
                stack.pop();
                continue;
            };
            let entry = entry.ok()?;
            let name = entry.file_name();
            if matches!(name.to_bytes(), b"." | b"..") {
                continue;
            }
            let m = fstatat(dir.as_raw_fd(), name, AtFlags::AT_SYMLINK_NOFOLLOW).ok()?;
            if m.st_dev != meta.st_dev
                || skip == Some((m.st_dev, m.st_ino))
                || !self.charge(&m, &mut usage)?
            {
                continue;
            }
            if m.st_mode & libc::S_IFMT == libc::S_IFDIR {
                let child = Dir::openat(
                    dir.as_raw_fd(),
                    name,
                    OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
                    Mode::empty(),
                )
                .ok()?;
                let actual = fstat(child.as_raw_fd()).ok()?;
                if (actual.st_dev, actual.st_ino) != (m.st_dev, m.st_ino) {
                    return None;
                }
                stack.push(child.into_iter());
            }
        }
        Some(usage)
    }
}

pub(crate) fn measure(images: PathBuf, containers: PathBuf, deadline: Instant) -> Report {
    let mut scan = Scan {
        deadline,
        seen: HashSet::new(),
    };
    let image_root = open(&images).ok();
    let image_dev = image_root
        .as_ref()
        .and_then(|f| f.metadata().ok())
        .map(|m| m.dev());
    let container_root = open(&containers).ok();
    let container_id = container_root
        .as_ref()
        .and_then(|f| f.metadata().ok())
        .map(|m| (m.dev(), m.ino()));
    let usage = image_root.and_then(|root| scan.walk(root, container_id));
    let mut report = Report {
        images: vec![Sample {
            path: images,
            usage,
        }],
        containers: vec![],
    };
    // Snapshot trees live next to bundles even when the compressed cache
    // lives on another device. Attribute them to the correct image FS.
    let snapshots = containers.join(STORE);
    match open(&snapshots) {
        Ok(root) => {
            let device = root.metadata().ok().map(|m| m.dev());
            let trees = scan.walk(root, None);
            if image_dev.is_some() && device == image_dev {
                report.images[0].usage = usage.zip(trees).and_then(|(cache, trees)| {
                    Some(Usage {
                        bytes: cache.bytes.checked_add(trees.bytes)?,
                        inodes: cache.inodes.checked_add(trees.inodes)?,
                    })
                });
            } else {
                report.images.push(Sample {
                    path: snapshots,
                    usage: trees,
                });
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
        Err(_) => report.images.push(Sample {
            path: snapshots,
            usage: None,
        }),
    }
    // On a shared filesystem CRI allows omitting container_filesystems.
    if matches!((image_dev, container_id), (Some(a), Some((b,_))) if a != b) {
        let usage = container_root.and_then(|root| scan.walk(root, None));
        report.containers.push(Sample {
            path: containers,
            usage,
        });
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::Duration;

    #[test]
    fn shared_device_counts_physical_blocks_once() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("images");
        let bundles = tmp.path().join("containers");
        let trees = bundles.join(STORE);
        fs::create_dir(&cache).unwrap();
        fs::create_dir_all(&trees).unwrap();
        let sparse = cache.join("sparse");
        File::create(&sparse).unwrap().set_len(1 << 30).unwrap();
        fs::hard_link(&sparse, trees.join("alias")).unwrap();
        let link = trees.join("link");
        std::os::unix::fs::symlink(tmp.path(), &link).unwrap();
        let pin = trees.join("pin");
        fs::write(&pin, b"pinned").unwrap();
        fs::hard_link(&pin, bundles.join("snapshot.v1")).unwrap();
        let report = measure(
            cache.clone(),
            bundles,
            Instant::now() + Duration::from_secs(5),
        );
        assert_eq!(report.images.len(), 1);
        assert!(report.containers.is_empty());
        let usage = report.images[0].usage.unwrap();
        assert_eq!(usage.inodes, 5);
        let blocks: u64 = [cache, trees, sparse, link, pin]
            .iter()
            .map(|p| p.symlink_metadata().unwrap().blocks())
            .sum();
        assert_eq!(usage.bytes, blocks * 512);
    }

    #[test]
    fn nested_directories_and_non_utf8_names_count_once() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("images");
        let dir = root.join("nested");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(std::ffi::OsStr::from_bytes(b"\xff")), b"file").unwrap();
        std::os::unix::fs::symlink(&root, dir.join("cycle")).unwrap();
        let report = measure(
            root,
            tmp.path().join("other"),
            Instant::now() + Duration::from_secs(5),
        );
        assert_eq!(report.images[0].usage.unwrap().inodes, 4);
    }

    #[test]
    fn missing_and_expired_samples_do_not_fabricate_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("images");
        let bundles = tmp.path().join("containers");
        let missing = measure(
            cache.clone(),
            bundles.clone(),
            Instant::now() + Duration::from_secs(5),
        );
        assert!(missing.images[0].usage.is_none());
        fs::create_dir(&cache).unwrap();
        let expired = measure(cache, bundles, Instant::now());
        assert!(expired.images[0].usage.is_none());
    }
}
