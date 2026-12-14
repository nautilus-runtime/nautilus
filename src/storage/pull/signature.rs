//! Optional offline trust store for detached Cosign simple-signing payloads.
//! Resolve names before mirror rewriting and never trust keys from the image.
use super::{check_descriptor_digest, parse_ref};
use crate::core::{Config, Error, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_ASN1};
use serde::Deserialize;
use std::io::Read;
use std::path::Path;

fn denied(reason: &str) -> Error {
    Error::Security(format!("image signature: {reason}"))
}

fn read(path: &Path, limit: u64) -> Result<String> {
    let mut data = String::new();
    let file = std::fs::File::open(path).map_err(|_| denied("missing trust material"))?;
    if !file.metadata()?.is_file()
        || file
            .take(limit + 1)
            .read_to_string(&mut data)
            .map_err(|_| denied("invalid trust material"))? as u64
            > limit
    {
        return Err(denied("invalid trust file or size"));
    }
    Ok(data)
}

fn key(path: &Path) -> Result<Vec<u8>> {
    // SubjectPublicKeyInfo, id-ecPublicKey + prime256v1 and an uncompressed point.
    const PREFIX: &[u8] = &[
        0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08,
        0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0,
    ];
    let malformed = || denied("expected a P-256 public key");
    let pem = read(path, 4096)?;
    let body = pem
        .trim()
        .strip_prefix("-----BEGIN PUBLIC KEY-----")
        .and_then(|rest| rest.strip_suffix("-----END PUBLIC KEY-----"))
        .ok_or_else(malformed)?;
    let der = STANDARD
        .decode(body.split_ascii_whitespace().collect::<String>())
        .map_err(|_| malformed())?;
    let point = der
        .strip_prefix(PREFIX)
        .filter(|p| p.len() == 65 && p[0] == 4)
        .ok_or_else(malformed)?;
    Ok(point.to_vec())
}

fn repository(image: &str) -> Result<String> {
    let reference = parse_ref(image)?;
    Ok(format!(
        "{}/{}",
        reference.registry(),
        reference.repository()
    ))
}

pub(crate) fn validate(config: &Config) -> Result<()> {
    let Some(policy) = &config.registry.verification else {
        return Ok(());
    };
    if !policy.signature_dir.is_absolute()
        || !policy.signature_dir.is_dir()
        || policy.keys.is_empty()
    {
        return Err(Error::Config(
            "signature verification needs an absolute directory and trusted repositories".into(),
        ));
    }
    for (repo, keys) in &policy.keys {
        if repository(repo)? != *repo || keys.is_empty() || keys.len() > 16 {
            return Err(Error::Config(
                "signature policy requires canonical repositories with 1 to 16 keys".into(),
            ));
        }
        for path in keys {
            if !path.is_absolute() {
                return Err(Error::Config("signature key paths must be absolute".into()));
            }
            key(path)?;
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct Proof {
    #[serde(rename = "Payload")]
    payload: String,
    #[serde(rename = "Base64Signature")]
    signature: String,
}

#[derive(Deserialize)]
struct Claims {
    critical: Critical,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Critical {
    #[serde(rename = "type")]
    kind: String,
    identity: Identity,
    image: Image,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    #[serde(rename = "docker-reference")]
    repository: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    #[serde(rename = "docker-manifest-digest")]
    digest: String,
}

fn matches_claims(bytes: &[u8], repo: &str, digest: &str) -> bool {
    serde_json::from_slice::<Claims>(bytes).is_ok_and(|c| {
        c.critical.kind == "cosign container image signature"
            && c.critical.identity.repository == repo
            && c.critical.image.digest == digest
    })
}

pub(super) fn verify(config: &Config, image: &str, digest: &str) -> Result<()> {
    let Some(policy) = &config.registry.verification else {
        return Ok(());
    };
    check_descriptor_digest(digest)?;
    let repo = repository(image)?;
    let paths = policy
        .keys
        .get(&repo)
        .ok_or_else(|| denied("repository not trusted"))?;
    let path = policy
        .signature_dir
        .join(format!("{}.jsonl", digest.replace(':', "-")));
    let proofs = read(&path, 1 << 20)?;
    let keys = paths
        .iter()
        .map(|path| key(path))
        .collect::<Result<Vec<_>>>()?;
    for line in proofs.lines().take(64) {
        let Ok(proof) = serde_json::from_str::<Proof>(line) else {
            continue;
        };
        let (Ok(payload), Ok(signature)) = (
            STANDARD.decode(proof.payload),
            STANDARD.decode(proof.signature),
        ) else {
            continue;
        };
        if matches_claims(&payload, &repo, digest)
            && keys.iter().any(|pubkey| {
                UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, pubkey)
                    .verify(&payload, &signature)
                    .is_ok()
            })
        {
            tracing::debug!(repository=%repo, %digest, "verified image signature");
            return Ok(());
        }
    }
    Err(denied(
        "no valid signature for repository and platform digest",
    ))
}

pub(crate) async fn admit(config: &Config, image: &str, digest: &str) -> Result<()> {
    if config.registry.verification.is_none() {
        return Ok(());
    }
    let config = config.clone();
    let image = image.to_owned();
    let digest = digest.to_owned();
    tokio::task::spawn_blocking(move || verify(&config, &image, &digest))
        .await
        .map_err(|_| denied("verification worker failed"))?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_exact_signed_identity_and_digest() {
        let bytes=br#"{"critical":{"identity":{"docker-reference":"docker.io/library/busybox"},"type":"cosign container image signature","image":{"docker-manifest-digest":"sha256:example"}},"optional":null}"#;
        let repo = repository("busybox:latest").unwrap();
        assert!(matches_claims(bytes, &repo, "sha256:example"));
        assert!(!matches_claims(bytes, &repo, "sha256:other"));
        assert!(!matches_claims(
            bytes,
            "example.org/library/busybox",
            "sha256:example"
        ));
        assert!(!matches_claims(&bytes[1..], &repo, "sha256:example"));
    }

    #[test]
    fn configuration_requires_explicit_repositories_and_valid_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        let file = tmp.path().join("broken.pub");
        std::fs::write(&file, "not a key").unwrap();
        config.registry.verification = Some(crate::core::config::ImageVerification {
            signature_dir: tmp.path().into(),
            keys: Default::default(),
        });
        assert!(validate(&config).is_err());
        config
            .registry
            .verification
            .as_mut()
            .unwrap()
            .keys
            .insert("example.org/test".into(), vec![file]);
        assert!(validate(&config).is_err());
    }
}
