//! The writable NRI subset is exactly the four scalar CRI resize controls.
use super::api;
use crate::{
    core::{Error, Result},
    sandbox::ResourceLimits,
};

fn invalid() -> Error {
    Error::Config("invalid or unsupported NRI resource adjustment".into())
}

pub(super) fn encode(r: &ResourceLimits) -> api::LinuxResources {
    let mut limits = api::LinuxResources::default();
    if r.memory_limit_in_bytes != 0 {
        limits
            .memory
            .get_or_insert_default()
            .limit
            .get_or_insert_default()
            .value = r.memory_limit_in_bytes;
    }
    let mut cpu = api::LinuxCpu::default();
    if r.cpu_period > 0 {
        cpu.period.get_or_insert_default().value = r.cpu_period as u64;
    }
    if r.cpu_shares > 0 {
        cpu.shares.get_or_insert_default().value = r.cpu_shares as u64;
    }
    if r.cpu_quota != 0 {
        cpu.quota.get_or_insert_default().value = r.cpu_quota;
    }
    if cpu != Default::default() {
        limits.cpu = Some(cpu);
    }
    limits
}

// Require a lossless round trip. Explicit zero is not a CRI patch, and
// silently dropping e.g. a device, cpuset or unified edit is not admission.
fn decode(limits: &api::LinuxResources) -> Result<ResourceLimits> {
    let cpu = limits.cpu.as_ref();
    let patch = ResourceLimits {
        memory_limit_in_bytes: limits
            .memory
            .as_ref()
            .and_then(|m| m.limit.as_ref())
            .map_or(0, |v| v.value),
        cpu_quota: cpu.and_then(|c| c.quota.as_ref()).map_or(0, |v| v.value),
        cpu_period: cpu
            .and_then(|c| c.period.as_ref())
            .map_or(0, |v| v.value as i64),
        cpu_shares: cpu
            .and_then(|c| c.shares.as_ref())
            .map_or(0, |v| v.value as i64),
        ..Default::default()
    };
    if patch.is_empty() || &encode(&patch) != limits {
        return Err(invalid());
    }
    ResourceLimits::default().with_resize(&patch)
}

pub(super) fn update(u: &api::ContainerUpdate) -> Result<ResourceLimits> {
    decode(
        u.linux
            .as_ref()
            .and_then(|l| l.resources.as_ref())
            .ok_or_else(invalid)?,
    )
}

pub(super) fn adjustment(
    mut reply: api::CreateContainerResponse,
    claimed: &mut ResourceLimits,
) -> Result<()> {
    if !reply.update.is_empty() || !reply.evict.is_empty() {
        return Err(invalid());
    }
    let Some(mut adjust) = reply.adjust.take() else {
        return Ok(());
    };
    let mut linux = adjust.linux.take().ok_or_else(invalid)?;
    let limits = linux.resources.take().ok_or_else(invalid)?;
    if adjust != Default::default() || linux != Default::default() {
        return Err(invalid());
    }
    claim(claimed, decode(&limits)?)
}

pub(super) fn claim(claimed: &mut ResourceLimits, patch: ResourceLimits) -> Result<()> {
    for (existing, new) in [
        (claimed.memory_limit_in_bytes, patch.memory_limit_in_bytes),
        (claimed.cpu_period, patch.cpu_period),
        (claimed.cpu_quota, patch.cpu_quota),
        (claimed.cpu_shares, patch.cpu_shares),
    ] {
        if existing != 0 && new != 0 {
            return Err(Error::Config("conflicting NRI resource adjustments".into()));
        }
    }
    *claimed = claimed.with_resize(&patch)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches_must_be_lossless_and_valid() {
        let r = ResourceLimits {
            cpu_quota: -1,
            cpu_period: 100000,
            cpu_shares: 1024,
            memory_limit_in_bytes: -1,
            ..Default::default()
        };
        let mut wire = encode(&r);
        assert_eq!(decode(&wire).unwrap(), r);
        wire.unified.insert("memory.max".into(), "1".into());
        assert!(decode(&wire).is_err());
        wire.unified.clear();
        for n in [0, 1, 1000001, u64::MAX] {
            wire.cpu.as_mut().unwrap().period.as_mut().unwrap().value = n;
            assert!(decode(&wire).is_err());
        }
    }

    #[test]
    fn reject_partial_and_conflicting_adjustments() {
        let r = ResourceLimits {
            cpu_shares: 256,
            ..Default::default()
        };
        let mut reply = api::CreateContainerResponse::default();
        reply
            .adjust
            .get_or_insert_default()
            .linux
            .get_or_insert_default()
            .resources = Some(encode(&r));
        let mut claimed = ResourceLimits::default();
        adjustment(reply.clone(), &mut claimed).unwrap();
        assert_eq!(claimed, r);
        assert!(adjustment(reply.clone(), &mut claimed).is_err());
        reply.adjust.as_mut().unwrap().args.push("other".into());
        assert!(adjustment(reply, &mut ResourceLimits::default()).is_err());
    }
}
