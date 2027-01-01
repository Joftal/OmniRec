//! HTTP/1 在轮询到 Body 错误时会立即丢弃尚未写出的数据。只在 SOOP 有序录制
//! 的异常边界等待本连接写缓冲排空。正常取片、正常结束和主动取消都不增加等待。
use std::io::{self, IoSlice};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use axum::extract::connect_info::Connected;
use axum::serve::{IncomingStream, Listener};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;

#[derive(Default)]
struct Pending {
    dirty: AtomicBool,
    flushed: Notify,
}

#[derive(Clone, Default)]
pub(super) struct Flush(Arc<Pending>);

impl Flush {
    pub(super) fn queued(&self) {
        self.0.dirty.store(true, Ordering::Release);
    }

    pub(super) async fn drain(&self) {
        let flushed = self.0.flushed.notified();
        if self.0.dirty.load(Ordering::Acquire) {
            flushed.await;
        }
    }
}

pub(super) struct SoopListener(pub(super) TcpListener);

pub(super) struct Connection {
    socket: TcpStream,
    flush: Flush,
}

impl Listener for SoopListener {
    type Io = Connection;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Connection, SocketAddr) {
        let (socket, addr) = Listener::accept(&mut self.0).await;
        (
            Connection {
                socket,
                flush: Flush::default(),
            },
            addr,
        )
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.0.local_addr()
    }
}

impl Connected<IncomingStream<'_, SoopListener>> for Flush {
    fn connect_info(stream: IncomingStream<'_, SoopListener>) -> Self {
        stream.io().flush.clone()
    }
}

impl AsyncRead for Connection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_read(cx, buf)
    }
}

impl AsyncWrite for Connection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.socket).poll_write(cx, buf)
    }

    fn is_write_vectored(&self) -> bool {
        self.socket.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.socket).poll_write_vectored(cx, bufs)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // Hyper 只在排空 HTTP 写缓冲后调用底层 flush。一次 write 成功可能只写了半片。
        let result = Pin::new(&mut self.socket).poll_flush(cx);
        if matches!(result, Poll::Ready(Ok(()))) && self.flush.0.dirty.swap(false, Ordering::AcqRel)
        {
            self.flush.0.flushed.notify_waiters();
        }
        result
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.socket).poll_shutdown(cx)
    }
}
