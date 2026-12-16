//! The native wire sees either USB loopback or a completed LAN TLS session.

use std::io::{self, Read, Write};
use std::net::{
    Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream, ToSocketAddrs,
};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, mpsc};
use std::time::Duration;

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{RootCertStore, ServerConfig};
use socket2::{Domain, Protocol, SockRef, Socket, TcpKeepalive, Type};
use tokio::runtime::{Builder, Runtime};
use tokio_rustls::TlsAcceptor;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);

/// USB listener and an optional device-bound mutually authenticated LAN listener.
#[derive(Debug)]
pub struct NativeListener {
    usb: TcpListener,
    lan: Option<LanListener>,
}

#[derive(Debug)]
struct LanListener {
    local_addr: SocketAddrV4,
    readable: mpsc::Receiver<(NativeStream, SocketAddr)>,
    _runtime: Runtime,
}

/// Native protocol transport after the corresponding trust check.
#[derive(Debug)]
pub enum NativeStream {
    /// The local adb reverse connection.
    Usb(TcpStream),
    /// A private endpoint of the authenticated TLS bridge.
    Lan(UnixStream),
}

impl NativeStream {
    /// Duplicate the stream handle for the protocol reader.
    pub fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Usb(stream) => stream.try_clone().map(Self::Usb),
            Self::Lan(stream) => stream.try_clone().map(Self::Lan),
        }
    }

    /// Close both directions and wake the protocol reader when a session is replaced.
    pub fn shutdown(&self) {
        let _ = match self {
            Self::Usb(stream) => stream.shutdown(Shutdown::Both),
            Self::Lan(stream) => stream.shutdown(Shutdown::Both),
        };
    }
}

impl Read for NativeStream {
    fn read(&mut self, data: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Usb(stream) => stream.read(data),
            Self::Lan(stream) => stream.read(data),
        }
    }
}

impl Write for NativeStream {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match self {
            Self::Usb(stream) => stream.write(data),
            Self::Lan(stream) => stream.write(data),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Usb(stream) => stream.flush(),
            Self::Lan(stream) => stream.flush(),
        }
    }
}

impl NativeListener {
    /// Bind loopback USB, adding TLS on the specified interface only when configured.
    pub fn bind(bind: &str, interface: Option<&str>) -> io::Result<Self> {
        let (usb_addr, lan) = match interface {
            Some(interface) => {
                let address = lan_address(bind, interface)?;
                let crypto = server_config_from_env()?;
                let lan = LanListener::bind(address, interface, crypto)?;
                (
                    SocketAddr::from((Ipv4Addr::LOCALHOST, address.port())),
                    Some(lan),
                )
            }
            None => {
                let address = bind
                    .to_socket_addrs()?
                    .find(|addr| addr.ip().is_loopback())
                    .ok_or_else(invalid_lan_bind)?;
                (address, None)
            }
        };
        let usb = TcpListener::bind(usb_addr)?;
        usb.set_nonblocking(true)?;
        Ok(Self { usb, lan })
    }

    /// Check the service's TLS credentials and local interface without claiming its port.
    pub fn check_lan_config(bind: &str, interface: &str) -> io::Result<()> {
        let address = lan_address(bind, interface)?;
        server_config_from_env()?;
        lan_socket(interface)?.bind(&SocketAddr::from((*address.ip(), 0)).into())
    }

    /// Report the address reachable by LAN discovery or the USB address in USB-only mode.
    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.lan
            .as_ref()
            .map_or_else(|| self.usb.local_addr(), |lan| Ok(lan.local_addr.into()))
    }

    /// Poll for a USB or authenticated LAN session without blocking the render loop.
    pub fn accept(&self) -> io::Result<(NativeStream, SocketAddr)> {
        match self.usb.accept() {
            Ok((stream, peer)) => {
                stream.set_nonblocking(false)?;
                stream.set_nodelay(true)?;
                stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
                let sock_ref = SockRef::from(&stream);
                let _ = sock_ref.set_send_buffer_size(512 * 1024);
                configure_keepalive(sock_ref)?;
                return Ok((NativeStream::Usb(stream), peer));
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(error),
        }
        self.lan
            .as_ref()
            .and_then(|lan| lan.readable.try_recv().ok())
            .ok_or_else(|| io::ErrorKind::WouldBlock.into())
    }
}

fn invalid_lan_bind() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "LAN requires --lan-interface and --bind with the interface's IPv4 address and port",
    )
}

