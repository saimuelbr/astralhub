//! local frontends carrying bytes via `IoBackend` (host or tunnel).

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

pub type IoFuture<'a, T> = Pin<Box<dyn Future<Output = io::Result<T>> + Send + 'a>>;

pub trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

pub type BoxStream = Box<dyn AsyncStream>;

pub trait IoBackend: Send + Sync {
    fn tcp_connect<'a>(&'a self, host: &'a str, port: u16) -> IoFuture<'a, BoxStream>;
}

#[derive(Default)]
pub struct DirectIo;

impl IoBackend for DirectIo {
    fn tcp_connect<'a>(&'a self, host: &'a str, port: u16) -> IoFuture<'a, BoxStream> {
        Box::pin(async move {
            let stream = TcpStream::connect((host, port)).await?;
            let _ = stream.set_nodelay(true);
            Ok(Box::new(stream) as BoxStream)
        })
    }
}

/// split a `host:port` authority into its parts. accepts `[::1]:443` form.
fn parse_authority(value: &str) -> Option<(String, u16)> {
    let value = value.trim();
    if let Some(rest) = value.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = tail.strip_prefix(':')?.parse().ok()?;
        return Some((host.to_string(), port));
    }
    let (host, port) = value.rsplit_once(':')?;
    Some((host.to_string(), port.parse().ok()?))
}

async fn read_until_double_crlf(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "eof in headers",
            ));
        }
        buf.push(byte[0]);
        if buf.len() > 16 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "headers too large",
            ));
        }
        if buf.ends_with(b"\r\n\r\n") {
            return Ok(buf);
        }
    }
}

/// http connect proxy; one task per connection.
pub struct HttpConnectProxy;

impl HttpConnectProxy {
    pub async fn serve(
        addr: SocketAddr,
        io: Arc<dyn IoBackend>,
    ) -> io::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
        let listener = TcpListener::bind(addr).await?;
        let bound = listener.local_addr()?;
        let handle = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let io = Arc::clone(&io);
                tokio::spawn(async move {
                    let _ = handle_connect(client, io).await;
                });
            }
        });
        Ok((bound, handle))
    }
}

async fn handle_connect(mut client: TcpStream, io: Arc<dyn IoBackend>) -> io::Result<()> {
    let head = read_until_double_crlf(&mut client).await?;
    let text = String::from_utf8_lossy(&head);
    let mut request_line = text.lines().next().unwrap_or_default().split_whitespace();
    let method = request_line.next().unwrap_or_default();
    let target = request_line.next().unwrap_or_default();
    if !method.eq_ignore_ascii_case("CONNECT") {
        client
            .write_all(b"HTTP/1.1 501 Not Implemented\r\nConnection: close\r\n\r\n")
            .await?;
        return Ok(());
    }
    let Some((host, port)) = parse_authority(target) else {
        client
            .write_all(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n")
            .await?;
        return Ok(());
    };
    let mut upstream = match io.tcp_connect(&host, port).await {
        Ok(stream) => stream,
        Err(error) => {
            tracing::warn!(%host, port, %error, "connect proxy upstream failed");
            let body = format!("upstream error: {error}");
            let response = format!(
                "HTTP/1.1 502 Bad Gateway\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            client.write_all(response.as_bytes()).await?;
            return Ok(());
        }
    };
    client
        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
        .await?;
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

pub trait UdpBackend: Send + Sync {
    fn udp_exchange<'a>(
        &'a self,
        host: &'a str,
        port: u16,
        datagram: &'a [u8],
    ) -> IoFuture<'a, (Vec<u8>, SocketAddr)>;
}

#[derive(Default)]
pub struct DirectUdp;

impl UdpBackend for DirectUdp {
    fn udp_exchange<'a>(
        &'a self,
        host: &'a str,
        port: u16,
        datagram: &'a [u8],
    ) -> IoFuture<'a, (Vec<u8>, SocketAddr)> {
        Box::pin(async move {
            let bind = if host.contains(':') {
                "[::]:0"
            } else {
                "0.0.0.0:0"
            };
            let socket = UdpSocket::bind(bind).await?;
            socket.connect((host, port)).await?;
            socket.send(datagram).await?;
            let mut buf = vec![0u8; 64 * 1024];
            let n = socket.recv(&mut buf).await?;
            buf.truncate(n);
            Ok((buf, socket.peer_addr()?))
        })
    }
}

