use super::transfer;
use nautilus::proto::runtime::v1::Mount;
use nautilus::proto::transfer::{
    workspace_client::WorkspaceClient, WorkspaceListRequest, WorkspaceRequest,
};
use std::path::PathBuf;
use tonic::transport::Channel;

#[derive(clap::Subcommand)]
pub(super) enum Command {
    /// Create an empty workspace
    Create { name: String },
    /// List published workspace names
    Ls,
    /// Copy a detached workspace into an independent new directory
    Clone { source: String, name: String },
    /// Write a checksummed tar snapshot of a detached workspace
    #[command(alias = "export")]
    Snapshot {
        name: String,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Restore a snapshot under a new name
    #[command(alias = "import")]
    Restore {
        name: String,
        #[arg(short, long)]
        input: PathBuf,
    },
    /// Delete a detached workspace
    Rm { name: String },
}

fn request(name: String) -> WorkspaceRequest {
    WorkspaceRequest {
        name,
        source: String::new(),
    }
}

pub(super) async fn mount(channel: Channel, name: String) -> anyhow::Result<Mount> {
    let host_path = WorkspaceClient::new(channel)
        .resolve(request(name))
        .await?
        .into_inner()
        .host_path;
    Ok(Mount {
        host_path,
        container_path: "/workspace".into(),
        ..Default::default()
    })
}

pub(super) async fn dispatch(channel: Channel, command: Command) -> anyhow::Result<()> {
    let mut client = WorkspaceClient::new(channel);
    match command {
        Command::Create { name } => {
            client.create(request(name)).await?;
        }
        Command::Clone { source, name } => {
            client.create(WorkspaceRequest { name, source }).await?;
        }
        Command::Rm { name } => {
            client.remove(request(name)).await?;
        }
        Command::Ls => {
            for name in client
                .list(WorkspaceListRequest {})
                .await?
                .into_inner()
                .names
            {
                println!("{name}");
            }
        }
        Command::Snapshot { name, output } => {
            let stream = client.snapshot(request(name)).await?.into_inner();
            transfer::download(stream, output).await?;
        }
        Command::Restore { name, input } => {
            client.restore(transfer::upload(input, name).await?).await?;
        }
    }
    Ok(())
}
