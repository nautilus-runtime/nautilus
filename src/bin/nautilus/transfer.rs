use futures::{stream, StreamExt};
use nautilus::proto::transfer::{
    image_transfer_client::ImageTransferClient, ArchiveChunk, SaveRequest,
};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use tokio_util::io::ReaderStream;
use tonic::transport::Channel;

pub(super) async fn save(channel: Channel, image: String, output: PathBuf) -> anyhow::Result<()> {
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let (file, temp) = tempfile::NamedTempFile::new_in(parent)?.into_parts();
    let mut file = tokio::fs::File::from_std(file);
    let mut stream = ImageTransferClient::new(channel)
        .save(SaveRequest { image })
        .await?
        .into_inner();
    while let Some(chunk) = stream.message().await? {
        file.write_all(&chunk.data).await?;
    }
    file.flush().await?;
    temp.persist_noclobber(&output)?;
    println!("Saved {}", output.display());
    Ok(())
}

pub(super) async fn load(channel: Channel, input: PathBuf, tag: String) -> anyhow::Result<()> {
    let file = tokio::fs::File::open(input).await?;
    let length = file.metadata().await?.len();
    let header = ArchiveChunk {
        tag,
        length,
        data: vec![],
    };
    let chunks = ReaderStream::with_capacity(file, 256 * 1024).map(|bytes| {
        // A read failure produces an invalid empty chunk and aborts publication.
        ArchiveChunk {
            data: bytes.unwrap_or_default().to_vec(),
            ..Default::default()
        }
    });
    let result = ImageTransferClient::new(channel)
        .load(stream::once(async move { header }).chain(chunks))
        .await?
        .into_inner();
    println!("Loaded {}", result.image_id);
    Ok(())
}
