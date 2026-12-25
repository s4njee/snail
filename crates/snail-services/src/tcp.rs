//! Opening a connection to a mail server, through the SOCKS proxy when there is one
//! (backlogv2 S7.9).

use std::io::{Error, ErrorKind, Result};

use snail_core::proxy::{Route, mail_route};
use tokio::net::TcpStream;
use tokio_socks::tcp::Socks5Stream;

pub async fn connect(host: &str, port: u16) -> Result<TcpStream> {
    let host = host.trim_matches(['[', ']']);
    let proxy = match mail_route(host, port) {
        Route::Direct => return TcpStream::connect((host, port)).await,
        Route::Blocked => {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "The SOCKS proxy address in Settings is not usable.",
            ));
        }
        Route::Socks(proxy) => proxy,
    };
    let to_proxy = TcpStream::connect((proxy.host.as_str(), proxy.port))
        .await
        .map_err(|error| Error::new(error.kind(), format!("The proxy did not answer: {error}")))?;
    let stream = match &proxy.sign_in {
        Some((user, password)) => {
            Socks5Stream::connect_with_password_and_socket(to_proxy, (host, port), user, password)
                .await
        }
        None => Socks5Stream::connect_with_socket(to_proxy, (host, port)).await,
    };
    stream
        .map(Socks5Stream::into_inner)
        .map_err(|error| Error::other(format!("The proxy could not reach the server: {error}")))
}
