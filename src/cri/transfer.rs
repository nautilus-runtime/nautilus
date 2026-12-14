//! Local-only image transfer. The daemon never resolves a client file path.
use super::NautilusImageService;
use crate::proto::transfer::{
    image_transfer_server::ImageTransfer, ArchiveChunk, LoadResponse, SaveRequest, UsageRequest,
    UsageResponse,
};
use futures::{Stream, StreamExt};
use std::pin::Pin;
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;
use tonic::{Request, Response, Status, Streaming};

fn io_error(err: std::io::Error) -> Status {
    Status::internal(err.to_string())
}

#[tonic::async_trait]
impl ImageTransfer for NautilusImageService {
    type SaveStream = Pin<Box<dyn Stream<Item = Result<ArchiveChunk, Status>> + Send>>;

    async fn usage(
        &self,
        request: Request<UsageRequest>,
    ) -> Result<Response<UsageResponse>, Status> {
        self.image_manager()
            .preview_removal(&self.state_manager, &request.into_inner().image)
            .await
            .map(Response::new)
            .map_err(Status::from)
    }

    async fn save(
        &self,
        request: Request<SaveRequest>,
    ) -> Result<Response<Self::SaveStream>, Status> {
        let file = self
            .image_manager()
            .export(&request.into_inner().image)
            .await
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        Ok(Response::new(download(file)))
    }

    async fn load(
        &self,
        request: Request<Streaming<ArchiveChunk>>,
    ) -> Result<Response<LoadResponse>, Status> {
        // Allow bounded space for the manifest, layout, index and tar headers.
        let max = self
            .config
            .storage
            .image_limit()
            .map_err(|e| Status::internal(e.to_string()))?
            .saturating_add(40 << 20);
        let (tag, file) = upload(request.into_inner(), &self.config.storage.image_dir, max).await?;
        let image_id = self
            .image_manager()
            .import(&tag, file)
            .await
            .map_err(|e| Status::failed_precondition(e.to_string()))?;
        Ok(Response::new(LoadResponse { image_id }))
    }
}

pub(super) type Download = Pin<Box<dyn Stream<Item = Result<ArchiveChunk, Status>> + Send>>;
pub(super) fn download(file: std::fs::File) -> Download {
    let reader = ReaderStream::with_capacity(tokio::fs::File::from_std(file), 256 * 1024);
    Box::pin(reader.map(|bytes| {
        bytes
            .map(|chunk| ArchiveChunk {
                data: chunk.to_vec(),
                ..Default::default()
            })
            .map_err(io_error)
    }))
}

pub(super) async fn upload(
    mut stream: Streaming<ArchiveChunk>,
    directory: &std::path::Path,
    max: u64,
) -> Result<(String, std::fs::File), Status> {
    let header = stream
        .message()
        .await?
        .ok_or_else(|| Status::invalid_argument("missing upload header"))?;
    let mut left = header.length;
    if left > max {
        return Err(Status::resource_exhausted("archive exceeds size budget"));
    }
    if header.tag.is_empty() || header.tag.len() > 512 || !header.data.is_empty() || left == 0 {
        return Err(Status::invalid_argument(
            "expected a target and archive length",
        ));
    }
    let mut file = tokio::fs::File::from_std(tempfile::tempfile_in(directory).map_err(io_error)?);
    while let Some(chunk) = stream.message().await? {
        if !chunk.tag.is_empty()
            || chunk.length != 0
            || chunk.data.is_empty()
            || chunk.data.len() as u64 > left
        {
            return Err(Status::invalid_argument("invalid archive chunk"));
        }
        left -= chunk.data.len() as u64;
        file.write_all(&chunk.data).await.map_err(io_error)?;
    }
    if left != 0 {
        return Err(Status::invalid_argument("truncated upload"));
    }
    file.flush().await.map_err(io_error)?;
    Ok((header.tag, file.into_std().await))
}
