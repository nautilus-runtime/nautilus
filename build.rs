// This is the build script for the Nautilus project.
// It configures and compiles the Protocol Buffers definitions for the CRI (Container Runtime Interface) API.
fn main() -> Result<(), Box<dyn std::error::Error>> {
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
