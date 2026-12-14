//! NRI multiplex carries two independent ttrpc byte streams on a Unix socket.
//! A mux frame may split a ttrpc message or contain several of them.
use bytes::{Buf, BufMut, BytesMut};
use prost::Message;
use std::io::{self, Error, ErrorKind};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

const PLUGIN: u32 = 1;
const RUNTIME: u32 = 2;
const REQUEST: u8 = 1;
const RESPONSE: u8 = 2;
const HEADER: usize = 10;
const LIMIT: usize = 4 << 20;

#[derive(Message)]
struct Request {
    #[prost(string, tag = "1")]
    service: String,
    #[prost(string, tag = "2")]
    method: String,
    #[prost(bytes, tag = "3")]
    payload: Vec<u8>,
    #[prost(int64, tag = "4")]
    timeout_nano: i64,
}

#[derive(Message)]
struct Status {
    #[prost(int32, tag = "1")]
    code: i32,
    #[prost(string, tag = "2")]
    message: String,
}

#[derive(Message)]
pub(super) struct Reply {
    #[prost(message, optional, tag = "1")]
    status: Option<Status>,
    #[prost(bytes, tag = "2")]
    payload: Vec<u8>,
}

impl Reply {
    pub fn result(self) -> io::Result<Vec<u8>> {
        if let Some(s) = self.status.filter(|s| s.code != 0) {
            return Err(Error::other(format!(
                "plugin returned {}: {}",
                s.code, s.message
            )));
        }
        Ok(self.payload)
    }
}

struct Packet {
    channel: u32,
    id: u32,
    kind: u8,
    body: BytesMut,
}

pub(super) struct Wire {
    socket: BufReader<UnixStream>,
    streams: [BytesMut; 2],
    next: u32,
}

fn invalid(reason: &str) -> Error {
    Error::new(ErrorKind::InvalidData, reason)
}

impl Wire {
    pub fn new(socket: UnixStream) -> Self {
        Self {
            socket: BufReader::new(socket),
            streams: Default::default(),
            next: 1,
        }
    }

    pub async fn readable(&mut self) -> io::Result<()> {
        if self.streams.iter().any(|buf| !buf.is_empty()) {
            return Ok(());
        }
        self.socket.fill_buf().await.map(|_| ())
    }

    async fn read(&mut self) -> io::Result<Packet> {
        loop {
            for (i, buf) in self.streams.iter_mut().enumerate() {
                if buf.len() < HEADER {
                    continue;
                }
                let len = (&buf[..]).get_u32() as usize;
                if len > LIMIT {
                    return Err(invalid("oversized ttrpc message"));
                }
                if buf.len() < HEADER + len {
                    continue;
                }
                buf.advance(4);
                let id = buf.get_u32();
                let kind = buf.get_u8();
                if buf.get_u8() != 0 || id % 2 != 1 {
                    return Err(invalid("invalid unary ttrpc header"));
                }
                return Ok(Packet {
                    channel: i as u32 + 1,
                    id,
                    kind,
                    body: buf.split_to(len),
                });
            }
            let channel = self.socket.read_u32().await?;
            let len = self.socket.read_u32().await? as usize;
            if !matches!(channel, PLUGIN | RUNTIME) || !(1..=LIMIT + HEADER).contains(&len) {
                return Err(invalid("invalid NRI multiplex frame"));
            }
            let buf = &mut self.streams[channel as usize - 1];
            let start = buf.len();
            buf.resize(start + len, 0);
            self.socket.read_exact(&mut buf[start..]).await?;
        }
    }

    async fn send(&mut self, channel: u32, id: u32, kind: u8, msg: impl Message) -> io::Result<()> {
        let len = msg.encoded_len();
        if len > LIMIT {
            return Err(invalid("oversized outgoing ttrpc message"));
        }
        let mut buf = BytesMut::with_capacity(8 + HEADER + len);
        buf.put_u32(channel);
        buf.put_u32((HEADER + len) as u32);
        buf.put_u32(len as u32);
        buf.put_u32(id);
        buf.put_u8(kind);
        buf.put_u8(0);
        msg.encode(&mut buf).map_err(Error::other)?;
        self.socket.get_mut().write_all(&buf).await
    }

    pub async fn register(&mut self) -> io::Result<super::api::RegisterPluginRequest> {
        let pkt = self.read().await?;
        if pkt.channel != RUNTIME || pkt.kind != REQUEST {
            return Err(invalid("expected plugin registration"));
        }
        let req = Request::decode(pkt.body)?;
        if req.service != "nri.pkg.api.v1alpha1.Runtime" || req.method != "RegisterPlugin" {
            return Err(invalid("expected RegisterPlugin"));
        }
        let reg = super::api::RegisterPluginRequest::decode(&*req.payload)?;
        if reg.plugin_idx.len() != 2
            || !reg.plugin_idx.bytes().all(|b| b.is_ascii_digit())
            || reg.plugin_name.is_empty()
            || reg.plugin_name.len() > 128
            || reg.plugin_name.chars().any(char::is_control)
        {
            return Err(invalid("invalid NRI plugin identity"));
        }
        self.send(RUNTIME, pkt.id, RESPONSE, Reply::default())
            .await?;
        Ok(reg)
    }

