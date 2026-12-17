//! The relay over real TLS on sockets too small for the message. Plain TCP or an in-memory
//! duplex cannot show a missing flush: only a TLS stream accepts bytes it has not yet sent.

use std::sync::Arc;
use std::time::Duration;

use jkbase_wsproxy::relay_bidirectional;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector, client, server};

/// Far below every message size that must get through, so rustls has to queue ciphertext.
const SOCK_BUF: u32 = 8 * 1024;
/// No progress for this long means the tail is stranded, not slow.
const STALL: Duration = Duration::from_secs(5);

/// A TLS connection whose two sockets have tiny buffers: (server end, client end).
async fn tight_tls_pair() -> (server::TlsStream<TcpStream>, client::TlsStream<TcpStream>) {
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".into()]).unwrap();
    let cert: CertificateDer = ck.cert.der().clone();
    let key = PrivateKeyDer::Pkcs8(ck.key_pair.serialize_der().into());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_cfg = rustls::ServerConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key)
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert).unwrap();
    let client_cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();

    // Accepted sockets inherit the listener's buffer sizes.
    let listener = tight_socket();
    listener.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = listener.listen(1).unwrap();
    let addr = listener.local_addr().unwrap();
    let accept = async {
        let (tcp, _) = listener.accept().await.unwrap();
        TlsAcceptor::from(Arc::new(server_cfg)).accept(tcp).await.unwrap()
    };
    let connect = async {
        let tcp = tight_socket().connect(addr).await.unwrap();
        TlsConnector::from(Arc::new(client_cfg))
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .unwrap()
    };
    tokio::join!(accept, connect)
}

fn tight_socket() -> TcpSocket {
    let s = TcpSocket::new_v4().unwrap();
    s.set_send_buffer_size(SOCK_BUF).unwrap();
    s.set_recv_buffer_size(SOCK_BUF).unwrap();
    s
}

async fn tcp_pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (near, far) = tokio::join!(TcpStream::connect(addr), listener.accept());
    (near.unwrap(), far.unwrap().0)
}

/// `from` sends one message and then stays open and silent; returns how much of it a
/// slow-reading `to` receives before the stream stalls.
async fn deliver<S, R>(mut from: S, mut to: R, size: usize) -> usize
where
    S: AsyncRead + AsyncWrite + Unpin,
    R: AsyncRead + AsyncWrite + Unpin,
{
    let msg: Vec<u8> = (0..size).map(|i| (i % 251) as u8).collect();
    let send = async {
        from.write_all(&msg).await.unwrap();
        from.flush().await.unwrap();
    };
    let recv = async {
        let mut got = Vec::with_capacity(size);
        let mut buf = [0u8; 4096];
        while got.len() < size {
            // Drain slower than the relay fills, as a distant client does.
            tokio::time::sleep(Duration::from_millis(2)).await;
            match tokio::time::timeout(STALL, to.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => got.extend_from_slice(&buf[..n]),
                _ => break,
            }
        }
        assert!(got[..] == msg[..got.len()], "relay corrupted the stream");
        got.len()
    };
    // `from` outlives the read, so no EOF (whose shutdown would flush) can hide a stall.
    tokio::join!(send, recv).1
}

const SIZES: [usize; 4] = [20_000, 50_000, 130_000, 250_000];

#[tokio::test]
async fn large_message_reaches_a_tls_client_when_the_backend_goes_quiet() {
    for size in SIZES {
        let (edge, client) = tight_tls_pair().await;
        let (edge_backend, backend) = tcp_pair().await;
        let relay = tokio::spawn(relay_bidirectional(edge, edge_backend, Duration::from_secs(600)));
        assert_eq!(deliver(backend, client, size).await, size, "{size}-byte message");
        relay.abort();
    }
}

#[tokio::test]
async fn large_message_reaches_a_tls_backend_when_the_client_goes_quiet() {
    for size in SIZES {
        let (backend, edge_backend) = tight_tls_pair().await;
        let (edge, client) = tcp_pair().await;
        let relay = tokio::spawn(relay_bidirectional(edge, edge_backend, Duration::from_secs(600)));
        assert_eq!(deliver(client, backend, size).await, size, "{size}-byte message");
        relay.abort();
    }
}
