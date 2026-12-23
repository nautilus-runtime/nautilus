//! Detached workspace snapshots. A POSIX tar followed by one integrity block.
//! Do not let tar create files, links or special nodes on the daemon's behalf.
use crate::{Error, Result};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path};

pub(crate) const MAX_BYTES: u64 = 4 << 30;
const MAX_ENTRIES: usize = 100_000;
const MAGIC: &[u8; 8] = b"NTWS0001";

fn invalid(reason: &str) -> Error {
    Error::Config(format!("workspace snapshot: {reason}"))
}

fn trailer(file: &mut File, length: u64) -> Result<[u8; 512]> {
    let mut hash = Sha256::new();
    file.rewind()?;
    if io::copy(&mut file.take(length), &mut hash)? != length {
        return Err(invalid("truncated data"));
    }
    let mut block = [0; 512];
    block[..8].copy_from_slice(MAGIC);
    block[8..40].copy_from_slice(&hash.finalize());
    Ok(block)
}

// Local clones and portable archives accept exactly the same detached trees.
fn walk(
    source: &Path,
    mut visit: impl FnMut(&tar::Header, Option<File>) -> Result<()>,
) -> Result<u64> {
    super::snapshot::check_unmounted(source)?;
    let mut stack = vec![(source.to_owned(), std::path::PathBuf::from("tree"))];
    let mut left = MAX_BYTES - 1536;
    let mut count = 1;
    while let Some((path, name)) = stack.pop() {
        let m = path.symlink_metadata()?;
        let mut h = tar::Header::new_ustar();
        h.set_path(&name)?;
        h.set_uid(m.uid() as u64);
        h.set_gid(m.gid() as u64);
        h.set_mtime(m.mtime().max(0) as u64);
        h.set_mode(m.mode() & 0o777);
        let size = if m.is_file() { m.len() } else { 0 };
        if size > left || size.next_multiple_of(512) + 512 > left {
            return Err(invalid("size limit exceeded"));
        }
        left -= size.next_multiple_of(512) + 512;
        h.set_size(size);
        if m.is_dir() {
            h.set_entry_type(tar::EntryType::Directory);
            h.set_cksum();
            visit(&h, None)?;
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                count += 1;
                if count > MAX_ENTRIES {
                    return Err(invalid("too many entries"));
                }
                stack.push((entry.path(), name.join(entry.file_name())));
            }
        } else if m.is_file() && m.nlink() == 1 {
            h.set_entry_type(tar::EntryType::Regular);
            h.set_cksum();
            let source = File::options()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            visit(&h, Some(source))?;
        } else {
            return Err(invalid("links and special files are unsupported"));
        }
    }
    Ok(MAX_BYTES - 512 - left)
}

pub(crate) fn clone_tree(source: &Path, target: &Path) -> Result<()> {
    let mut dirs = Vec::new();
    walk(source, |h, input| {
        let name = h.path()?;
        let path = target.join(
            name.strip_prefix("tree")
                .map_err(|_| invalid("invalid root"))?,
        );
        let (uid, gid, mode, mtime) = attributes(h)?;
        if let Some(input) = input {
            let mut output = File::create_new(&path)?;
            let size = h.size()?;
            if io::copy(&mut input.take(size), &mut output)? != size {
                return Err(invalid("short file"));
            }
            metadata(&path, uid, gid, mode, mtime)?;
        } else {
            fs::create_dir(&path)?;
            dirs.push((path, uid, gid, mode, mtime));
        }
        Ok(())
    })?;
    for (path, uid, gid, mode, mtime) in dirs.into_iter().rev() {
        metadata(&path, uid, gid, mode, mtime)?;
    }
    Ok(())
}

pub(crate) fn pack(source: &Path, mut file: File) -> Result<File> {
    let mut builder = tar::Builder::new(&mut file);
    let expected = walk(source, |h, input| {
        if let Some(input) = input {
            builder.append(h, input.take(h.size()?))?;
        } else {
            builder.append(h, io::empty())?;
        }
        Ok(())
    })?;
    builder.into_inner()?;
    let size = file.stream_position()?;
    if size != expected {
        return Err(invalid("file size changed"));
    }
    let block = trailer(&mut file, size)?;
    file.write_all(&block)?;
    file.rewind()?;
    Ok(file)
}

pub(crate) fn unpack(mut file: File, target: &Path) -> Result<()> {
    let length = file.metadata()?.len();
    if !(2048..=MAX_BYTES).contains(&length) || length % 512 != 0 {
        return Err(invalid("invalid size"));
    }
    let end = length - 512;
    let expected = trailer(&mut file, end)?;
    let mut block = [0; 512];
    file.read_exact(&mut block)?;
    if expected != block {
        return Err(invalid("checksum mismatch"));
    }
    file.rewind()?;
    let mut dirs = Vec::new();
    let mut used = 0;
    let mut archive = tar::Archive::new((&mut file).take(end));
    for (idx, entry) in archive.entries()?.raw(true).enumerate() {
        let mut entry = entry?;
        let h = entry.header();
        let name = h.path()?;
        let path = name
            .strip_prefix("tree")
            .map_err(|_| invalid("invalid root"))?;
        let is_dir = h.entry_type() == tar::EntryType::Directory;
        if idx >= MAX_ENTRIES
            || h.as_ustar().is_none()
            || (idx == 0 && (!is_dir || !path.as_os_str().is_empty()))
            || path
                .components()
                .any(|c| !matches!(c, Component::Normal(_)))
            || h.link_name()?.is_some()
            || entry.size() > end - 1024
            || (is_dir && entry.size() != 0)
            || (!is_dir && h.entry_type() != tar::EntryType::Regular)
        {
            return Err(invalid("invalid entry"));
        }
        used += 512 + entry.size().next_multiple_of(512);
        if used > end - 1024 {
            return Err(invalid("truncated entry"));
        }
        let dest = target.join(path);
        let (uid, gid, mode, mtime) = attributes(h)?;
        if is_dir {
            fs::create_dir(&dest)?;
            dirs.push((dest, uid, gid, mode, mtime));
        } else {
            let mut output = File::create_new(&dest)?;
            if io::copy(&mut entry, &mut output)? != entry.size() {
                return Err(invalid("short file"));
            }
            metadata(&dest, uid, gid, mode, mtime)?;
        }
    }
    if used == 0 || used + 1024 != end {
        return Err(invalid("invalid end marker"));
    }
    file.seek(SeekFrom::Start(used))?;
    let mut padding = [0; 1024];
    file.read_exact(&mut padding)?;
    if padding != [0; 1024] {
        return Err(invalid("trailing data"));
    }
    for (dest, uid, gid, mode, mtime) in dirs.into_iter().rev() {
        metadata(&dest, uid, gid, mode, mtime)?;
    }
    Ok(())
}

