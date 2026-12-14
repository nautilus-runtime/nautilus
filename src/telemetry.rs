//! Sample complete CRI requests. Export only locally generated IDs, fixed
//! operation names and timings. Collector backpressure must never stall CRI.
use crate::core::{config::TracingConfig, Error, Result};
use rand::Rng;
use serde_json::json;
use std::future::Future;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

#[derive(Clone, Copy)]
pub(crate) struct Context {
    trace: u128,
    id: u64,
}
tokio::task_local! {static CURRENT:Context;}
struct Exporter {
    ratio: f64,
    sender: mpsc::Sender<Completed>,
}
static EXPORTER: OnceLock<Exporter> = OnceLock::new();

pub(crate) struct Span {
    pub(crate) ctx: Context,
    parent: Option<u64>,
    start: u64,
}
struct Completed {
    span: Span,
    component: &'static str,
    operation: &'static str,
    outcome: &'static str,
    elapsed: Duration,
}

pub(crate) fn enabled() -> bool {
    EXPORTER.get().is_some()
}

pub(crate) fn begin(component: &'static str) -> Option<Span> {
    let exporter = EXPORTER.get()?;
    let mut rng = rand::thread_rng();
    let (trace, parent) = if component == "cri" {
        if !rng.gen_bool(exporter.ratio) {
            return None;
        }
        (rng.gen_range(1..=u128::MAX), None)
    } else {
        let root = CURRENT.try_with(|ctx| *ctx).ok()?;
        (root.trace, Some(root.id))
    };
    Some(Span {
        ctx: Context {
            trace,
            id: rng.gen_range(1..=u64::MAX),
        },
        parent,
        start: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos() as u64,
    })
}

pub(crate) async fn scope<F: Future>(ctx: Option<Context>, work: F) -> F::Output {
    match ctx {
        Some(ctx) => CURRENT.scope(ctx, work).await,
        None => work.await,
    }
}

/// Snapshot the parent before moving the future to a different Tokio task.
pub(crate) fn inherit<F: Future>(work: F) -> impl Future<Output = F::Output> {
    scope(CURRENT.try_with(|ctx| *ctx).ok(), work)
}

pub(crate) fn record(
    span: Span,
    component: &'static str,
    operation: &'static str,
    outcome: &'static str,
    elapsed: Duration,
) {
    if let Some(exporter) = EXPORTER.get() {
        let _ = exporter.sender.try_send(Completed {
            span,
            component,
            operation,
            outcome,
            elapsed,
        });
    }
}

impl Completed {
    fn encode(self) -> serde_json::Value {
        let span = self.span;
        let mut value = json!({
            "traceId":format!("{:032x}",span.ctx.trace),
            "spanId":format!("{:016x}",span.ctx.id),
            "name":format!("{}.{}",self.component,self.operation),
            "kind":if span.parent.is_some(){1}else{2},
            "startTimeUnixNano":span.start.to_string(),
            "endTimeUnixNano":(span.start as u128+self.elapsed.as_nanos()).to_string(),
            "flags":1,
            "status":{"code":if self.outcome=="ok"{1}else{2}},
            "attributes":[{"key":"nautilus.outcome","value":{"stringValue":self.outcome}}]
        });
        if let Some(parent) = span.parent {
            value["parentSpanId"] = json!(format!("{parent:016x}"));
        }
        value
    }
}

fn endpoint(cfg: &TracingConfig) -> Result<reqwest::Url> {
    let invalid = || {
        Error::Config("tracing requires an OTLP/HTTP URL with a path, HTTPS or loopback HTTP, and a sample_ratio from 0 to 1".into())
    };
    let url = reqwest::Url::parse(&cfg.endpoint).map_err(|_| invalid())?;
    let host = url.host_str().ok_or_else(invalid)?;
    let local = host
        .trim_matches(['[', ']'])
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    if !(0.0..=1.0).contains(&cfg.sample_ratio)
        || !(url.scheme() == "https" || (local && url.scheme() == "http"))
        || url.path() == "/"
        || url.query().is_some()
        || url.fragment().is_some()
        || cfg.endpoint.contains('@')
    {
        return Err(invalid());
    }
    Ok(url)
}

pub(crate) fn validate(config: Option<&TracingConfig>) -> Result<()> {
    if let Some(config) = config {
        endpoint(config)?;
    }
    Ok(())
}

pub fn start(config: Option<&TracingConfig>) -> anyhow::Result<bool> {
    let Some(config) = config else {
        return Ok(false);
    };
    let url = endpoint(config)?;
    if config.sample_ratio == 0.0 {
        return Ok(false);
    }
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(2))
        .build()?;
    let (sender, mut receiver) = mpsc::channel(512);
    EXPORTER
        .set(Exporter {
            sender,
            ratio: config.sample_ratio,
        })
        .map_err(|_| anyhow::anyhow!("trace exporter already active"))?;
    tokio::spawn(async move {
        let mut batch = Vec::with_capacity(64);
        let mut offline = false;
        while receiver.recv_many(&mut batch, 64).await != 0 {
            let spans: Vec<_> = batch.drain(..).map(Completed::encode).collect();
            let payload = json!({"resourceSpans":[{
                "resource":{"attributes":[{"key":"service.name","value":{"stringValue":"nautilusd"}}]},
                "scopeSpans":[{"scope":{"name":"nautilus","version":crate::VERSION},"spans":spans}]
            }]});
            let result = client
                .post(url.clone())
                .header(http::header::CONTENT_TYPE, "application/json")
                .body(payload.to_string())
                .send()
                .await;
            if result.is_ok_and(|res| res.status() == reqwest::StatusCode::OK) {
                offline = false;
            } else {
                if !offline {
                    tracing::warn!(
                        "trace export failed, dropping batches until collector recovers"
                    );
                }
                offline = true;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }
    });
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn check_exporter_scope_and_ratio() {
        let valid = |url: &str, ratio| {
            endpoint(&TracingConfig {
                endpoint: url.into(),
                sample_ratio: ratio,
            })
            .is_ok()
        };
        assert!(valid("http://[::1]:4318/v1/traces", 0.0));
        assert!(valid("https://collector.test/v1/traces", 1.0));
        assert!(!valid("http://collector.test/v1/traces", 0.1));
        assert!(!valid("https://collector.test/v1/traces?secret=x", 0.1));
        assert!(!valid("https://user@collector.test/v1/traces", 0.1));
        assert!(!valid("http://127.0.0.1/v1/traces", f64::NAN));
        assert!(!valid("http://127.0.0.1/v1/traces", 1.1));
    }

    #[tokio::test]
    async fn spawned_work_inherits_and_releases_context() {
        let ctx = Context { trace: 82, id: 15 };
        let child = scope(Some(ctx), async {
            tokio::spawn(inherit(async { CURRENT.with(|v| v.id) }))
        })
        .await;
        assert_eq!(child.await.unwrap(), 15);
        assert!(CURRENT.try_with(|_| ()).is_err());
    }
}
