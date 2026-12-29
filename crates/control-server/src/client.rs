//! The connecting side of the pipe.

use std::io;
use std::time::Duration;

use argus_protocol::{
    CodecError, Envelope, ErrorCode, FrameDecoder, Reply, Request, Response, RpcError, Status,
    WatchEvent, encode,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(windows)]
use tokio::net::windows::named_pipe::ClientOptions;

use crate::server::{Connection, Keepalive};

/// `ERROR_FILE_NOT_FOUND`: no pipe by that name exists.
///
/// Spelled as a number rather than pulled in from `windows-sys`, because two
/// constants are not worth a dependency on a crate this size.
#[cfg(windows)]
const ERROR_FILE_NOT_FOUND: i32 = 2;

/// `ERROR_PIPE_BUSY`: the pipe exists, but every instance is taken.
///
/// Normal and transient. The server makes a new instance as soon as it accepts
/// each client, so this only happens in the brief window while it does.
#[cfg(windows)]
const ERROR_PIPE_BUSY: i32 = 231;

/// How long to keep retrying a busy pipe before giving up.
#[cfg(windows)]
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The pause between typing a line and pressing Enter. See [`Client::send_line`].
///
/// Only needs to be long enough for the two writes to reach the child as
/// separate reads; 100ms is far more than that and too short for a person to
/// notice.
pub const ENTER_GAP: Duration = Duration::from_millis(100);

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// Nothing is listening on the pipe: the engine is not running.
    ///
    /// Its own variant because it is by far the most common failure, and the
    /// right message for it ("start the engine") is completely different from
    /// the right message for anything else.
    #[error("the Argus engine is not running (nothing listening at {0})")]
    NotRunning(String),

    #[error("connection I/O failed")]
    Io(#[from] io::Error),

    #[error("could not frame the message")]
    Codec(#[from] CodecError),

    /// The engine answered, and the answer was an error.
    #[error(transparent)]
    Rpc(#[from] RpcError),

    /// The engine closed the connection without replying.
    #[error("the engine closed the connection")]
    Closed,

    /// The endpoint is served by a process running as another user.
    ///
    /// Not an engine to talk to: whoever took the name first gets everything a
    /// client sends. See `identity.rs`.
    #[error(
        "refusing to talk to {endpoint}: it is served by a process running as \
         {owner}, not as you. Another user may have taken the name; stop that \
         process, or start your engine on another pipe with --pipe"
    )]
    ForeignServer { endpoint: String, owner: String },

    /// Who serves the endpoint could not be established, so it is not trusted.
    #[error("refusing to talk to {endpoint}: could not check which user is serving it")]
    UnverifiedServer {
        endpoint: String,
        #[source]
        source: io::Error,
    },
}

impl ClientError {
    fn refused(endpoint: &str, refusal: crate::identity::Refusal) -> Self {
        let endpoint = endpoint.to_string();
        match refusal {
            crate::identity::Refusal::Foreign(owner) => Self::ForeignServer { endpoint, owner },
            crate::identity::Refusal::Unverified(source) => {
                Self::UnverifiedServer { endpoint, source }
            }
        }
    }
}

/// A connection to the engine.
///
/// Boxed rather than generic so that the type does not change shape depending
/// on how it got there. Every caller -- the CLI, the UI -- holds a `Client`
/// whichever transport is underneath, and one virtual call per read on an
/// interactive tool costs nothing worth measuring.
pub struct Client {
    stream: Box<dyn Connection>,
    decoder: FrameDecoder,
    buf: Vec<u8>,
    /// Dropped with the client, so a transport that has more to close than its
    /// stream gets the chance. See [`Keepalive`].
    _transport: Option<Box<dyn Keepalive>>,
}

impl Client {
    /// Connect, retrying briefly if the pipe is momentarily busy.
    #[cfg(windows)]
    pub async fn connect(name: &str) -> Result<Self, ClientError> {
        let deadline = tokio::time::Instant::now() + BUSY_TIMEOUT;

        let pipe = loop {
            match ClientOptions::new().open(name) {
                Ok(pipe) => break pipe,
                Err(e) if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => {
                    return Err(ClientError::NotRunning(name.to_string()));
                }
                Err(e)
                    if e.raw_os_error() == Some(ERROR_PIPE_BUSY)
                        && tokio::time::Instant::now() < deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(e) => return Err(e.into()),
            }
        };

        // Before a single byte is sent: is this our engine at all?
        crate::identity::verify_pipe_server(&pipe)
            .map_err(|refusal| ClientError::refused(name, refusal))?;

        // A pipe handle is the whole connection; dropping it is enough.
        Ok(Self::from_stream(Box::new(pipe), None))
    }