/// udp relay; frames as `host:port|payload`.
pub struct UdpRelayProxy;

impl UdpRelayProxy {
    pub async fn serve(
        addr: SocketAddr,
        io: Arc<dyn UdpBackend>,
    ) -> io::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
        let socket = Arc::new(UdpSocket::bind(addr).await?);
        let bound = socket.local_addr()?;
        let handle = tokio::spawn(async move {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let Ok((n, peer)) = socket.recv_from(&mut buf).await else {
                    break;
                };
                let request = buf[..n].to_vec();
                let socket = Arc::clone(&socket);
                let io = Arc::clone(&io);
                tokio::spawn(async move {
                    let _ = relay_one(&socket, &io, &request, peer).await;
                });
            }
        });
        Ok((bound, handle))
    }
}

async fn relay_one(
    socket: &UdpSocket,
    io: &Arc<dyn UdpBackend>,
    request: &[u8],
    peer: SocketAddr,
) -> io::Result<()> {
    let Some(sep) = request.iter().position(|b| *b == b'|') else {
        return Ok(());
    };
    let authority = String::from_utf8_lossy(&request[..sep]);
    let Some((host, port)) = parse_authority(&authority) else {
        return Ok(());
    };
    let payload = &request[sep + 1..];
    let Ok((reply, _source)) = io.udp_exchange(&host, port, payload).await else {
        return Ok(());
    };
    socket.send_to(&reply, peer).await?;
    Ok(())
}

/// socks5 proxy (no-auth, connect only).
pub struct Socks5Proxy;

impl Socks5Proxy {
    pub async fn serve(
        addr: SocketAddr,
        io: Arc<dyn IoBackend>,
    ) -> io::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
        let listener = TcpListener::bind(addr).await?;
        let bound = listener.local_addr()?;
        let handle = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let io = Arc::clone(&io);
                tokio::spawn(async move {
                    let _ = handle_socks5(client, io).await;
                });
            }
        });
        Ok((bound, handle))
    }
}

async fn handle_socks5(mut client: TcpStream, io: Arc<dyn IoBackend>) -> io::Result<()> {
    // greeting: ver, nmethods, methods...
    let mut head = [0u8; 2];
    client.read_exact(&mut head).await?;
    if head[0] != 0x05 {
        return Ok(());
    }
    let mut methods = vec![0u8; head[1] as usize];
    client.read_exact(&mut methods).await?;
    if !methods.contains(&0x00) {
        client.write_all(&[0x05, 0xff]).await?;
        return Ok(());
    }
    client.write_all(&[0x05, 0x00]).await?;

    // request: ver, cmd, rsv, atyp, addr..., port
    let mut req = [0u8; 4];
    client.read_exact(&mut req).await?;
    let (host, port) = match req[3] {
        0x01 => {
            let mut addr = [0u8; 4];
            client.read_exact(&mut addr).await?;
            let host = std::net::Ipv4Addr::from(addr).to_string();
            (host, read_port(&mut client).await?)
        }
        0x03 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await?;
            let mut name = vec![0u8; len[0] as usize];
            client.read_exact(&mut name).await?;
            (
                String::from_utf8_lossy(&name).to_string(),
                read_port(&mut client).await?,
            )
        }
        0x04 => {
            let mut addr = [0u8; 16];
            client.read_exact(&mut addr).await?;
            let host = std::net::Ipv6Addr::from(addr).to_string();
            (host, read_port(&mut client).await?)
        }
        _ => {
            client
                .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await?;
            return Ok(());
        }
    };
    if req[1] != 0x01 {
        // only `connect` here; udp associate via relay.
        client
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await?;
        return Ok(());
    }
    let mut upstream = match io.tcp_connect(&host, port).await {
        Ok(stream) => stream,
        Err(_) => {
            client
                .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await?;
            return Ok(());
        }
    };
    client
        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await?;
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

