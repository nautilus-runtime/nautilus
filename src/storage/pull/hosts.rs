//! Explicit registry routes use separate HTTP clients and never change the
//! image identity. The original registry remains the cache and CRI key.
use crate::core::config::{
    RegistryCapability as Capability, RegistryCredentials, RegistryEndpoint,
};
use crate::core::{Config, Error, Result};
use oci_distribution::{manifest::OciDescriptor, secrets::RegistryAuth, Reference};
use reqwest::{header, redirect::Policy, Client, Response, StatusCode, Url};
use sha2::{Digest, Sha256};
use std::time::Duration;
use tokio::io::{AsyncWrite, AsyncWriteExt};

fn authority(url: &Url) -> &str {
    &url[url::Position::BeforeHost..url::Position::AfterPort]
}

fn base_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| Error::Config("invalid registry server".into()))?;
    if value.contains('@')
        || !matches!(url.scheme(), "http" | "https")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::Config(
            "registry server must be a bare HTTP(S) origin".into(),
        ));
    }
    Ok(url)
}

fn canonical(host: &str) -> &str {
    match host {
        "index.docker.io" | "registry-1.docker.io" => "docker.io",
        other => other,
    }
}

pub(crate) fn check_auth_server(image: &str, address: &str) -> Result<()> {
    if address.is_empty() {
        return Ok(());
    }
    let host = address
        .strip_prefix("https://")
        .or_else(|| address.strip_prefix("http://"))
        .unwrap_or(address);
    let host = host.trim_end_matches('/');
    let host = host
        .strip_suffix("/v1")
        .or_else(|| host.strip_suffix("/v2"))
        .unwrap_or(host);
    if canonical(host) != canonical(super::parse_ref(image)?.registry()) {
        return Err(Error::Config(
            "credential server does not match image registry".into(),
        ));
    }
    Ok(())
}

pub(crate) fn validate(config: &Config) -> Result<()> {
    if !config.registry.hosts.is_empty() && !config.storage.registry_mirror.trim().is_empty() {
        return Err(Error::Config(
            "choose registry.hosts or storage.registry_mirror".into(),
        ));
    }
    for (host, endpoints) in &config.registry.hosts {
        if host.is_empty()
            || host.contains('/')
            || !super::parse_ref(&format!("{host}/test:tag")).is_ok_and(|r| r.registry() == host)
        {
            return Err(Error::Config("invalid registry.hosts key".into()));
        }
        if !endpoints
            .iter()
            .any(|e| e.capabilities.contains(&Capability::Pull))
        {
            return Err(Error::Config(format!(
                "registry {host} needs a pull endpoint"
            )));
        }
        for endpoint in endpoints {
            Endpoint::build(host, endpoint)?;
        }
    }
    Ok(())
}

pub(super) struct Endpoint {
    base: Url,
    token: Url,
    client: Client,
    capabilities: Vec<Capability>,
    credentials: RegistryCredentials,
}