    /// Connect to the engine's socket.
    ///
    /// A Unix socket has no equivalent of a pipe being momentarily busy --
    /// the listener's backlog absorbs that -- so there is nothing to retry.
    /// What it does have is a file that outlives a dead engine, so a refused
    /// connection means the same thing a missing one does: nobody is serving.
    #[cfg(unix)]
    pub async fn connect(name: &str) -> Result<Self, ClientError> {
        match tokio::net::UnixStream::connect(name).await {
            Ok(stream) => {
                // Before a single byte is sent: is this our engine at all?
                crate::identity::verify_socket_server(&stream)
                    .map_err(|refusal| ClientError::refused(name, refusal))?;
                Ok(Self::from_stream(Box::new(stream), None))
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                Err(ClientError::NotRunning(name.to_string()))
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Wrap a stream that is already connected and past whatever handshake its
    /// transport needs.
    ///
    /// `transport` is anything that must outlive the stream and be dropped
    /// with it.
    pub(crate) fn from_stream(
        stream: Box<dyn Connection>,
        transport: Option<Box<dyn Keepalive>>,
    ) -> Self {
        Self {
            stream,
            decoder: FrameDecoder::new(),
            buf: vec![0u8; 8 * 1024],
            _transport: transport,
        }
    }

    /// Send one request and wait for its reply.
    ///
    /// An engine-side error comes back as `Err(ClientError::Rpc(..))`, so a
    /// caller can use `?` throughout and branch on the error code only where it
    /// matters.
    pub async fn call(&mut self, request: Request) -> Result<Reply, ClientError> {
        let frame = encode(&Envelope::new(request))?;
        self.stream.write_all(&frame).await?;

        match self.next_frame::<Response>().await? {
            Some(response) => Result::<Reply, RpcError>::from(response).map_err(ClientError::Rpc),
            None => Err(ClientError::Closed),
        }
    }

    /// Type a line into a session and press Enter, the way a person would.
    ///
    /// Two requests, not one. Text and Enter written together are read by most
    /// modern TUIs as a *paste*, and inside a paste Enter is just a newline: the
    /// line is typed and never submitted. Found by driving a real Claude Code
    /// session, where a prompt sat unsubmitted for a full minute. A person
    /// presses Enter as a separate keystroke, so this does too.
    ///
    /// Lives in the client rather than in each caller so the CLI and the UI
    /// cannot drift apart on it -- the lesson was expensive enough to learn once.
    pub async fn send_line(&mut self, id: &str, text: &str) -> Result<(), ClientError> {
        self.call(Request::SendText {
            id: id.to_string(),
            text: text.to_string(),
        })
        .await?;
        tokio::time::sleep(ENTER_GAP).await;
        // `\r`, not `\n`: Enter on a real terminal sends a carriage return, and
        // a program reading raw input may ignore a line feed entirely.
        self.call(Request::SendText {
            id: id.to_string(),
            text: "\r".to_string(),
        })
        .await?;
        Ok(())
    }

    /// Forget every session that has finished, leaving the lost ones.
    ///
    /// Lost sessions stay because they did not finish: they were running when
    /// an engine went down, and resuming is the way to get that work back. One
    /// tidy-up after a crash would otherwise throw away every conversation the
    /// crash interrupted.
    ///
    /// Not one request but a list and then one for each, so a session resumed
    /// in between is refused by the engine rather than caught up in it.
    pub async fn forget_finished(&mut self) -> Result<Forgotten, ClientError> {
        let sessions = match self.call(Request::List).await? {
            Reply::Sessions { sessions } => sessions,
            other => {
                return Err(ClientError::Rpc(RpcError::new(
                    ErrorCode::Internal,
                    format!("the engine answered `list` with {other:?}"),
                )));
            }
        };

        let mut result = Forgotten::default();
        let mut refusal = None;
        for session in sessions.iter().filter(|s| s.status == Status::Done) {
            if session.lost {
                result.lost += 1;
                continue;
            }
            let id = session.id.clone();
            match self.call(Request::Forget { id }).await {
                Ok(_) => result.forgotten += 1,
                // Resumed, or forgotten by someone else, since the list was
                // read. Either way there is no finished session left to forget.
                Err(ClientError::Rpc(error))
                    if matches!(
                        error.code,
                        ErrorCode::BadRequest | ErrorCode::UnknownSession
                    ) =>
                {
                    refusal = Some(error);
                }
                Err(error) => return Err(error),
            }
        }
        // An engine from before `forget` also answers `bad_request`, to every
        // one of them. Reporting that as "nothing to forget" would be a lie.
        match refusal {
            Some(error) if result.forgotten == 0 => Err(error.into()),
            _ => Ok(result),
        }
    }

    /// Start following a session's terminal.
    ///
    /// Takes the client by value: once the engine starts streaming, this
    /// connection carries nothing else. Open another `Client` to type into the
    /// session.
    pub async fn watch(mut self, id: &str) -> Result<Watcher, ClientError> {
        match self.call(Request::Watch { id: id.to_string() }).await? {
            Reply::Watching => Ok(Watcher { client: self }),
            other => Err(ClientError::Rpc(RpcError::new(
                ErrorCode::Internal,
                format!("the engine answered `watch` with {other:?}"),
            ))),
        }
    }

    /// The next complete frame, reading as much as it takes. `None` when the
    /// engine closes the connection between frames.
    async fn next_frame<T: serde::de::DeserializeOwned>(
        &mut self,
    ) -> Result<Option<T>, ClientError> {
        loop {
            if let Some(frame) = self.decoder.next_frame::<T>()? {
                return Ok(Some(frame));
            }
            let n = self.stream.read(&mut self.buf).await?;
            if n == 0 {
                return Ok(None);
            }
            self.decoder.push(&self.buf[..n]);
        }
    }
}

/// What [`Client::forget_finished`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Forgotten {
    /// Sessions taken off the list.
    pub forgotten: usize,
    /// Lost sessions left on it.
    pub lost: usize,
}

/// A connection that is following a session. See [`Client::watch`].
///
/// Dropping it hangs up, which is how the engine learns to stop sending.
pub struct Watcher {
    client: Client,
}

impl Watcher {
    /// The next event, waiting as long as the session stays quiet.
    ///
    /// `None` once the engine has closed the stream, which it does straight
    /// after [`WatchEvent::Ended`].
    pub async fn next(&mut self) -> Result<Option<WatchEvent>, ClientError> {
        self.client.next_frame().await
    }
}
