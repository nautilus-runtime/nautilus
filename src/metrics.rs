//! Optional, process-local operation histograms. Never label by caller input.
use crate::telemetry;
use bytes::Bytes;
use http::{HeaderMap, Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use prometheus::{Encoder, HistogramOpts, HistogramVec, Registry, TextEncoder};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::task::JoinHandle;
use tonic::body::BoxBody;
use tower::{Layer, Service};

static METRICS: OnceLock<HistogramVec> = OnceLock::new();
const METHODS: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/rpc_methods.rs"));

fn method(path: &str) -> Option<&'static str> {
    METHODS
        .iter()
        .find_map(|(uri, name)| (*uri == path).then_some(*name))
}

struct Timer {
    component: &'static str,
    operation: &'static str,
    start: Instant,
    finished: bool,
    span: Option<telemetry::Span>,
}

impl Timer {
    fn new(component: &'static str, operation: &'static str) -> Self {
        Self {
            component,
            operation,
            start: Instant::now(),
            finished: false,
            span: telemetry::begin(component),
        }
    }

    fn finish(&mut self, outcome: &'static str) {
        if self.finished {
            return;
        }
        self.finished = true;
        if let Some(span) = self.span.take() {
            telemetry::record(
                span,
                self.component,
                self.operation,
                outcome,
                self.start.elapsed(),
            );
        }
        if let Some(metrics) = METRICS.get() {
            metrics
                .with_label_values(&[self.component, self.operation, outcome])
                .observe(self.start.elapsed().as_secs_f64());
        }
    }

    fn status(&mut self, headers: &HeaderMap) {
        if let Some(code) = headers.get("grpc-status") {
            self.finish(if code == "0" { "ok" } else { "error" });
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        self.finish("cancelled");
    }
}

pub(crate) async fn observe<T, E>(
    component: &'static str,
    operation: &'static str,
    work: impl Future<Output = Result<T, E>>,
) -> Result<T, E> {
    if METRICS.get().is_none() && !telemetry::enabled() {
        return work.await;
    }
    let mut timer = Timer::new(component, operation);
    let result = telemetry::scope(timer.span.as_ref().map(|s| s.ctx), work).await;
    timer.finish(if result.is_ok() { "ok" } else { "error" });
    result
}

#[derive(Clone)]
pub struct RpcLayer;
#[derive(Clone)]
pub struct RpcService<S>(S);
impl<S> Layer<S> for RpcLayer {
    type Service = RpcService<S>;
    fn layer(&self, inner: S) -> Self::Service {
        RpcService(inner)
    }
}

impl<S, B> Service<Request<B>> for RpcService<S>
where
    S: Service<Request<B>, Response = Response<BoxBody>>,
    S::Future: Send + 'static,
{
    type Response = Response<BoxBody>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.0.poll_ready(cx)
    }
    fn call(&mut self, req: Request<B>) -> Self::Future {
        let Some(name) = method(req.uri().path()) else {
            return Box::pin(self.0.call(req));
        };
        let mut timer = Timer::new("cri", name);
        let response = telemetry::scope(timer.span.as_ref().map(|s| s.ctx), self.0.call(req));
        Box::pin(async move {
            let res = response.await.inspect_err(|_| timer.finish("error"))?;
            // gRPC may return an immediate error or finish a stream in trailers.
            timer.status(res.headers());
            Ok(res.map(move |body| {
                body.map_frame(move |frame| {
                    if let Some(trailers) = frame.trailers_ref() {
                        timer.status(trailers);
                    }
                    frame
                })
                .boxed_unsync()
            }))
        })
    }
}

fn scrape(registry: &Registry, req: Request<hyper::body::Incoming>) -> Response<Full<Bytes>> {
    let mut data = Vec::new();
    let status = if req.method() != http::Method::GET || req.uri().path() != "/metrics" {
        StatusCode::NOT_FOUND
    } else if TextEncoder::new()
        .encode(&registry.gather(), &mut data)
        .is_err()
    {
        data.clear();
        StatusCode::INTERNAL_SERVER_ERROR
    } else {
        StatusCode::OK
    };
    Response::builder()
        .status(status)
        .header(
            http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )
        .body(Full::new(Bytes::from(data)))
        .expect("static metrics response")
}

pub async fn serve(address: Option<SocketAddr>) -> anyhow::Result<Option<JoinHandle<()>>> {
    let Some(address) = address else {
        return Ok(None);
    };
    anyhow::ensure!(
        address.ip().is_loopback() && address.port() != 0,
        "metrics listener requires a loopback address and non-zero port"
    );
    let listener = tokio::net::TcpListener::bind(address).await?;
    let registry = Registry::new();
    let opts = HistogramOpts::new(
        "nautilus_operation_duration_seconds",
        "Time until an operation completed or was cancelled.",
    )
    .buckets(vec![
        0.001, 0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1., 2.5, 5., 10., 30., 60.,
    ]);
    let metrics = HistogramVec::new(opts, &["component", "operation", "outcome"])?;
    registry.register(Box::new(metrics.clone()))?;
    METRICS
        .set(metrics)
        .map_err(|_| anyhow::anyhow!("metrics already initialized"))?;
    let permits = Arc::new(tokio::sync::Semaphore::new(16));
    Ok(Some(tokio::spawn(async move {
        loop {
            let (socket, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(err) => {
                    tracing::warn!(%err,"metrics listener accept failed");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            let Ok(permit) = permits.clone().try_acquire_owned() else {
                continue;
            };
            let registry = registry.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let service = hyper::service::service_fn(move |req| {
                    std::future::ready(Ok::<_, std::convert::Infallible>(scrape(&registry, req)))
                });
                let mut http = hyper::server::conn::http1::Builder::new();
                http.keep_alive(false).max_buf_size(16384);
                let conn = http.serve_connection(hyper_util::rt::TokioIo::new(socket), service);
                let _ = tokio::time::timeout(Duration::from_secs(5), conn).await;
            });
        }
    })))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rpc_labels_only_come_from_the_cri_schema() {
        assert_eq!(
            Some("RunPodSandbox"),
            method("/runtime.v1.RuntimeService/RunPodSandbox")
        );
        assert_eq!(
            Some("PullImage"),
            method("/runtime.v1.ImageService/PullImage")
        );
        assert_eq!(None, method("/private/token/PullImage"));
        assert_eq!(None, method("/runtime.v1.ImageService/other"));
    }
    #[tokio::test]
    async fn disabled_by_default_and_refuse_public_bind() {
        assert!(serve(None).await.unwrap().is_none());
        assert!(serve(Some("0.0.0.0:8888".parse().unwrap())).await.is_err());
        assert!(serve(Some("[::1]:0".parse().unwrap())).await.is_err());
    }
}
