// This is the build script for the Nautilus project.
// It configures and compiles the Protocol Buffers definitions for the CRI (Container Runtime Interface) API.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Keep CRI metric labels bounded by the vendored service definitions.
    let mut methods = Vec::new();
    let mut service = "";
    let schema = std::fs::read_to_string("proto/cri-api/runtime/v1/api.proto")?;
    for line in schema.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("service ") {
            service = rest.split_whitespace().next().unwrap();
        } else if let Some(rpc) = line.strip_prefix("rpc ") {
            let method = rpc.split('(').next().unwrap().trim();
            methods.push((format!("/runtime.v1.{service}/{method}"), method));
        }
    }
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("rpc_methods.rs"), format!("&{methods:?}"))?;
    let mut builder = tonic_build::configure();
    // Persist the complete Pod resource notification, including nested limits.
    for message in ["LinuxContainerResources", "HugepageLimit"] {
        builder = builder.type_attribute(
            format!(".runtime.v1.{message}"),
            r#"#[derive(serde::Serialize, serde::Deserialize)] #[serde(default, rename_all = "camelCase")]"#,
        );
    }
    builder.compile(
        &["proto/cri-api/runtime/v1/api.proto", "proto/transfer.proto"],
        &["proto"],
    )?;
    tonic_build::configure()
        .build_client(false)
        .build_server(false)
        .compile(&["proto/nri/api.proto"], &["proto"])?;
    Ok(())
}
