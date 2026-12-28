//! What stands in for the provider: the tests' own bucket, behind TLS with a certificate made for the run,
//! as the shipped programs speak to nothing else. It lives in the pass's process, so it outlives the server.

use crate::slow_remote::tests::fake_s3::FakeS3;
use rustls::ServerConfig;
use rustls::pki_types::PrivateKeyDer;
use std::path::Path;
use std::sync::Arc;
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::Runtime;

pub(super) const NAME: &str = "copies";

pub(super) struct Bucket {
    s3: FakeS3,
    pub(super) endpoint: String,
    _rt: Runtime,
}

impl Bucket {
    /// `ca`: where the certificate goes, for `SSL_CERT_FILE`.
    pub(super) fn open(ca: &Path) -> Self {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let key = rcgen::KeyPair::generate().unwrap();
        let params = rcgen::CertificateParams::new(vec!["localhost".into()]).unwrap();
        let cert = params.self_signed(&key).unwrap();
        std::fs::write(ca, cert.pem()).unwrap();
        let key = PrivateKeyDer::Pkcs8(key.serialize_der().into());
        let tls = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], key)
            .unwrap();
        let tls = tokio_rustls::TlsAcceptor::from(Arc::new(tls));
        let rt = Runtime::new().unwrap();
        let (s3, port) = rt.block_on(async {
            let s3 = FakeS3::start(NAME).await;
            s3.state().lock_days = 30;
            let plain = s3.endpoint.trim_start_matches("http://").to_string();
            let front = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = front.local_addr().unwrap().port();
            tokio::spawn(async move {
                loop {
                    let (client, _) = front.accept().await.unwrap();
                    let (tls, plain) = (tls.clone(), plain.clone());
                    tokio::spawn(async move {
                        let mut client = tls.accept(client).await?;
                        let mut s3 = TcpStream::connect(plain).await?;
                        tokio::io::copy_bidirectional(&mut client, &mut s3).await
                    });
                }
            });
            (s3, port)
        });
        Self {
            s3,
            endpoint: format!("https://localhost:{port}"),
            _rt: rt,
        }
    }

    /// Objects larger than `bytes`, and all their bytes: a disk's copy is, and nothing else here.
    pub(super) fn larger_than(&self, bytes: usize) -> (usize, usize) {
        let s = self.s3.state();
        let all = s.objects.values().flatten();
        let sizes = all.filter_map(|v| Some(v.data.as_ref()?.len()));
        let large: Vec<_> = sizes.filter(|n| *n > bytes).collect();
        (large.len(), large.iter().sum())
    }
}
