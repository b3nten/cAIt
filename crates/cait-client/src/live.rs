use crate::{
    Client, ClientCommand, Command, Error, Event, History, Result, ServerEvent, ServerItem,
    SessionSnapshot, ThreadId,
};
use cait_protocol::{MAX_FRAME, http::*};
use futures_util::{SinkExt, StreamExt};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use serde::{Serialize, de::DeserializeOwned};
use std::{io, time::Duration};
use tokio::time::timeout;
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        protocol::{Role, WebSocketConfig},
    },
};

struct Socket {
    stream: WebSocketStream<TokioIo<Upgraded>>,
    chunks: Vec<u8>,
}

impl Socket {
    async fn send(&mut self, value: &impl Serialize) -> Result<()> {
        let text = serde_json::to_string(value).map_err(|_| Error::Protocol)?;
        if text.len() > MAX_FRAME {
            return Err(Error::Server("command exceeds size limit".into()));
        }
        timeout(
            Duration::from_secs(60),
            self.stream.send(Message::Text(text.into())),
        )
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
        .map_err(io::Error::other)?;
        Ok(())
    }

    async fn snapshot_record<T: DeserializeOwned>(&mut self) -> Result<T> {
        timeout(Duration::from_secs(60), self.read())
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?
    }

    async fn read<T: DeserializeOwned>(&mut self) -> Result<T> {
        loop {
            let frame = self
                .stream
                .next()
                .await
                .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?
                .map_err(io::Error::other)?;
            match frame {
                Message::Text(text) if self.chunks.is_empty() => {
                    return serde_json::from_str(&text).map_err(|_| Error::Protocol);
                }
                Message::Binary(part) if part.is_empty() => {
                    return serde_json::from_slice(&std::mem::take(&mut self.chunks))
                        .map_err(|_| Error::Protocol);
                }
                Message::Binary(part) if self.chunks.len() + part.len() <= MAX_RECORD => {
                    self.chunks.extend_from_slice(&part);
                }
                Message::Ping(_) | Message::Pong(_) => continue,
                Message::Close(_) => {
                    return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
                }
                _ => return Err(Error::Protocol),
            }
        }
    }
}

impl Client {
    pub(crate) async fn open_session(&self, open: Open) -> Result<Session> {
        let reply = self.request(hyper::Method::GET, LIVE, vec![]).await?;
        let upgrade = hyper::upgrade::on(reply.response)
            .await
            .map_err(io::Error::other)?;
        let config = WebSocketConfig::default()
            .max_frame_size(Some(CHUNK_SIZE))
            .max_message_size(Some(CHUNK_SIZE));
        let stream =
            WebSocketStream::from_raw_socket(TokioIo::new(upgrade), Role::Client, Some(config))
                .await;
        let mut socket = Socket {
            stream,
            chunks: Vec::new(),
        };
        socket.send(&open).await?;
        let (id, options, count, turn, pending, active) = match socket.snapshot_record().await? {
            Snapshot::Start {
                id,
                options,
                count,
                turn,
                pending,
                active,
            } => (id, options, count, turn, pending, active),
            Snapshot::Error { error } => return Err(Error::Server(error)),
            _ => return Err(Error::Protocol),
        };
        if let Open::Attach { id: expected } = open
            && expected != id
        {
            return Err(Error::Protocol);
        }
        let mut items: Vec<ServerItem> = Vec::with_capacity(count);
        for _ in 0..count {
            items.push(socket.snapshot_record().await?);
        }
        if !matches!(socket.snapshot_record().await?, Snapshot::End) {
            return Err(Error::Protocol);
        }
        Ok(Session {
            active_at_attach: active,
            snapshot: SessionSnapshot {
                id,
                options,
                history: History::from_items(items),
                turn,
                pending,
            },
            socket,
        })
    }
}

/// The snapshot is from the instant of attachment; subsequent events are live.
/// Dropping this value detaches without cancelling work on the server.
pub struct Session {
    active_at_attach: bool,
    snapshot: SessionSnapshot,
    socket: Socket,
}
impl Session {
    pub fn id(&self) -> ThreadId {
        self.snapshot.id
    }
    pub fn active_at_attach(&self) -> bool {
        self.active_at_attach
    }
    pub fn snapshot(&self) -> &SessionSnapshot {
        &self.snapshot
    }
    pub async fn send(&mut self, command: Command) -> Result<()> {
        self.socket.send(&ClientCommand::Agent(command)).await
    }
    pub async fn say(&mut self, text: impl Into<String>) -> Result<()> {
        self.send(Command::Say { text: text.into() }).await
    }
    pub async fn interject(&mut self, text: impl Into<String>) -> Result<()> {
        self.send(Command::Interject { text: text.into() }).await
    }
    pub async fn drop_queued(&mut self, id: cait_protocol::QueueId) -> Result<()> {
        self.send(Command::DropQueued { id }).await
    }
    pub async fn retry(&mut self) -> Result<()> {
        self.send(Command::Retry).await
    }
    pub async fn compact(&mut self, instructions: impl Into<String>) -> Result<()> {
        self.send(Command::Compact {
            instructions: instructions.into(),
        })
        .await
    }
    pub async fn decide(&mut self, id: u64, allow: bool) -> Result<()> {
        self.socket.send(&ClientCommand::Decide { id, allow }).await
    }
    pub async fn next_event(&mut self) -> Result<ServerEvent> {
        self.socket.read().await
    }
    pub async fn next(&mut self) -> Result<Event> {
        loop {
            if let ServerEvent::Agent(event) = self.next_event().await? {
                return Ok(event);
            }
        }
    }
}
