use std::{path::Path, process::Command, sync::Arc, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    time::timeout,
};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{AlertDescription, Error, ServerConfig, pki_types::PrivatePkcs8KeyDer},
};

use super::Transport;

const CA: &[u8] = include_bytes!("../../../../tests/fixtures/tls/ca.pem.fixture");
const TEST_HOST: &str = "localhost";
const CHILD: &str = "FOUNTAINDIVE_CA_TRUST_CHILD";

#[tokio::test]
async fn ssl_cert_file() {
    let case = std::env::var_os(CHILD);
    if case.as_deref().is_some_and(|case| case == "trusted") {
        check_both(TEST_HOST, None).await;
        check_both("127.0.0.1", Some(AlertDescription::BadCertificate)).await;
    } else if case.is_some() {
        check_both(TEST_HOST, Some(AlertDescription::UnknownCA)).await;
    } else {
        let dir = tempfile::tempdir().unwrap();
        let empty = dir.path().join("empty.pem");
        let malformed = dir.path().join("malformed.pem");
        std::fs::write(&empty, []).unwrap();
        std::fs::write(
            &malformed,
            b"-----BEGIN CERTIFICATE-----\n!\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        for path in [dir.path().join("missing.pem"), empty, malformed] {
            run_child("ssl_cert_file", "unusable", Some(&path));
        }

        // Key this requirement to the release version so dropping both TLS flags is detectable.
        let major = env!("CARGO_PKG_VERSION_MAJOR").parse::<u64>().unwrap();
        let minor = env!("CARGO_PKG_VERSION_MINOR").parse::<u64>().unwrap();
        if (major, minor) >= (0, 4) {
            let bundle = dir.path().join("trusted.pem");
            std::fs::write(&bundle, CA).unwrap();
            run_child("ssl_cert_file", "trusted", Some(&bundle));
        }
    }
}

#[tokio::test]
#[ignore = "install tests/fixtures/tls/ca.pem.fixture as a system root in a disposable environment"]
async fn system_ca_store() {
    if std::env::var_os(CHILD).is_some() {
        assert!(std::env::var_os("SSL_CERT_FILE").is_none());
        assert!(std::env::var_os("SSL_CERT_DIR").is_none());
        check_both(TEST_HOST, None).await;
    } else {
        run_child("system_ca_store", "native", None);
    }
}

fn run_child(test: &str, case: &str, ca_file: Option<&Path>) {
    // Cargo can set SSL_CERT_FILE itself. Clear both overrides for the native-store case.
    let (_, module) = module_path!().split_once("::").unwrap();
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .arg("--exact")
        .arg(format!("{module}::{test}"))
        .arg("--include-ignored")
        .env(CHILD, case)
        .env("NO_PROXY", "localhost,127.0.0.1")
        .env_remove("SSL_CERT_FILE")
        .env_remove("SSL_CERT_DIR");
    if let Some(path) = ca_file {
        command.env("SSL_CERT_FILE", path);
    }
    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed;"),
        "{test} ({ca_file:?}): {stdout}{}",
        String::from_utf8_lossy(&output.stderr),
    );
}

async fn check_both(host: &str, expected_alert: Option<AlertDescription>) {
    let cert = include_bytes!("../../../../tests/fixtures/tls/localhost.der").as_slice();
    let key = PrivatePkcs8KeyDer::from(
        include_bytes!("../../../../tests/fixtures/tls/localhost-test-key.der").as_slice(),
    );
    #[allow(deprecated, reason = "The v0.4.0 transport uses ring")]
    let provider = tokio_rustls::rustls::crypto::ring::default_provider();
    let config = ServerConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.into()], key.into())
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));

    for scheme in ["https", "wss"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "{scheme}://{host}:{}",
            listener.local_addr().unwrap().port()
        );
        let transport = Transport::new(&url, None, "authorization").unwrap();
        let client = async {
            if scheme == "wss" {
                transport.connect("").await.is_ok()
            } else {
                transport
                    .post("")
                    .send()
                    .await
                    .is_ok_and(|response| response.status() == 204)
            }
        };
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let result = acceptor.accept(socket).await;
            if let Some(expected) = expected_alert {
                let Err(error) = result else {
                    panic!("{url}: TLS accepted a certificate that should be rejected");
                };
                assert!(
                    matches!(
                        error.get_ref().and_then(|error| error.downcast_ref::<Error>()),
                        Some(Error::AlertReceived(alert)) if *alert == expected
                    ),
                    "{url}: expected {expected:?}, got {error}",
                );
                return;
            }
            let mut socket = result.unwrap_or_else(|error| panic!("{url}: {error}"));
            if scheme == "wss" {
                tokio_tungstenite::accept_async(socket).await.unwrap();
            } else {
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    assert_ne!(socket.read_buf(&mut request).await.unwrap(), 0);
                }
                socket
                    .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                    .await
                    .unwrap();
            }
        };
        let (success, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(client, server)
        })
        .await
        .unwrap_or_else(|_| panic!("{url}: loopback exchange timed out"));
        assert_eq!(success, expected_alert.is_none(), "{url}");
    }
}
