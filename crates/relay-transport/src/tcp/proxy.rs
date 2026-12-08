//! The HTTP proxy of the TCP transport: `CONNECT host:port HTTP/1.1`.

use std::io;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The maximum size of the answer head of the proxy, in bytes.
const MAX_HEAD: usize = 16 * 1024;

/// Removes an `http://` scheme and a final `/` from a proxy address.
///
/// The errors do not show the proxy address, because it can hold a password.
pub(crate) fn proxy_authority(proxy: &str) -> io::Result<String> {
    let not_valid = |reason: &str| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("the proxy address {reason}"),
        )
    };
    // Look for user information first, so that no other error comes before it.
    if proxy.contains('@') {
        return Err(not_valid(
            "has a user name or password, which is not supported",
        ));
    }
    let rest = match proxy.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => rest,
        Some(_) => return Err(not_valid("has a scheme that is not supported; use http")),
        None => proxy,
    };
    let authority = rest.trim_end_matches('/');
    let not_host_port = || not_valid("is not host:port");
    if authority.contains('/') {
        return Err(not_host_port());
    }
    // The port is after the last colon. An IPv6 host is in brackets: `[::1]:3128`.
    let (host, port) = authority.rsplit_once(':').ok_or_else(not_host_port)?;
    let host_is_valid = if let Some(inner) = host.strip_prefix('[') {
        inner.strip_suffix(']').is_some_and(|ip| !ip.is_empty())
    } else {
        !host.is_empty() && !host.contains(':')
    };
    if !host_is_valid || port.parse::<u16>().is_err() {
        return Err(not_host_port());
    }
    Ok(authority.to_string())
}

/// Asks the proxy on `socket` for a tunnel to `host:port`.
/// It returns when the proxy answers `200`. Each other answer is an error.
pub(crate) async fn connect_tunnel(
    socket: &mut TcpStream,
    host: &str,
    port: u16,
) -> io::Result<()> {
    let target = if host.contains(':') {
        // An IPv6 address.
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
    socket.write_all(request.as_bytes()).await?;
    socket.flush().await?;

    // Read the head one byte at a time, so that no byte of the TLS handshake is lost.
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= MAX_HEAD {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the answer of the proxy is too large",
            ));
        }
        let byte = socket.read_u8().await.map_err(|error| {
            io::Error::new(
                io::ErrorKind::ConnectionAborted,
                format!("the proxy closed the connection: {error}"),
            )
        })?;
        head.push(byte);
    }
    let head = String::from_utf8_lossy(&head);
    let status_line = head.lines().next().unwrap_or_default();
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    let status = parts.next().unwrap_or_default();
    if version.starts_with("HTTP/1.") && status == "200" {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("the proxy refused the tunnel: {status_line}"),
        ))
    }
}
