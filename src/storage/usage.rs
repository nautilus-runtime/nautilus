//! Physical usage of the image cache and immutable snapshots. Count a
//! hard-linked inode only once, including snapshot pins in live bundles.
use super::snapshot::STORE;
use std::collections::HashSet;
use std::fs::{self, File};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Usage {
    pub bytes: u64,
    pub inodes: u64,
}

#[derive(Debug)]
pub(crate) struct Sample {
    pub path: PathBuf,
    pub usage: Option<Usage>,
}

#[derive(Debug)]
pub(crate) struct Report {
    pub started: Instant,
    pub timestamp: i64,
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

struct Directory {
    _file: File,
    entries: fs::ReadDir,
}

impl Directory {
    fn new(file: File) -> Option<Self> {
        let entries = fs::read_dir(format!("/proc/self/fd/{}", file.as_raw_fd())).ok()?;
        Some(Self {
            _file: file,
            entries,
        })
    }
}

impl Scan {
    fn charge(&mut self, meta: &fs::Metadata, usage: &mut Usage) -> Option<bool> {
        // Single-link files cannot be duplicated by hard links. Bound the
        // working set primarily by directory and multi-link inode counts.
        if (meta.is_dir() || meta.nlink() > 1) && !self.seen.insert((meta.dev(), meta.ino())) {
            return Some(false);
        }
        usage.bytes = usage.bytes.checked_add(meta.blocks().checked_mul(512)?)?;
        usage.inodes = usage.inodes.checked_add(1)?;
        Some(true)
    }

    // Pin each ancestor while iterating it. Do not follow a symlink or
    // return a partial count when a directory disappears during a scan.
    fn walk(&mut self, file: File, skip: Option<(u64, u64)>) -> Option<Usage> {
        let mut usage = Usage::default();
        let meta = file.metadata().ok()?;
        if !self.charge(&meta, &mut usage)? {
            return Some(usage);
        }
        let mut stack = vec![Directory::new(file)?];
        while let Some(dir) = stack.last_mut() {
            if Instant::now() >= self.deadline {
                return None;
            }
            let Some(entry) = dir.entries.next() else {
                stack.pop();
                continue;
            };
            let entry = entry.ok()?;
            let m = entry.metadata().ok()?;
            if m.dev() != meta.dev()
                || skip == Some((m.dev(), m.ino()))
                || !self.charge(&m, &mut usage)?
            {
                continue;
            }
            if m.is_dir() {
                let child = open(&entry.path()).ok()?;
                let actual = child.metadata().ok()?;
                if (actual.dev(), actual.ino()) != (m.dev(), m.ino()) {
                    return None;
                }
                stack.push(Directory::new(child)?);
            }
        }
        Some(usage)
    }
}

pub(crate) fn measure(images: PathBuf, containers: PathBuf, deadline: Instant) -> Report {
    let started = Instant::now();
    let timestamp = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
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
        started,
        timestamp,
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