    async fn reject(&mut self, pkt: Packet) -> io::Result<()> {
        if pkt.channel != RUNTIME || pkt.kind != REQUEST {
            return Err(invalid("unexpected NRI message"));
        }
        self.send(
            RUNTIME,
            pkt.id,
            RESPONSE,
            Reply {
                status: Some(Status {
                    code: 12,
                    message: "unsupported NRI request or nested callback".into(),
                }),
                payload: vec![],
            },
        )
        .await
    }

    pub async fn unsolicited(
        &mut self,
    ) -> io::Result<Option<(u32, super::api::UpdateContainersRequest)>> {
        let pkt = self.read().await?;
        if pkt.channel == RUNTIME && pkt.kind == REQUEST {
            let req = Request::decode(&pkt.body[..])?;
            if req.service == "nri.pkg.api.v1alpha1.Runtime" && req.method == "UpdateContainers" {
                return Ok(Some((
                    pkt.id,
                    super::api::UpdateContainersRequest::decode(&*req.payload)?,
                )));
            }
        }
        self.reject(pkt).await?;
        Ok(None)
    }

    pub async fn respond_update(
        &mut self,
        id: u32,
        response: Result<super::api::UpdateContainersResponse, &'static str>,
    ) -> io::Result<()> {
        let reply = match response {
            Ok(r) => Reply {
                status: None,
                payload: r.encode_to_vec(),
            },
            Err(message) => Reply {
                status: Some(Status {
                    code: 9,
                    message: message.into(),
                }),
                payload: Vec::new(),
            },
        };
        self.send(RUNTIME, id, RESPONSE, reply).await
    }

    pub async fn call(&mut self, method: &str, payload: Vec<u8>) -> io::Result<Reply> {
        let id = self.next;
        self.next = self.next.wrapping_add(2);
        self.send(
            PLUGIN,
            id,
            REQUEST,
            Request {
                service: "nri.pkg.api.v1alpha1.Plugin".into(),
                method: method.into(),
                payload,
                timeout_nano: super::TIMEOUT.as_nanos() as i64,
            },
        )
        .await?;
        loop {
            let pkt = self.read().await?;
            if pkt.channel == PLUGIN && pkt.kind == RESPONSE && pkt.id == id {
                return Ok(Reply::decode(pkt.body)?);
            }
            self.reject(pkt).await?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn fragmented_and_coalesced_frames_have_independent_channels() {
        let (mut tx, rx) = UnixStream::pair().unwrap();
        let mut wire = Wire::new(rx);
        // A split runtime request, interleaved with two plugin replies.
        for (channel, data) in [
            (RUNTIME, &b"\0\0\0\x01\0"[..]),
            (
                PLUGIN,
                &b"\0\0\0\x01\0\0\0\x01\x02\0A\0\0\0\x01\0\0\0\x03\x02\0B"[..],
            ),
            (RUNTIME, &b"\0\0\x01\x01\0C"[..]),
        ] {
            tx.write_u32(channel).await.unwrap();
            tx.write_u32(data.len() as u32).await.unwrap();
            tx.write_all(data).await.unwrap();
        }
        for (channel, id, body) in [(PLUGIN, 1, b'A'), (PLUGIN, 3, b'B'), (RUNTIME, 1, b'C')] {
            let pkt = wire.read().await.unwrap();
            assert_eq!(
                (pkt.channel, pkt.id, pkt.body[..].to_vec()),
                (channel, id, vec![body])
            );
        }
    }

    #[tokio::test]
    async fn reject_invalid_frames_before_reading_payload() {
        for (channel, len) in [
            (0, 1),
            (3, 1),
            (RUNTIME, 0),
            (PLUGIN, (LIMIT + HEADER + 1) as u32),
        ] {
            let (mut tx, rx) = UnixStream::pair().unwrap();
            tx.write_u32(channel).await.unwrap();
            tx.write_u32(len).await.unwrap();
            drop(tx);
            assert!(
                matches!(Wire::new(rx).read().await,Err(e) if e.kind()==ErrorKind::InvalidData)
            );
        }
    }

    #[tokio::test]
    async fn reject_unmatched_response_and_unknown_requests() {
        let (tx, rx) = UnixStream::pair().unwrap();
        let mut peer = Wire::new(tx);
        let mut wire = Wire::new(rx);
        peer.send(RUNTIME, 1, REQUEST, Request::default())
            .await
            .unwrap();
        wire.unsolicited().await.unwrap();
        let reply = Reply::decode(peer.read().await.unwrap().body).unwrap();
        assert_eq!(reply.status.unwrap().code, 12);
        peer.send(PLUGIN, 3, RESPONSE, Reply::default())
            .await
            .unwrap();
        assert_eq!(
            wire.call("Configure", vec![]).await.unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
}
