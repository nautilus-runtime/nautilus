//! Read-only startup diagnostics. Build a typed allowlist for output so new
//! credentials, URLs, free-form strings and parser messages stay private.
use crate::{core::config::check_executable, network::PodNet, Config, Error};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

fn dependencies(cfg: &Arc<Config>, failures: &mut Vec<&'static str>) {
    if cfg
        .cdi
        .as_ref()
        .is_some_and(|cdi| crate::sandbox::cdi::check(cdi).is_err())
    {
        failures.push("cdi.specs");
    }
    if cfg.runtime.runc.driver == "exec" && check_executable(&cfg.runtime.runc.path).is_err() {
        failures.push("runtime.runc.path");
    }
    if cfg.runtime.runc.systemd_cgroup && !Path::new("/run/systemd/system").is_dir() {
        failures.push("host.systemd");
    }
    if cfg.policy.enabled && !Path::new(&cfg.policy.path).is_file() {
        failures.push("policy.path");
    }
    let net = PodNet::new(cfg.clone());
    let vm = cfg.runtime.sandboxes.vm_workloads_enabled;
    match net.read_chain(vm, false) {
        Err(_) => failures.push("network.cni_config_dir"),
        Ok((_, _, plugins)) => {
            for plugin in &plugins {
                for item in std::iter::once(plugin).chain(
                    plugin
                        .get("ipam")
                        .filter(|v| !v.is_null() && !v.as_object().is_some_and(|o| o.is_empty())),
                ) {
                    let name = item["type"].as_str().unwrap_or_default();
                    if name.is_empty() || name.contains('/') || matches!(name, "." | "..") {
                        failures.push("network.cni_config_dir");
                    } else if check_executable(&cfg.network.cni_bin_dir.join(name)).is_err() {
                        failures.push(match name {
                            "bridge" => "network.cni_bin_dir.bridge",
                            "loopback" => "network.cni_bin_dir.loopback",
                            "host-local" => "network.cni_bin_dir.host-local",
                            "portmap" => "network.cni_bin_dir.portmap",
                            _ => "network.cni_bin_dir.plugin",
                        });
                    }
                }
            }
        }
    }
    if vm {
        for (path, name) in [("/dev/kvm", "host.kvm"), ("/dev/net/tun", "host.tun")] {
            if !Path::new(path).exists() {
                failures.push(name);
            }
        }
        if !cfg.runtime.runc.systemd_cgroup {
            failures.push("runtime.runc.systemd_cgroup");
        }
        if let Some(images) = &cfg.runtime.sandboxes.vm {
            if check_executable(&images.vmm).is_err() {
                failures.push("runtime.sandboxes.vm.vmm");
            }
            if !images.kernel.is_file() {
                failures.push("runtime.sandboxes.vm.kernel");
            }
            if !images.initramfs.is_file() {
                failures.push("runtime.sandboxes.vm.initramfs");
            }
            if images
                .virtiofsd
                .as_ref()
                .is_none_or(|p| check_executable(p).is_err())
            {
                failures.push("runtime.sandboxes.vm.virtiofsd");
            }
        } else {
            failures.push("runtime.sandboxes.vm");
        }
    }
}

pub fn report(loaded: crate::Result<Config>, socket: Option<&str>, doctor: bool) -> Value {
    let cfg = match loaded {
        Ok(cfg) => Arc::new(cfg),
        Err(err) => {
            let issue = if matches!(err, Error::Io(_)) {
                "config.read"
            } else {
                "config.parse"
            };
            return json!({"ok":false,"failures":[issue],"effective":null});
        }
    };
    let mut failures = Vec::new();
    if let Err((field, _)) = cfg.validate_detailed() {
        failures.push(field);
    }
    let sb = &cfg.runtime.sandboxes;
    let handler = match sb.default_handler.as_str() {
        "" | "runc" => "runc",
        "wasi" if sb.wasm_enabled => "wasi",
        "wasm" if sb.wasm_enabled => "wasm",
        _ => {
            failures.push("runtime.sandboxes.default_handler");
            "invalid"
        }
    };
    let driver = match cfg.runtime.runc.driver.as_str() {
        "libcontainer" => "libcontainer",
        "exec" => "exec",
        _ => {
            failures.push("runtime.runc.driver");
            "libcontainer"
        }
    };
    let address = socket.unwrap_or_else(|| cfg.cri.listen_address.trim_start_matches("unix://"));
    if !Path::new(address).is_absolute() {
        failures.push("cri.listen_address");
    }
    if doctor {
        dependencies(&cfg, &mut failures);
    }
    failures.sort_unstable();
    failures.dedup();
    json!({
        "ok":failures.is_empty(),"failures":failures,"node_checks":doctor,
        "effective":{
            "runtime":{"driver":driver,"default_handler":handler,"systemd_cgroup":cfg.runtime.runc.systemd_cgroup,
                       "max_containers":cfg.runtime.max_containers,"wasm":sb.wasm_enabled,"vm_requested":sb.vm_workloads_enabled,
                       "userns_requested":cfg.runtime.runc.userns_range.is_some()},
            "cri":{"socket_override":socket.is_some(),"socket":"[redacted]","nri":cfg.cri.nri_socket.is_some(),
                   "request_timeout_ms":cfg.cri.request_timeout().ok().map(|d|d.as_millis())},
            "storage":{"image_limit_bytes":cfg.storage.image_limit().ok(),"gc":cfg.storage.gc.enable,
                       "overlay":cfg.storage.overlay.enabled,"writable_layer_limit_bytes":cfg.storage.overlay.writable_layer_limit_bytes},
            "registry":{"mirror":!cfg.storage.registry_mirror.trim().is_empty(),"sources":cfg.registry.hosts.len(),
                        "verification":cfg.registry.verification.is_some()},
            "policy":{"enabled":cfg.policy.enabled && !cfg.policy.path.is_empty(),"fail_closed":cfg.policy.fail_closed},
            "agent":{"enabled":cfg.agent.is_some()},
            "cdi":{"enabled":cfg.cdi.is_some()},
            "metrics":{"enabled":cfg.metrics.listen.is_some()},
            "tracing":{"sample_ratio":cfg.tracing.as_ref().map(|t|t.sample_ratio).unwrap_or_default()},
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_forward_arbitrary_config_or_parse_messages() {
        let mut config = Config::default();
        config.runtime.runc.driver = "PRIVATE".into();
        config.runtime.sandboxes.default_handler = "PRIVATE".into();
        config.proxy.http_proxy = "http://someone:PRIVATE@localhost".into();
        config
            .environment
            .default_env
            .push("API_KEY=PRIVATE".into());
        for loaded in [Ok(config), Err(Error::Config("PRIVATE".into()))] {
            let value = report(loaded, Some("/PRIVATE"), false);
            assert_eq!(value["ok"], false);
            assert!(!value.to_string().contains("PRIVATE"));
        }
    }
}
