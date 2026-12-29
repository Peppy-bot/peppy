use std::net::{Ipv4Addr, SocketAddr};
use tokio::net::TcpSocket;

/// Holds a loopback port that nothing serves for as long as the returned
/// socket lives, and returns the socket with its port.
///
/// The socket is bound with `SO_REUSEADDR` and never listens. The system
/// refuses every connection to the port, so the endpoint is dead, and never
/// gives the port to an automatic bind (port 0) or to a connect as its source
/// port, so no other socket takes it while the caller waits. A port given
/// back to the system has no such guard: the next ephemeral listener can get
/// it.
///
/// One listener that names `127.0.0.1` and the port can still take it, when it
/// sets `SO_REUSEADDR` too, as `TcpListener::bind` and honez do. Linux lets two
/// such sockets share an address and port while at most one of them listens.
/// macOS refuses an address and port that is bound already, whatever the
/// option, and lets a listener name one address of a port that is held on
/// every address: the socket holds the port on every address.
pub fn hold_dead_loopback_port() -> (TcpSocket, u16) {
    let socket = TcpSocket::new_v4().expect("a TCP socket opens");
    socket.set_reuseaddr(true).expect("SO_REUSEADDR is set");
    socket
        .bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))
        .expect("the system has a free port");
    let port = socket
        .local_addr()
        .expect("a bound socket has an address")
        .port();
    (socket, port)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;
    use std::net::{TcpListener, TcpStream};

    #[test]
    fn a_held_port_refuses_a_connection() {
        let (_holder, port) = hold_dead_loopback_port();

        let error = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap_err();

        assert_eq!(error.kind(), ErrorKind::ConnectionRefused, "{error}");
    }

    /// `TcpListener::bind` sets `SO_REUSEADDR` on Unix.
    #[test]
    fn one_listener_that_names_a_held_port_serves_it() {
        let (_holder, port) = hold_dead_loopback_port();

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).expect("the port is free");
        let client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("the listener serves");
        let (_connection, peer) = listener.accept().expect("the connection arrives");
        assert_eq!(
            peer,
            client.local_addr().expect("the client has an address")
        );

        let error = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::AddrInUse, "{error}");
    }
}