impl Endpoint {
    fn build(host: &str, cfg: &RegistryEndpoint) -> Result<Self> {
        let base = base_url(&cfg.server)?;
        if cfg.capabilities.is_empty() {
            return Err(Error::Config(
                "registry endpoint requires capabilities".into(),
            ));
        }
        if cfg.auth == RegistryCredentials::Cri
            && (base.scheme() != "https" || canonical(authority(&base)) != canonical(host))
        {
            return Err(Error::Config(
                "CRI credentials require the original HTTPS registry".into(),
            ));
        }
        let token = cfg
            .token_server
            .as_deref()
            .map(base_url)
            .transpose()?
            .unwrap_or_else(|| base.clone());
        if cfg.token_server.is_some() && token.scheme() != "https" {
            return Err(Error::Config("token_server requires HTTPS".into()));
        }
        let mut builder = Client::builder()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(30));
        if let Some(path) = &cfg.ca_file {
            if !path.is_absolute() || base.scheme() != "https" {
                return Err(Error::Config(
                    "ca_file needs an absolute path and HTTPS".into(),
                ));
            }
            let certificates = reqwest::Certificate::from_pem_bundle(&std::fs::read(path)?)
                .map_err(|_| Error::Config("invalid registry CA bundle".into()))?;
            if certificates.is_empty() {
                return Err(Error::Config("empty registry CA bundle".into()));
            }
            for cert in certificates {
                builder = builder.add_root_certificate(cert);
            }
        }
        let client = builder
            .build()
            .map_err(|_| Error::Config("cannot initialize registry client".into()))?;
        Ok(Self {
            base,
            token,
            client,
            capabilities: cfg.capabilities.clone(),
            credentials: cfg.auth,
        })
    }

    async fn authorize(
        &self,
        response: &Response,
        repository: &str,
        auth: &RegistryAuth,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::RequestBuilder> {
        let denied = || Error::Image("registry authentication rejected".into());
        let value = response
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .and_then(|h| h.to_str().ok())
            .ok_or_else(denied)?;
        let challenge = http_auth::ChallengeParser::new(value)
            .next()
            .ok_or_else(denied)?
            .map_err(|_| denied())?;
        let basic = |builder: reqwest::RequestBuilder| match (self.credentials, auth) {
            (RegistryCredentials::Cri, RegistryAuth::Basic(user, pass)) => {
                builder.basic_auth(user, Some(pass))
            }
            _ => builder,
        };
        if challenge.scheme.eq_ignore_ascii_case("basic") {
            return Ok(basic(request));
        }
        if !challenge.scheme.eq_ignore_ascii_case("bearer") {
            return Err(denied());
        }
        let param = |name: &str| {
            challenge
                .params
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, v)| v.to_unescaped())
        };
        let mut realm = Url::parse(&param("realm").ok_or_else(denied)?).map_err(|_| denied())?;
        if self.base.scheme() != "https"
            || realm.scheme() != "https"
            || realm.origin() != self.token.origin()
            || !realm.username().is_empty()
            || realm.password().is_some()
            || realm.fragment().is_some()
        {
            return Err(Error::Image("registry token issuer is not trusted".into()));
        }
        realm.set_query(None);
        if let Some(service) = param("service") {
            realm.query_pairs_mut().append_pair("service", &service);
        }
        realm
            .query_pairs_mut()
            .append_pair("scope", &format!("repository:{repository}:pull"));
        let reply = basic(self.client.get(realm))
            .send()
            .await
            .map_err(|_| denied())?;
        if !reply.status().is_success() {
            return Err(denied());
        }
        let token: serde_json::Value =
            serde_json::from_slice(&body(reply, 1024 * 1024).await?).map_err(|_| denied())?;
        let value = token
            .get("token")
            .or_else(|| token.get("access_token"))
            .and_then(|v| v.as_str())
            .filter(|v| !v.is_empty())
            .ok_or_else(denied)?;
        Ok(request.bearer_auth(value))
    }

    async fn get(
        &self,
        repository: &str,
        path: &str,
        auth: &RegistryAuth,
    ) -> Result<Option<Response>> {
        let mut url = self.base.clone();
        url.set_path(&format!("/v2/{repository}/{path}"));
        let request = || {
            self.client
                .get(url.clone())
                .header(header::ACCEPT, super::MANIFEST_MEDIA_TYPES.join(", "))
        };
        let Ok(mut response) = request().send().await else {
            return Ok(None);
        };
        if response.status() == StatusCode::UNAUTHORIZED {
            let authorized = self
                .authorize(&response, repository, auth, request())
                .await?;
            response = authorized
                .send()
                .await
                .map_err(|_| Error::Image("authenticated registry request failed".into()))?;
        }
        match response.status() {
            StatusCode::OK => Ok(Some(response)),
            StatusCode::NOT_FOUND | StatusCode::TOO_MANY_REQUESTS => Ok(None),
            code if code.is_server_error() => Ok(None),
            code => Err(Error::Image(format!(
                "registry {} returned {code}",
                authority(&self.base)
            ))),
        }
    }
}