async fn read_port(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<u16> {
    let mut bytes = [0u8; 2];
    stream.read_exact(&mut bytes).await?;
    Ok(u16::from_be_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn echo_tcp() -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 || stream.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn http_connect_tunnels_bytes() {
        let (echo_addr, echo) = echo_tcp().await;
        let (proxy_addr, proxy) =
            HttpConnectProxy::serve("127.0.0.1:0".parse().unwrap(), Arc::new(DirectIo))
                .await
                .unwrap();
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        let request = format!("CONNECT {echo_addr} HTTP/1.1\r\nHost: {echo_addr}\r\n\r\n");
        client.write_all(request.as_bytes()).await.unwrap();
        let head = read_until_double_crlf(&mut client).await.unwrap();
        assert!(String::from_utf8_lossy(&head).starts_with("HTTP/1.1 200"));
        client.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
        proxy.abort();
        echo.abort();
    }

    #[tokio::test]
    async fn http_connect_rejects_non_connect() {
        let (proxy_addr, proxy) =
            HttpConnectProxy::serve("127.0.0.1:0".parse().unwrap(), Arc::new(DirectIo))
                .await
                .unwrap();
        let mut client = TcpStream::connect(proxy_addr).await.unwrap();
        client
            .write_all(b"GET http://example.com/ HTTP/1.1\r\n\r\n")
            .await
            .unwrap();
        let head = read_until_double_crlf(&mut client).await.unwrap();
        assert!(String::from_utf8_lossy(&head).starts_with("HTTP/1.1 501"));
        proxy.abort();
    }

    async fn socks5_connect(proxy: SocketAddr, target: SocketAddr) -> TcpStream {
        let mut client = TcpStream::connect(proxy).await.unwrap();
        client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut greeting = [0u8; 2];
        client.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [0x05, 0x00]);
        let ip = match target.ip() {
            std::net::IpAddr::V4(v4) => v4.octets().to_vec(),
            std::net::IpAddr::V6(v6) => v6.octets().to_vec(),
        };
        let mut request = vec![0x05, 0x01, 0x00];
        if ip.len() == 4 {
            request.push(0x01);
        } else {
            request.push(0x04);
        }
        request.extend_from_slice(&ip);
        request.extend_from_slice(&target.port().to_be_bytes());
        client.write_all(&request).await.unwrap();
        let mut reply = [0u8; 10];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply[1], 0x00);
        client
    }

    #[tokio::test]
    async fn socks5_connect_tunnels_bytes() {
        let (echo_addr, echo) = echo_tcp().await;
        let (proxy_addr, proxy) =
            Socks5Proxy::serve("127.0.0.1:0".parse().unwrap(), Arc::new(DirectIo))
                .await
                .unwrap();
        let mut client = socks5_connect(proxy_addr, echo_addr).await;
        client.write_all(b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
        proxy.abort();
        echo.abort();
    }

    #[tokio::test]
    async fn udp_relay_forwards_and_returns_reply() {
        // echo udp server on loopback.
        let echo = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo.local_addr().unwrap();
        let echo_task = tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            if let Ok((n, peer)) = echo.recv_from(&mut buf).await {
                let _ = echo.send_to(&buf[..n], peer).await;
            }
        });
        let (relay_addr, relay) =
            UdpRelayProxy::serve("127.0.0.1:0".parse().unwrap(), Arc::new(DirectUdp))
                .await
                .unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let frame = format!("{echo_addr}|hello-udp");
        client.send_to(frame.as_bytes(), relay_addr).await.unwrap();
        let mut buf = [0u8; 1024];
        let n = tokio::time::timeout(std::time::Duration::from_secs(5), client.recv(&mut buf))
            .await
            .expect("timeout")
            .unwrap();
        assert_eq!(&buf[..n], b"hello-udp");
        relay.abort();
        echo_task.abort();
    }

    #[tokio::test]
    async fn direct_io_reports_connection_errors() {
        // port 1 on loopback is not listening here.
        let err = DirectIo.tcp_connect("127.0.0.1", 1).await;
        assert!(err.is_err());
    }
}
