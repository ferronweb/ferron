use tokio::io::{AsyncRead, AsyncWrite};

use pin_project_lite::pin_project;

use crate::ConnpoolItem;

#[cfg(unix)]
pin_project! {
    #[project = ConnectedSocketProj]
    pub enum ConnectedSocket {
        Tcp {
            #[pin]
            socket: zincio::net::PollTcpStream,
        },
        Unix {
            #[pin]
            socket: zincio::net::PollUnixStream,
        },
    }
}

#[cfg(not(unix))]
pin_project! {
    #[project = ConnectedSocketProj]
    pub enum ConnectedSocket {
        Tcp {
            #[pin]
            socket: zincio::net::PollTcpStream,
        },
    }
}

impl ConnectedSocket {
    pub async fn connect_tcp(addr: &str) -> Result<Self, std::io::Error> {
        let socket = zincio::net::TcpStream::connect(addr).await?;
        socket.set_nodelay(true)?;
        Ok(Self::Tcp {
            socket: socket.into_poll()?,
        })
    }

    #[cfg(unix)]
    pub async fn connect_unix(path: &str) -> Result<Self, std::io::Error> {
        Ok(Self::Unix {
            socket: zincio::net::UnixStream::connect(path).await?.into_poll()?,
        })
    }

    /// STUB: Intentional platform stub. Unix sockets are unavailable on non-Unix platforms;
    /// the full implementation is the `#[cfg(unix)]` variant above.
    #[cfg(not(unix))]
    pub async fn connect_unix(_path: &str) -> Result<Self, std::io::Error> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "Unix sockets are not supports on non-Unix platforms.",
        ))
    }
}

impl AsyncRead for ConnectedSocket {
    #[inline]
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.project() {
            ConnectedSocketProj::Tcp { socket } => socket.poll_read(cx, buf),
            #[cfg(unix)]
            ConnectedSocketProj::Unix { socket } => socket.poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ConnectedSocket {
    #[inline]
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.project() {
            ConnectedSocketProj::Tcp { socket } => socket.poll_write(cx, buf),
            #[cfg(unix)]
            ConnectedSocketProj::Unix { socket } => socket.poll_write(cx, buf),
        }
    }

    #[inline]
    fn poll_write_vectored(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.project() {
            ConnectedSocketProj::Tcp { socket } => socket.poll_write_vectored(cx, bufs),
            #[cfg(unix)]
            ConnectedSocketProj::Unix { socket } => socket.poll_write_vectored(cx, bufs),
        }
    }

    #[inline]
    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.project() {
            ConnectedSocketProj::Tcp { socket } => socket.poll_flush(cx),
            #[cfg(unix)]
            ConnectedSocketProj::Unix { socket } => socket.poll_flush(cx),
        }
    }

    #[inline]
    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.project() {
            ConnectedSocketProj::Tcp { socket } => socket.poll_shutdown(cx),
            #[cfg(unix)]
            ConnectedSocketProj::Unix { socket } => socket.poll_shutdown(cx),
        }
    }

    #[inline]
    fn is_write_vectored(&self) -> bool {
        match self {
            ConnectedSocket::Tcp { socket } => socket.is_write_vectored(),
            #[cfg(unix)]
            ConnectedSocket::Unix { socket } => socket.is_write_vectored(),
        }
    }
}

pub struct SendWrapBody<B> {
    inner: send_wrapper::SendWrapper<std::pin::Pin<Box<B>>>,
}

impl<B> SendWrapBody<B> {
    #[inline]
    pub fn new(inner: B) -> Self {
        Self {
            inner: send_wrapper::SendWrapper::new(Box::pin(inner)),
        }
    }
}

impl<B> http_body::Body for SendWrapBody<B>
where
    B: http_body::Body + 'static,
{
    type Data = B::Data;
    type Error = B::Error;

    #[inline]
    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        self.inner.as_mut().poll_frame(cx)
    }
}

pin_project_lite::pin_project! {
    pub struct TrackedBody<B> {
        #[pin]
        inner: B,
        _conn_item: ConnpoolItem
    }
}

impl<B> TrackedBody<B> {
    #[inline]
    pub fn new(inner: B, conn_item: ConnpoolItem) -> Self {
        Self {
            inner,
            _conn_item: conn_item,
        }
    }
}

impl<B> http_body::Body for TrackedBody<B>
where
    B: http_body::Body + 'static,
{
    type Data = B::Data;
    type Error = B::Error;

    #[inline]
    fn poll_frame(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Result<http_body::Frame<Self::Data>, Self::Error>>> {
        self.project().inner.poll_frame(cx)
    }
}

const MAX_ACCEL_REDIRECT_DRAIN_BYTES: usize = 64 * 1024;

/// Drain an `X-Accel-Redirect` response body before returning a keepalive
/// FastCGI connection to `connpool`.
///
/// Drops the pooled connection handle if draining encounters an error or
/// exceeds `64 KiB` so a dirty stream is never reused.
pub fn drain_accel_redirect_body<B>(body: B, mut conn_item: ConnpoolItem, keepalive: bool)
where
    B: http_body::Body<Data = bytes::Bytes> + 'static,
{
    if !keepalive {
        drop(body);
        drop(conn_item);
        return;
    }

    zincio::spawn(async move {
        let mut body = SendWrapBody::new(body);
        let mut drained = 0usize;
        let clean_eof = loop {
            match http_body_util::BodyExt::frame(&mut body).await {
                None => break true,
                Some(Ok(frame)) => {
                    if let Some(data) = frame.data_ref() {
                        drained = drained.saturating_add(data.len());
                        if drained > MAX_ACCEL_REDIRECT_DRAIN_BYTES {
                            break false;
                        }
                    }
                }
                Some(Err(_)) => break false,
            }
        };

        if !clean_eof {
            conn_item.inner_mut().take();
        }
        drop(body);
        drop(conn_item);
    });
}