async fn body(mut response: Response, limit: usize) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| Error::Image("incomplete registry response".into()))?
    {
        if chunk.len() > limit - data.len() {
            return Err(Error::Image("registry metadata exceeds limit".into()));
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}

pub(super) enum Transport<'a> {
    Legacy(oci_distribution::Client, RegistryAuth),
    Hosts(Vec<Endpoint>, &'a RegistryAuth),
}

impl<'a> Transport<'a> {
    pub(super) fn new(
        config: &Config,
        requested: &str,
        reference: &Reference,
        auth: &'a RegistryAuth,
    ) -> Result<Self> {
        let host = reference.registry();
        if let Some(route) = config.registry.hosts.get(host) {
            let endpoints = route
                .iter()
                .map(|e| Endpoint::build(host, e))
                .collect::<Result<_>>()?;
            return Ok(Self::Hosts(endpoints, auth));
        }
        let auth = if config.storage.registry_mirror.trim().is_empty()
            || super::parse_ref(requested).is_ok_and(|r| canonical(r.registry()) == canonical(host))
        {
            auth.clone()
        } else {
            RegistryAuth::Anonymous
        };
        Ok(Self::Legacy(super::client(reference), auth))
    }

    async fn get(&self, reference: &Reference, path: &str, cap: Capability) -> Result<Response> {
        let Self::Hosts(endpoints, auth) = self else {
            unreachable!()
        };
        for endpoint in endpoints.iter().filter(|e| e.capabilities.contains(&cap)) {
            if let Some(response) = endpoint.get(reference.repository(), path, auth).await? {
                return Ok(response);
            }
        }
        Err(Error::Image(format!(
            "no available {cap:?} endpoint for {}",
            reference.registry()
        )))
    }

    pub(super) async fn manifest(&self, reference: &Reference) -> Result<(Vec<u8>, String)> {
        if let Self::Legacy(client, auth) = self {
            return client
                .pull_manifest_raw(reference, auth, super::MANIFEST_MEDIA_TYPES)
                .await
                .map_err(|e| Error::Image(format!("pull manifest {reference}: {e}")));
        }
        let (key, cap) = match reference.digest() {
            Some(d) => (d, Capability::Pull),
            None => (reference.tag().unwrap_or("latest"), Capability::Resolve),
        };
        let response = self
            .get(reference, &format!("manifests/{key}"), cap)
            .await?;
        let header = response
            .headers()
            .get("docker-content-digest")
            .map(|v| v.to_str().map(str::to_owned))
            .transpose()
            .map_err(|_| Error::Image("invalid registry manifest digest".into()))?;
        let data = body(response, 16 * 1024 * 1024).await?;
        let digest = header.unwrap_or_else(|| format!("sha256:{:x}", Sha256::digest(&data)));
        Ok((data, digest))
    }

    pub(super) async fn blob(
        &self,
        reference: &Reference,
        desc: &OciDescriptor,
        out: &mut (impl AsyncWrite + Unpin),
    ) -> Result<()> {
        if let Self::Legacy(client, _) = self {
            return client
                .pull_blob(reference, desc, out)
                .await
                .map_err(|e| Error::Image(format!("pull blob {}: {e}", desc.digest)));
        }
        let mut response = self
            .get(
                reference,
                &format!("blobs/{}", desc.digest),
                Capability::Pull,
            )
            .await?;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| Error::Image("incomplete registry blob".into()))?
        {
            out.write_all(&chunk).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_server_must_match_original_registry() {
        assert!(check_auth_server("alpine", "https://index.docker.io/v1/").is_ok());
        assert!(check_auth_server("host.example:444/a", "host.example:444").is_ok());
        assert!(check_auth_server("host.example:444/a", "host.example").is_err());
        assert!(check_auth_server("host.example/a", "https://other.example/").is_err());
    }

    #[test]
    fn rejects_insecure_or_ambiguous_routes() {
        let mut cfg = Config::default();
        let endpoint = RegistryEndpoint {
            server: "https://store.example".into(),
            capabilities: vec![Capability::Pull],
            auth: RegistryCredentials::Cri,
            ca_file: None,
            token_server: None,
        };
        for server in [
            "http://store.example",
            "https://cache.example",
            "https://store.example/path",
            "https://user@store.example",
            "https://store.example?x=1",
        ] {
            let mut e = endpoint.clone();
            e.server = server.to_string();
            assert!(Endpoint::build("store.example", &e).is_err());
        }
        cfg.registry
            .hosts
            .insert("store.example".into(), vec![endpoint]);
        assert!(validate(&cfg).is_ok());
        cfg.storage.registry_mirror = "cache.example".into();
        assert!(validate(&cfg).is_err());
        cfg.storage.registry_mirror.clear();
        cfg.registry.hosts.get_mut("store.example").unwrap()[0].capabilities =
            vec![Capability::Resolve];
        assert!(validate(&cfg).is_err());
    }

    #[test]
    fn legacy_cross_host_mirror_never_receives_source_credentials() {
        let mut cfg = Config::default();
        cfg.storage.registry_mirror = "registry.example".into();
        let image = "alpine:latest";
        let reference = crate::storage::pull::resolve_ref(&cfg, image).unwrap();
        let secret = RegistryAuth::Basic("test".into(), "fixture".into());
        assert!(matches!(
            Transport::new(&cfg, image, &reference, &secret).unwrap(),
            Transport::Legacy(_, RegistryAuth::Anonymous)
        ));
    }

    #[test]
    fn validates_descriptor_before_path_or_url_construction() {
        for key in ["sha256:", "sha256:../bad", "sha256:abc", "sha256:00?tag"] {
            assert!(super::super::check_descriptor_digest(key).is_err());
        }
    }
}