fn lan_address(bind: &str, interface: &str) -> io::Result<SocketAddrV4> {
    let address = bind
        .parse::<SocketAddrV4>()
        .map_err(|_| invalid_lan_bind())?;
    if interface.is_empty()
        || address.ip().is_unspecified()
        || address.ip().is_loopback()
        || address.ip().is_broadcast()
        || address.ip().is_multicast()
        || address.port() == 0
    {
        return Err(invalid_lan_bind());
    }
    Ok(address)
}

fn lan_socket(interface: &str) -> io::Result<Socket> {
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))?;
    socket.bind_device(Some(interface.as_bytes()))?;
    Ok(socket)
}

#[allow(
    deprecated,
    reason = "Use the existing ring TLS provider with Android-compatible TLS 1.3 groups"
)]
fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn configure_keepalive(socket: SockRef<'_>) -> io::Result<()> {
    socket.set_tcp_keepalive(
        &TcpKeepalive::new()
            .with_time(Duration::from_secs(5))
            .with_interval(Duration::from_secs(2))
            .with_retries(3),
    )?;
    socket.set_tcp_user_timeout(Some(Duration::from_secs(12)))
}

fn server_config_from_env() -> io::Result<Arc<ServerConfig>> {
    fn path(variable: &str) -> io::Result<std::ffi::OsString> {
        std::env::var_os(variable)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("LAN requires {variable}"),
                )
            })
    }
    fn certs(variable: &str) -> io::Result<Vec<CertificateDer<'static>>> {
        let invalid = |_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Invalid LAN certificate file in {variable}"),
            )
        };
        CertificateDer::pem_file_iter(path(variable)?)
            .map_err(invalid)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(invalid)
    }
    let key = PrivateKeyDer::from_pem_file(path("SCHORL_TLS_KEY")?)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "Invalid SCHORL_TLS_KEY"))?;
    server_config(
        certs("SCHORL_TLS_CERT")?,
        key,
        certs("SCHORL_TLS_CLIENT_CA")?,
    )
}

fn server_config(
    certs: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
    client_cas: Vec<CertificateDer<'static>>,
) -> io::Result<Arc<ServerConfig>> {
    let mut roots = RootCertStore::empty();
    for ca in client_cas {
        roots.add(ca).map_err(io::Error::other)?;
    }
    let provider = crypto_provider();
    let verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&provider))
            .build()
            .map_err(io::Error::other)?;
    let config = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(io::Error::other)?
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs, key)
        .map_err(io::Error::other)?;
    Ok(Arc::new(config))
}

impl LanListener {
    fn bind(
        local_addr: SocketAddrV4,
        interface: &str,
        crypto: Arc<ServerConfig>,
    ) -> io::Result<Self> {
        let socket = lan_socket(interface)?;
        socket.set_reuse_address(true)?;
        socket.bind(&SocketAddr::from(local_addr).into())?;
        socket.listen(16)?;
        socket.set_nonblocking(true)?;
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let listener = {
            let _guard = runtime.enter();
            tokio::net::TcpListener::from_std(TcpListener::from(socket))?
        };
        let (ready, readable) = mpsc::sync_channel(1);
        runtime.spawn(accept_lan(listener, TlsAcceptor::from(crypto), ready));
        Ok(Self {
            local_addr,
            readable,
            _runtime: runtime,
        })
    }
}

