//! Opt-in CDI 0.5–0.7 edits for native OCI bundles. Only names come from CRI.
//! Resolve synchronously while preparing the bundle, never on restart.
use crate::core::{config::CdiConfig, Error, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Spec {
    cdi_version: String,
    kind: String,
    devices: Vec<Device>,
    #[serde(default)]
    container_edits: Edits,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Device {
    name: String,
    container_edits: Edits,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct Edits {
    device_nodes: Vec<Node>,
    additional_gids: Option<Vec<u32>>,
    env: Vec<String>,
    mounts: Vec<Mount>,
    hooks: Vec<Hook>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Node {
    path: PathBuf,
    host_path: Option<PathBuf>,
    #[serde(rename = "type")]
    kind: Option<String>,
    major: Option<u32>,
    minor: Option<u32>,
    permissions: Option<String>,
    uid: Option<u32>,
    gid: Option<u32>,
    file_mode: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Mount {
    host_path: PathBuf,
    container_path: PathBuf,
    options: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Hook {
    hook_name: String,
    path: PathBuf,
    args: Vec<String>,
    #[serde(default)]
    env: Vec<String>,
    timeout: Option<u32>,
}

fn invalid(message: &str) -> Error {
    Error::Precondition(format!("CDI: {message}"))
}

fn trusted(meta: &fs::Metadata) -> bool {
    meta.uid() == 0 && meta.mode() & 0o022 == 0
}

fn clean(p: &Path) -> bool {
    p.is_absolute()
        && p.to_str().is_some_and(|s| {
            !s.contains('\0') && s[1..].split('/').all(|v| !matches!(v, "" | "." | ".."))
        })
}

fn trusted_path(path: &Path) -> Result<()> {
    if !clean(path)
        || !path
            .ancestors()
            .all(|p| fs::symlink_metadata(p).is_ok_and(|m| !m.is_symlink() && trusted(&m)))
    {
        return Err(invalid("untrusted directory or hook"));
    }
    Ok(())
}

fn component(s: &str, extra: &str) -> bool {
    !s.is_empty()
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.ends_with(|c: char| c.is_ascii_alphanumeric())
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || extra.contains(c))
}

impl Spec {
    fn valid(&self) -> bool {
        // CDI 0.6 permits dots in class names. Additional GIDs require 0.7.
        let class_chars = match self.cdi_version.as_str() {
            "0.5.0" => "_-",
            "0.6.0" | "0.7.0" => "._-",
            _ => return false,
        };
        let compatible = |e: &Edits| self.cdi_version == "0.7.0" || e.additional_gids.is_none();
        self.kind
            .split_once('/')
            .is_some_and(|(vendor, class)| component(vendor, ".-") && component(class, class_chars))
            && compatible(&self.container_edits)
            && !self.devices.is_empty()
            && self.devices.iter().all(|d| {
                component(&d.name, "._-:")
                    && !d.container_edits.empty()
                    && compatible(&d.container_edits)
            })
    }
}

fn read_specs(cfg: &CdiConfig) -> Result<Vec<Spec>> {
    let mut specs = vec![];
    let mut budget = 8 * 1024 * 1024u64;
    for dir in &cfg.spec_dirs {
        trusted_path(dir)?;
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            let yaml = match path.extension().and_then(|s| s.to_str()) {
                Some("yaml" | "yml") => true,
                Some("json") => false,
                _ => continue,
            };
            let file = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)
                .map_err(|_| invalid("cannot open spec"))?;
            let meta = file.metadata()?;
            if !meta.is_file() || !trusted(&meta) || meta.len() > budget || specs.len() >= 256 {
                return Err(invalid("untrusted or oversized spec"));
            }
            budget -= meta.len();
            let spec: Spec = if yaml {
                serde_yaml_ng::from_reader(file).map_err(|_| invalid("invalid YAML spec"))?
            } else {
                serde_json::from_reader(file).map_err(|_| invalid("invalid JSON spec"))?
            };
            if !spec.valid() {
                return Err(invalid("invalid device spec or unsupported version"));
            }
            specs.push(spec);
        }
    }
    Ok(specs)
}

fn resolve<'a>(specs: &'a [Spec], names: &[String]) -> Result<Vec<&'a Edits>> {
    let mut index = HashMap::new();
    for (i, spec) in specs.iter().enumerate() {
        for d in &spec.devices {
            let name = format!("{}={}", spec.kind, d.name);
            if index.insert(name, (i, &d.container_edits)).is_some() {
                return Err(invalid("ambiguous device name"));
            }
        }
    }
    let mut global = HashSet::new();
    let mut edits = Vec::new();
    for name in names {
        let (i, device) = index
            .remove(name)
            .ok_or_else(|| invalid("unknown or repeated device"))?;
        if global.insert(i) {
            edits.push(&specs[i].container_edits);
        }
        edits.push(device);
    }
    Ok(edits)
}

fn array(value: &mut Value) -> Result<&mut Vec<Value>> {
    if value.is_null() {
        *value = json!([]);
    }
    value
        .as_array_mut()
        .ok_or_else(|| invalid("invalid OCI array"))
}

impl Node {
    fn apply(&self, spec: &mut Value) -> Result<()> {
        let host = self.host_path.as_ref().unwrap_or(&self.path);
        if !clean(host)
            || !clean(&self.path)
            || !host.starts_with("/dev")
            || !self.path.starts_with("/dev")
            || self.path == Path::new("/dev")
        {
            return Err(invalid("invalid device path"));
        }
        let m = fs::metadata(host).map_err(|_| invalid("missing host device"))?;
        let kind = if m.file_type().is_char_device() {
            "c"
        } else if m.file_type().is_block_device() {
            "b"
        } else {
            return Err(invalid("not a device"));
        };
        let major = libc::major(m.rdev());
        let minor = libc::minor(m.rdev());
        let access = self.permissions.as_deref().unwrap_or("rwm");
        let mode = self.file_mode.unwrap_or(m.mode() & 0o777);
        if self.kind.as_ref().is_some_and(|k| k != kind)
            || self.major.is_some_and(|v| v != major)
            || self.minor.is_some_and(|v| v != minor)
            || mode > 0o777
            || access.is_empty()
            || !access.chars().all(|c| "rwm".contains(c))
        {
            return Err(invalid("host device identity or permission mismatch"));
        }
        let path = json!(self.path);
        if array(&mut spec["mounts"])?
            .iter()
            .any(|m| m["destination"] == path)
            || matches!(
                self.path.to_str(),
                Some(
                    "/dev/null"
                        | "/dev/random"
                        | "/dev/urandom"
                        | "/dev/zero"
                        | "/dev/tty"
                        | "/dev/full"
                        | "/dev/console"
                        | "/dev/ptmx"
                )
            )
        {
            return Err(invalid("reserved or mounted device destination"));
        }
        let nodes = array(&mut spec["linux"]["devices"])?;
        if nodes.iter().any(|n| n["path"] == path) {
            return Err(invalid("duplicate device destination"));
        }
        nodes.push(
            json!({"path":path,"type":kind,"major":major,"minor":minor,"fileMode":mode,
            "uid":self.uid.unwrap_or(m.uid()),"gid":self.gid.unwrap_or(m.gid())}),
        );
        array(&mut spec["linux"]["resources"]["devices"])?
            .push(json!({"allow":true,"type":kind,"major":major,"minor":minor,"access":access}));
        Ok(())
    }
}

impl Edits {
    fn empty(&self) -> bool {
        self.device_nodes.is_empty()
            && self.env.is_empty()
            && self.additional_gids.as_ref().is_none_or(Vec::is_empty)
            && self.mounts.is_empty()
            && self.hooks.is_empty()
    }

    fn apply(&self, cfg: &CdiConfig, spec: &mut Value, groups: &mut Vec<u32>) -> Result<()> {
        for node in &self.device_nodes {
            node.apply(spec)?;
        }
        for gid in self.additional_gids.iter().flatten() {
            if *gid != 0 && !groups.contains(gid) {
                groups.push(*gid);
            }
        }
        for item in &self.env {
            let (key, _) = item
                .split_once('=')
                .filter(|(key, _)| !key.is_empty() && !item.contains('\0'))
                .ok_or_else(|| invalid("invalid environment entry"))?;
            let env = array(&mut spec["process"]["env"])?;
            env.retain(|v| {
                v.as_str()
                    .and_then(|s| s.split_once('='))
                    .is_none_or(|(k, _)| k != key)
            });
            env.push(json!(item));
        }
        for m in &self.mounts {
            if !clean(&m.host_path)
                || !clean(&m.container_path)
                || !m.host_path.exists()
                || !m
                    .options
                    .iter()
                    .any(|s| matches!(s.as_str(), "bind" | "rbind"))
                || !m.options.iter().all(|s| {
                    matches!(
                        s.as_str(),
                        "bind"
                            | "rbind"
                            | "ro"
                            | "nosuid"
                            | "nodev"
                            | "noexec"
                            | "rprivate"
                            | "private"
                    )
                })
            {
                return Err(invalid("unsupported or missing bind mount"));
            }
            let destination = json!(m.container_path);
            if array(&mut spec["mounts"])?
                .iter()
                .any(|v| v["destination"] == destination)
                || spec["linux"]["devices"]
                    .as_array()
                    .is_some_and(|nodes| nodes.iter().any(|n| n["path"] == destination))
            {
                return Err(invalid("conflicting mount destination"));
            }
            array(&mut spec["mounts"])?.push(json!({
                "source":m.host_path, "destination":destination, "type":"bind","options":m.options
            }));
        }
        for h in &self.hooks {
            if h.hook_name != "createContainer"
                || !cfg.allowed_hooks.contains(&h.path)
                || h.args.is_empty()
                || h.timeout == Some(0)
            {
                return Err(invalid("unauthorized or unsupported hook"));
            }
            trusted_path(&h.path)?;
            crate::core::config::check_executable(&h.path)
                .map_err(|_| invalid("invalid hook executable"))?;
            array(&mut spec["hooks"]["createContainer"])?.push(
                json!({"path":h.path,"args":h.args,"env":h.env,"timeout":h.timeout.unwrap_or(30)}),
            );
        }
        Ok(())
    }
}

pub(super) fn inject(
    cfg: &CdiConfig,
    names: &[String],
    spec: &mut Value,
    groups: &mut Vec<u32>,
) -> Result<()> {
    // Explicit default-deny also protects siblings without a device allocation.
    spec["linux"]["resources"]["devices"] = json!([{"allow":false,"access":"rwm","type":"a"}]);
    if names.is_empty() {
        return Ok(());
    }
    let specs = read_specs(cfg)?;
    for edits in resolve(&specs, names)? {
        edits.apply(cfg, spec, groups)?;
    }
    spec["process"]["user"]["additionalGids"] = json!(groups);
    Ok(())
}

// Check each selectable device independently without executing any hook,
// creating a device node, or mounting anything.
pub(crate) fn check(cfg: &CdiConfig) -> Result<()> {
    let specs = read_specs(cfg)?;
    resolve(&specs, &[])?;
    if specs.is_empty() {
        return Err(invalid("no specs found"));
    }
    for spec in &specs {
        let mut global = json!({});
        let mut groups = Vec::new();
        spec.container_edits.apply(cfg, &mut global, &mut groups)?;
        for device in &spec.devices {
            device
                .container_edits
                .apply(cfg, &mut global.clone(), &mut groups.clone())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_global_edits_once_and_select_only_requested_devices() {
        let specs: Vec<Spec> = serde_json::from_value(json!([{
            "cdiVersion":"0.7.0", "kind":"test.example/accel",
            "containerEdits":{"env":["MODE=all"],"additionalGids":[0,55]},
            "devices":[
                {"name":"a","containerEdits":{"env":["MODE=selected"]}},
                {"name":"b","containerEdits":{"additionalGids":[55,66]}},
                {"name":"c","containerEdits":{"env":["SECRET=unselected"]}}
            ]
        }]))
        .unwrap();
        let names = ["test.example/accel=a".into(), "test.example/accel=b".into()];
        let edits = resolve(&specs, &names).unwrap();
        assert_eq!(edits.len(), 3);
        let mut spec = json!({"process":{"env":["OTHER=1","MODE=image"]}});
        let mut groups = vec![];
        for e in edits {
            e.apply(
                &CdiConfig {
                    spec_dirs: vec![],
                    allowed_hooks: vec![],
                },
                &mut spec,
                &mut groups,
            )
            .unwrap();
        }
        assert_eq!(groups, [55, 66]);
        assert_eq!(spec["process"]["env"], json!(["OTHER=1", "MODE=selected"]));
        assert!(resolve(&specs, &[names[0].clone(), names[0].clone()]).is_err());
        assert!(resolve(&specs, &["test.example/accel=absent".into()]).is_err());
    }

    #[test]
    fn honor_cdi_version_boundaries() {
        for (version, basic, dotted, groups) in [
            ("0.4.0", false, false, false),
            ("0.5.0", true, false, false),
            ("0.6.0", true, true, false),
            ("0.7.0", true, true, true),
            ("0.8.0", false, false, false),
        ] {
            let mut data = json!({
                "cdiVersion":version, "kind":"nvidia.com/gpu",
                "devices":[{"name":"0","containerEdits":{"deviceNodes":[{"path":"/dev/nvidia0"}]}}]
            });
            let valid = |v: &Value| serde_json::from_value::<Spec>(v.clone()).unwrap().valid();
            assert_eq!(valid(&data), basic);
            data["kind"] = json!("test.example/gpu.accel");
            assert_eq!(valid(&data), dotted);
            data["kind"] = json!("test.example/gpu");
            data["containerEdits"] = json!({"additionalGids":[55]});
            assert_eq!(valid(&data), groups);
            data["containerEdits"] = json!({});
            data["devices"][0]["containerEdits"]["additionalGids"] = json!([55]);
            assert_eq!(valid(&data), groups);
        }
    }

    #[test]
    fn disallow_unrecognized_edits_and_noncanonical_paths() {
        assert!(serde_json::from_value::<Edits>(json!({"capabilities":["x"]})).is_err());
        for p in ["relative", "/", "/a/../b", "/a/./b", "/a//b", "/a/"] {
            assert!(!clean(Path::new(p)));
        }
        let mut spec = json!({"mounts":[{"destination":"/dev/x"}]});
        let node: Node =
            serde_json::from_value(json!({"path":"/dev/x","hostPath":"/dev/null"})).unwrap();
        assert!(node.apply(&mut spec).is_err());
    }
}
