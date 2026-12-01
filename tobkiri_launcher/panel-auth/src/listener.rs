//! Bounded HTTP/1 transport for the Launcher's loopback panel.

use std::{
    convert::Infallible,
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use hyper::{
    Request, Response,
    body::{Body, Incoming},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::{sleep, timeout},
};
use tokio_util::sync::CancellationToken;

const MAX_CONNECTIONS: usize = 32;
const MAX_HEADERS: usize = 64;
const MAX_HEADER_SIZE: usize = 16 * 1024;
const MAX_BUFFER_SIZE: usize = 64 * 1024;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONNECTION_LIFETIME: Duration = Duration::from_secs(2 * 60);
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

/// A native HTTP/1 listener bound only to IPv4 loopback.
pub struct PanelListener {
    listener: TcpListener,
    local_addr: SocketAddr,
}

impl PanelListener {
    /// Bind the requested port on `127.0.0.1`; port zero asks the OS for a real port.
    pub async fn bind(port: u16) -> io::Result<Self> {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await?;
        let local_addr = listener.local_addr()?;
        if local_addr.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "panel listener did not bind to IPv4 loopback",
            ));
        }
        Ok(Self {
            listener,
            local_addr,
        })
    }

    /// Return the actual bound address, including the assigned port when binding port zero.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Serve HTTP/1 requests until shutdown, then drain or cancel accepted connections.
    pub async fn serve<H, F, B>(self, shutdown: CancellationToken, handler: H) -> io::Result<()>
    where
        H: Fn(IpAddr, Request<Incoming>) -> F + Send + Sync + 'static,
        F: Future<Output = Response<B>> + Send + 'static,
        B: Body<Data = Bytes> + Send + 'static,
        B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        let listener = self.listener;
        let handler = Arc::new(handler);
        let connection_shutdown = shutdown.child_token();
        let mut connections = JoinSet::new();
        let mut accept_error = None;

        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                _ = connections.join_next(), if !connections.is_empty() => {}
                accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                    match accepted {
                        Ok((stream, peer)) if peer.ip().is_loopback() => {
                            let handler = Arc::clone(&handler);
                            let connection_shutdown = connection_shutdown.child_token();
                            connections.spawn(serve_connection(
                                stream,
                                peer.ip(),
                                handler,
                                connection_shutdown,
                            ));
                        }
                        Ok((_stream, _peer)) => {}
                        Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                        Err(error) => {
                            accept_error = Some(error);
                            break;
                        }
                    }
                }
            }
        }

        drop(listener);
        connection_shutdown.cancel();
        let drained = timeout(SHUTDOWN_DRAIN_TIMEOUT, async {
            while connections.join_next().await.is_some() {}
        })
        .await;
        if drained.is_err() {
            connections.abort_all();
            while connections.join_next().await.is_some() {}
        }

        match accept_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

async fn serve_connection<H, F, B>(
    stream: TcpStream,
    peer_ip: IpAddr,
    handler: Arc<H>,
    shutdown: CancellationToken,
) where
    H: Fn(IpAddr, Request<Incoming>) -> F + Send + Sync + 'static,
    F: Future<Output = Response<B>> + Send + 'static,
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    let service = service_fn(move |request: Request<Incoming>| {
        let handler = Arc::clone(&handler);
        async move { Ok::<_, Infallible>((handler)(peer_ip, request).await) }
    });

    let mut builder = http1::Builder::new();
    builder
        .keep_alive(false)
        .max_headers(MAX_HEADERS)
        .max_header_size(MAX_HEADER_SIZE)
        .max_buf_size(MAX_BUFFER_SIZE)
        .header_read_timeout(HEADER_READ_TIMEOUT)
        .timer(TokioTimer::new());

    let mut connection = Box::pin(builder.serve_connection(TokioIo::new(stream), service));
    tokio::select! {
        _ = shutdown.cancelled() => {
            connection.as_mut().graceful_shutdown();
            let _ = timeout(SHUTDOWN_DRAIN_TIMEOUT, &mut connection).await;
        }
        _ = sleep(MAX_CONNECTION_LIFETIME) => {}
        _ = &mut connection => {}
    }
}

#[cfg(test)]
mod tests {
    use std::{
        pin::Pin,
        sync::Mutex,
        task::{Context, Poll},
    };

    use hyper::body::Frame;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::{mpsc, oneshot},
        time::timeout,
    };

    use super::*;

    struct SseBody {
        frames: mpsc::Receiver<Result<Frame<Bytes>, Infallible>>,
    }

    impl Body for SseBody {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            self: Pin<&mut Self>,
            context: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            self.get_mut().frames.poll_recv(context)
        }
    }

    #[tokio::test]
    async fn streams_first_sse_frame_and_drops_producer_on_shutdown() {
        let listener = PanelListener::bind(0).await.unwrap();
        let address = listener.local_addr();
        let shutdown = CancellationToken::new();
        let (frames, receiver) = mpsc::channel(1);
        let (release_second, second_gate) = oneshot::channel::<()>();
        let producer = tokio::spawn(async move {
            frames
                .send(Ok(Frame::data(Bytes::from_static(b"data: first\n\n"))))
                .await
                .unwrap();
            tokio::select! {
                _ = frames.closed() => {}
                Ok(()) = second_gate => {
                    frames
                        .send(Ok(Frame::data(Bytes::from_static(b"data: second\n\n"))))
                        .await
                        .unwrap();
                    frames.closed().await;
                }
            }
        });
        let receiver = Mutex::new(Some(receiver));
        let worker = tokio::spawn(listener.serve(shutdown.clone(), move |_peer, _request| {
            let frames = receiver.lock().unwrap().take().unwrap();
            std::future::ready(
                Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(SseBody { frames })
                    .unwrap(),
            )
        }));

        let mut peer = TcpStream::connect(address).await.unwrap();
        peer.write_all(
            format!("GET /events HTTP/1.1\r\nHost: {address}\r\nConnection: keep-alive\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();

        let first_response_bytes = timeout(Duration::from_secs(5), async {
            let mut received = Vec::new();
            let mut buffer = [0_u8; 256];
            loop {
                let count = peer.read(&mut buffer).await.unwrap();
                assert_ne!(count, 0, "connection closed before the first SSE frame");
                received.extend_from_slice(&buffer[..count]);
                if received
                    .windows(b"data: first\n\n".len())
                    .any(|window| window == b"data: first\n\n")
                {
                    break received;
                }
            }
        })
        .await
        .unwrap();
        let first_response = String::from_utf8_lossy(&first_response_bytes);
        assert!(first_response.contains("content-type: text/event-stream"));
        assert!(!first_response.contains("data: second\n\n"));

        shutdown.cancel();
        timeout(Duration::from_secs(8), producer)
            .await
            .expect("stream producer was not dropped during shutdown")
            .unwrap();
        drop(peer);
        timeout(Duration::from_secs(8), worker)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(release_second);
    }
}