async fn accept_lan(
    listener: tokio::net::TcpListener,
    tls: TlsAcceptor,
    ready: mpsc::SyncSender<(NativeStream, SocketAddr)>,
) {
    while let Ok((peer, address)) = listener.accept().await {
        let sock_ref = SockRef::from(&peer);
        let _ = sock_ref.set_send_buffer_size(512 * 1024);
        if peer.set_nodelay(true).is_err() || configure_keepalive(sock_ref).is_err() {
            continue;
        }
        let Ok(Ok(secure)) = tokio::time::timeout(HANDSHAKE_TIMEOUT, tls.accept(peer)).await else {
            continue;
        };
        // The application socket only exists once the client's certificate has been verified.
        let Ok((app, bridge)) = UnixStream::pair() else {
            continue;
        };
        if app.set_write_timeout(Some(WRITE_TIMEOUT)).is_err()
            || bridge.set_nonblocking(true).is_err()
        {
            continue;
        }
        let Ok(bridge) = tokio::net::UnixStream::from_std(bridge) else {
            continue;
        };
        if ready.try_send((NativeStream::Lan(app), address)).is_err() {
            continue;
        }
        tokio::spawn(async move {
            let (mut from_peer, mut to_peer) = tokio::io::split(secure);
            let (mut from_app, mut to_app) = bridge.into_split();
            tokio::select! {
                _ = tokio::io::copy(&mut from_peer, &mut to_app) => {},
                _ = tokio::io::copy(&mut from_app, &mut to_peer) => {},
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{
        BasicConstraints, Certificate, CertificateParams, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    };
    use rustls::ClientConfig;
    use rustls::pki_types::{PrivatePkcs8KeyDer, ServerName};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::TlsConnector;

    fn key_der(key: KeyPair) -> PrivateKeyDer<'static> {
        PrivatePkcs8KeyDer::from(key.serialize_der()).into()
    }

    fn ca() -> (Certificate, KeyPair) {
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = KeyPair::generate().unwrap();
        (params.self_signed(&key).unwrap(), key)
    }

    fn leaf(
        purpose: ExtendedKeyUsagePurpose,
        ca: &Certificate,
        issuer: &KeyPair,
    ) -> (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec!["localhost".into()]).unwrap();
        params.extended_key_usages.push(purpose);
        let cert = params.signed_by(&key, ca, issuer).unwrap();
        (vec![cert.der().clone(), ca.der().clone()], key_der(key))
    }

    fn connector(
        server_ca: &Certificate,
        identity: Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>,
    ) -> TlsConnector {
        let mut roots = RootCertStore::empty();
        roots.add(server_ca.der().clone()).unwrap();
        let builder = ClientConfig::builder_with_provider(crypto_provider())
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_root_certificates(roots);
        let config = match identity {
            Some((cert, key)) => builder.with_client_auth_cert(cert, key).unwrap(),
            None => builder.with_no_client_auth(),
        };
        TlsConnector::from(Arc::new(config))
    }

    #[test]
    fn raw_listener_is_loopback_only() {
        let listener = NativeListener::bind("127.0.0.1:0", None).unwrap();
        assert!(listener.local_addr().unwrap().ip().is_loopback());
        assert!(NativeListener::bind("0.0.0.0:0", None).is_err());
        assert!(NativeListener::bind("0.0.0.0:27189", Some("lo")).is_err());
        assert!(NativeListener::bind("127.0.0.1:27189", Some("lo")).is_err());
    }

    #[tokio::test]
    async fn failed_mutual_auth_never_admits_video_or_input() {
        let (trusted, issuer) = ca();
        let (untrusted, other_issuer) = ca();
        let (cert, key) = leaf(ExtendedKeyUsagePurpose::ServerAuth, &trusted, &issuer);
        let acceptor =
            TlsAcceptor::from(server_config(cert, key, vec![trusted.der().clone()]).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (tx, rx) = mpsc::sync_channel(1);
        let server = tokio::spawn(accept_lan(listener, acceptor, tx));

        for client in [
            connector(&trusted, None),
            connector(
                &trusted,
                Some(leaf(
                    ExtendedKeyUsagePurpose::ClientAuth,
                    &untrusted,
                    &other_issuer,
                )),
            ),
            connector(
                &untrusted,
                Some(leaf(ExtendedKeyUsagePurpose::ClientAuth, &trusted, &issuer)),
            ),
        ] {
            let wire = tokio::net::TcpStream::connect(address).await.unwrap();
            if let Ok(mut peer) = client
                .connect(ServerName::try_from("localhost").unwrap(), wire)
                .await
            {
                let _ = peer.write_all(b"input").await;
                let mut video = [0];
                let read = tokio::time::timeout(HANDSHAKE_TIMEOUT, peer.read(&mut video))
                    .await
                    .unwrap();
                assert!(!matches!(read, Ok(n) if n > 0));
            }
            assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        }

        let identity = leaf(ExtendedKeyUsagePurpose::ClientAuth, &trusted, &issuer);
        let wire = tokio::net::TcpStream::connect(address).await.unwrap();
        let mut peer = connector(&trusted, Some(identity))
            .connect(ServerName::try_from("localhost").unwrap(), wire)
            .await
            .unwrap();
        peer.write_all(b"input").await.unwrap();
        let app = tokio::task::spawn_blocking(move || {
            let (mut app, _) = rx.recv_timeout(HANDSHAKE_TIMEOUT).unwrap();
            let mut input = [0; 5];
            app.read_exact(&mut input).unwrap();
            assert_eq!(&input, b"input");
            app.write_all(b"video").unwrap();
            app
        });
        let mut video = [0; 5];
        tokio::time::timeout(HANDSHAKE_TIMEOUT, peer.read_exact(&mut video))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&video, b"video");
        drop(app.await.unwrap());
        server.abort();
    }
}
