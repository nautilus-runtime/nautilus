//! An isolated OCI registry with a real tar layer. The lifecycle tests still
//! exercise HTTP, digests, publication and unpacking without Docker Hub.
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

fn digest(data: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(data))
}

pub struct Registry {
    pub image: String,
    pub id: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Registry {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn serve() -> Registry {
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o644);
    header.set_uid(0);
    header.set_gid(0);
    header.set_mtime(1);
    let content = b"test image\n";
    header.set_size(content.len() as u64);
    tar.append_data(&mut header, "fixture", &content[..])
        .unwrap();
    let layer = tar.into_inner().unwrap();
    let layer_id = digest(&layer);
    let config = json!({
        "architecture": if cfg!(target_arch="aarch64") {"arm64"} else {"amd64"},
        "os":"linux", "config":{"WorkingDir":"/"},
        "rootfs":{"type":"layers","diff_ids":[layer_id]}
    })
    .to_string()
    .into_bytes();
    let id = digest(&config);
    let mime = "application/vnd.oci.image.manifest.v1+json";
    let manifest = json!({
        "schemaVersion":2,"mediaType":mime,
        "config":{"mediaType":"application/vnd.oci.image.config.v1+json",
                  "digest":id,"size":config.len()},
        "layers":[{"mediaType":"application/vnd.oci.image.layer.v1.tar",
                   "digest":layer_id,"size":layer.len()}]
    })
    .to_string()
    .into_bytes();
    let routes = [
        ("/v2/".to_owned(), "application/json", b"{}".to_vec()),
        ("/v2/fixture/manifests/latest".to_owned(), mime, manifest),
        (
            format!("/v2/fixture/blobs/{id}"),
            "application/octet-stream",
            config,
        ),
        (
            format!("/v2/fixture/blobs/{layer_id}"),
            "application/octet-stream",
            layer,
        ),
    ];
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let image = format!("{}/fixture:latest", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut first = String::new();
            if reader.read_line(&mut first).await.unwrap() == 0 {
                continue;
            }
            let mut line = String::new();
            while reader.read_line(&mut line).await.unwrap() > 0 && line != "\r\n" {
                line.clear();
            }
            let path = first.split_whitespace().nth(1).unwrap();
            let (_, kind, bytes) = routes
                .iter()
                .find(|(key, _, _)| key == path)
                .unwrap_or_else(|| panic!("unexpected registry request: {first}"));
            let head = format!("HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nDocker-Content-Digest: {}\r\n\r\n",bytes.len(),digest(bytes));
            stream.write_all(head.as_bytes()).await.unwrap();
            if first.starts_with("GET ") {
                stream.write_all(bytes).await.unwrap();
            }
        }
    });
    Registry { image, id, task }
}
