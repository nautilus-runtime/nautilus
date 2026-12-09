//! Linux project quotas for native OCI OverlayFS upper and work directories.
use crate::core::{Error, Result};
use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::Mutex;

const PROJECT_QUOTA: u32 = 2;
const GET_NEXT_QUOTA: u32 = 0x800009;
const GET_QUOTA_STATE: u32 = (b'X' as u32) << 8 | 8;
const PROJECT_QUOTA_ENFORCED: u16 = 1 << 5;
const PROJECT_INHERIT: u32 = 0x200;
const FIRST_PROJECT: u32 = 0x4e41_0000;
const LAST_PROJECT: u32 = 0x4e41_ffff;

// A create owns both directories before mounting the overlay or returning its ID.
static ALLOCATION: Mutex<()> = Mutex::new(());

#[repr(C)]
#[derive(Default)]
struct FileAttributes {
    flags: u32,
    extent_size: u32,
    extents: u32,
    project: u32,
    cow_extent_size: u32,
    padding: [u8; 8],
}

#[repr(C)]
#[derive(Default)]
struct NextQuota {
    block_hard_limit: u64,
    block_soft_limit: u64,
    used_bytes: u64,
    inode_hard_limit: u64,
    inode_soft_limit: u64,
    used_inodes: u64,
    block_time: u64,
    inode_time: u64,
    valid: u32,
    id: u32,
}

// Linux uapi struct fs_quota_statv, version 1. Only qs_flags is consumed.
#[repr(C, align(8))]
struct QuotaState {
    version: u8,
    pad: u8,
    flags: u16,
    unused: [u8; 156],
}

nix::ioctl_read!(get_attributes, b'X', 31, FileAttributes);
nix::ioctl_write_ptr!(set_attributes, b'X', 32, FileAttributes);

fn control<T>(directory: &File, command: u32, id: u32, data: &mut T) -> io::Result<()> {
    let command = (command << 8) | PROJECT_QUOTA;
    // The file descriptor selects the exact mount. Each caller passes the Linux
    // UAPI structure for its command and keeps it alive for the entire syscall.
    let result = unsafe {
        libc::syscall(
            libc::SYS_quotactl_fd,
            directory.as_raw_fd(),
            command,
            id,
            data as *mut T,
        )
    };
    if result == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn available_project(directory: &File) -> io::Result<u32> {
    for candidate in FIRST_PROJECT..=LAST_PROJECT {
        let mut quota = NextQuota::default();
        match control(directory, GET_NEXT_QUOTA, candidate, &mut quota) {
            Ok(())
                if quota.id != candidate || (quota.used_inodes == 0 && quota.used_bytes == 0) =>
            {
                return Ok(candidate);
            }
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(libc::ENOENT) => return Ok(candidate),
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("no free Nautilus project quota IDs"))
}

fn assign(directory: &File, project: u32) -> io::Result<()> {
    let mut attrs = FileAttributes::default();
    // The ioctls read and write this directory's fsxattr, preserving other flags.
    unsafe { get_attributes(directory.as_raw_fd(), &mut attrs) }.map_err(io::Error::from)?;
    if attrs.project != 0 {
        return Err(io::Error::other("bundle inherited an existing project ID"));
    }
    attrs.flags |= PROJECT_INHERIT;
    attrs.project = project;
    unsafe { set_attributes(directory.as_raw_fd(), &attrs) }.map_err(io::Error::from)?;
    Ok(())
}

fn configure(upper: &Path, work: &Path, bytes: u64) -> io::Result<()> {
    let upper = File::open(upper)?;
    let work = File::open(work)?;
    let mut state = QuotaState {
        version: 1,
        pad: 0,
        flags: 0,
        unused: [0; 156],
    };
    control(&upper, GET_QUOTA_STATE, 0, &mut state)?;
    if state.flags & PROJECT_QUOTA_ENFORCED == 0 {
        return Err(io::Error::other("project quota enforcement is disabled"));
    }

    let _allocation = ALLOCATION.lock().unwrap();
    let project = available_project(&upper)?;
    // GETNEXTQUOTA can safely reuse this ID only once both inodes and all
    // their descendants have been freed by the normal bundle removal.
    // Replace a retired project's limit before charging the new directories.
    // SAFETY: the repr(C) UAPI struct contains only integer fields.
    let mut limit: libc::dqblk = unsafe { std::mem::zeroed() };
    limit.dqb_bhardlimit = bytes / 1024;
    limit.dqb_valid = libc::QIF_BLIMITS;
    control(&upper, libc::Q_SETQUOTA as u32, project, &mut limit)?;
    assign(&upper, project)?;
    assign(&work, project)
}

pub(super) fn apply(bundle: &Path, bytes: u64) -> Result<()> {
    configure(&bundle.join("upper"), &bundle.join("work"), bytes).map_err(|error| {
        let description = match error.raw_os_error() {
            Some(libc::ENOSYS | libc::ENOTTY | libc::EOPNOTSUPP) => {
                "project quotas on this mount or kernel are unavailable"
            }
            _ => "project quota setup failed",
        };
        Error::Precondition(format!("writable layer quota: {description}: {error}"))
    })
}
