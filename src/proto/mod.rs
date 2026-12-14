pub mod transfer {
    tonic::include_proto!("nautilus.transfer.v1");
}
pub mod runtime {
    // Upstream protobuf comments are copied verbatim into generated Rust.
    #[allow(clippy::doc_lazy_continuation, clippy::doc_overindented_list_items)]
    pub mod v1 {
        tonic::include_proto!("runtime.v1");
    }
}