fn attributes(h: &tar::Header) -> Result<(u32, u32, u32, std::time::SystemTime)> {
    let uid = u32::try_from(h.uid()?).map_err(|_| invalid("uid"))?;
    let gid = u32::try_from(h.gid()?).map_err(|_| invalid("gid"))?;
    if uid == u32::MAX || gid == u32::MAX {
        return Err(invalid("invalid ownership"));
    }
    let mode = h.mode()? & 0o777;
    let mtime = std::time::UNIX_EPOCH
        .checked_add(std::time::Duration::from_secs(h.mtime()?))
        .ok_or_else(|| invalid("mtime"))?;
    Ok((uid, gid, mode, mtime))
}

fn metadata(
    path: &Path,
    uid: u32,
    gid: u32,
    mode: u32,
    mtime: std::time::SystemTime,
) -> Result<()> {
    let f = File::open(path)?;
    std::os::unix::fs::chown(path, Some(uid), Some(gid))?;
    f.set_permissions(fs::Permissions::from_mode(mode))?;
    f.set_modified(mtime)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_clone_is_independent_and_obeys_snapshot_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        fs::create_dir_all(source.join("dir")).unwrap();
        let file = source.join("dir/x");
        fs::write(&file, [42; 513]).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        let out = tmp.path().join("copy");
        clone_tree(&source, &out).unwrap();
        let copy = out.join("dir/x");
        assert_eq!(fs::metadata(&copy).unwrap().mode() & 0o777, 0o640);
        assert_eq!(fs::read(&copy).unwrap(), [42; 513]);
        fs::write(copy, b"changed").unwrap();
        assert_eq!(fs::read(&file).unwrap(), [42; 513]);
        fs::hard_link(&file, source.join("hard")).unwrap();
        assert!(clone_tree(&source, &tmp.path().join("hard")).is_err());
        fs::remove_file(source.join("hard")).unwrap();
        std::os::unix::fs::symlink("/outside", source.join("link")).unwrap();
        assert!(clone_tree(&source, &tmp.path().join("link")).is_err());
        fs::remove_file(source.join("link")).unwrap();
        File::create(file).unwrap().set_len(MAX_BYTES).unwrap();
        assert!(clone_tree(&source, &tmp.path().join("large")).is_err());
    }

    #[test]
    fn detached_roundtrip_and_reject_links() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("source");
        fs::create_dir_all(source.join("dir")).unwrap();
        fs::write(source.join("dir/x"), [42; 513]).unwrap();
        let out = tmp.path().join("out");
        unpack(pack(&source, tempfile::tempfile().unwrap()).unwrap(), &out).unwrap();
        assert_eq!(fs::read(out.join("dir/x")).unwrap(), [42; 513]);
        std::os::unix::fs::symlink("/outside", source.join("link")).unwrap();
        assert!(pack(&source, tempfile::tempfile().unwrap()).is_err());
    }

    #[test]
    fn valid_checksum_does_not_authorize_links_or_parent_paths() {
        for link in [true, false] {
            let tmp = tempfile::tempdir().unwrap();
            let mut b = tar::Builder::new(tempfile::tempfile().unwrap());
            let mut h = tar::Header::new_ustar();
            h.set_path("tree").unwrap();
            h.set_entry_type(tar::EntryType::Directory);
            h.set_size(0);
            h.set_mode(0o755);
            h.set_uid(0);
            h.set_gid(0);
            h.set_mtime(0);
            h.set_cksum();
            b.append(&h, io::empty()).unwrap();
            if link {
                h.set_entry_type(tar::EntryType::Symlink);
                h.set_path("tree/link").unwrap();
                h.set_link_name("../outside").unwrap();
            } else {
                h.set_entry_type(tar::EntryType::Regular);
                let name = b"tree/../outside";
                h.as_mut_bytes()[..name.len()].copy_from_slice(name);
            }
            h.set_cksum();
            b.append(&h, io::empty()).unwrap();
            let mut f = b.into_inner().unwrap();
            let len = f.stream_position().unwrap();
            let block = trailer(&mut f, len).unwrap();
            f.write_all(&block).unwrap();
            assert!(matches!(
                unpack(f, &tmp.path().join("target")),
                Err(Error::Config(_))
            ));
            assert!(!tmp.path().join("outside").exists());
            assert!(!tmp.path().join("target/link").is_symlink());
        }
    }
}
