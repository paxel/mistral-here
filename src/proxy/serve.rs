//! The proxy's network side: accept redirected connections, find where they
//! were going, and either splice them through or open them up.

use std::collections::HashMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use rustls::{ClientConfig, RootCertStore, ServerConfig};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use super::ProxyConfig;
use super::ca::{Ca, leaf};
use super::http::Rewriter;
use super::sni::{Hello, client_hello};

/// How long the proxy waits for a client's first bytes before it passes the
/// connection through (protocols where the server speaks first).
const FIRST_BYTES: Duration = Duration::from_millis(800);
/// The most the proxy reads while looking for a server name.
const HELLO_LIMIT: usize = 16 * 1024;

struct State {
    cfg: ProxyConfig,
    ca: Ca,
    upstream: Arc<ClientConfig>,
    servers: Mutex<HashMap<String, Arc<ServerConfig>>>,
    port: u16,
}

impl State {
    /// The TLS server side for `host`, with a leaf certificate made once.
    fn server_for(&self, host: &str) -> Result<Arc<ServerConfig>> {
        if let Some(c) = self.servers.lock().ok().and_then(|m| m.get(host).cloned()) {
            return Ok(c);
        }
        let (chain, key) = leaf(&self.ca, host)?;
        let mut config = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .context("TLS versions")?
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .context("leaf certificate")?;
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let config = Arc::new(config);
        if let Ok(mut m) = self.servers.lock() {
            m.insert(host.to_string(), Arc::clone(&config));
        }
        Ok(config)
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// Roots for upstream connections: the image's system store plus the
/// company CA, if any.
fn upstream_config(extra: Option<&str>) -> Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    for cert in rustls_native_certs::load_native_certs().certs {
        let _ = roots.add(cert);
    }
    if let Some(pem) = extra {
        for cert in CertificateDer::pem_slice_iter(pem.as_bytes()).flatten() {
            let _ = roots.add(cert);
        }
    }
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .context("TLS versions")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

pub async fn serve(cfg: ProxyConfig, port: u16) -> Result<()> {
    let state = Arc::new(State {
        ca: Ca {
            name: cfg.ca_name.clone(),
            cert_pem: cfg.ca_cert.clone(),
            key_pem: cfg.ca_key.clone(),
        },
        upstream: Arc::new(upstream_config(cfg.extra_roots.as_deref())?),
        servers: Mutex::new(HashMap::new()),
        cfg,
        port,
    });
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .with_context(|| format!("listening on 127.0.0.1:{port}"))?;
    eprintln!("mistral_here proxy: listening on 127.0.0.1:{port}");
    loop {
        let (sock, _) = listener.accept().await.context("accepting")?;
        let st = Arc::clone(&state);
        tokio::spawn(async move {
            if let Err(e) = handle(sock, st).await {
                eprintln!("mistral_here proxy: {e:#}");
            }
        });
    }
}

/// Where a redirected connection was going (`SO_ORIGINAL_DST`).
#[cfg(target_os = "linux")]
fn original_dst(sock: &TcpStream) -> Result<SocketAddr> {
    let addr = nix::sys::socket::getsockopt(sock, nix::sys::socket::sockopt::OriginalDst)
        .context("reading the original destination")?;
    Ok(SocketAddr::V4(std::net::SocketAddrV4::new(
        Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr)),
        u16::from_be(addr.sin_port),
    )))
}

/// The proxy runs in the Linux container only; elsewhere no connection is redirected to it.
#[cfg(not(target_os = "linux"))]
fn original_dst(_sock: &TcpStream) -> Result<SocketAddr> {
    bail!("the secrets proxy runs on Linux only")
}

/// Read the client's first bytes until the server name is known.
async fn first_bytes(client: &mut TcpStream) -> (Vec<u8>, Hello) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let hello = client_hello(&buf);
        if hello != Hello::NeedMore || buf.len() >= HELLO_LIMIT {
            return (buf, hello);
        }
        match tokio::time::timeout(FIRST_BYTES, client.read(&mut chunk)).await {
            Ok(Ok(n)) if n > 0 => buf.extend_from_slice(chunk.get(..n).unwrap_or_default()),
            _ => return (buf, Hello::NeedMore),
        }
    }
}

async fn handle(client: TcpStream, st: Arc<State>) -> Result<()> {
    // A direct connection (the root phase's readiness check) has no
    // original destination: nothing to carry.
    let Ok(dst) = original_dst(&client) else {
        return Ok(());
    };
    if dst.ip().is_loopback() && dst.port() == st.port {
        bail!("refusing a direct connection to the proxy");
    }
    relay(client, dst, &st).await
}

/// Carry one client connection to `dst`, opened up when its server name gets
/// a key, spliced through otherwise.
async fn relay(mut client: TcpStream, dst: SocketAddr, st: &State) -> Result<()> {
    let (prefix, hello) = first_bytes(&mut client).await;
    let mut upstream = TcpStream::connect(dst)
        .await
        .with_context(|| format!("connecting to {dst}"))?;
    let host = match hello {
        Hello::Name(h) if !st.cfg.swaps_for(&h).is_empty() => h,
        _ => {
            upstream.write_all(&prefix).await?;
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            return Ok(());
        }
    };
    let acceptor = TlsAcceptor::from(st.server_for(&host)?);
    let tls_client = acceptor
        .accept(Prefixed::new(prefix, client))
        .await
        .with_context(|| format!("TLS with the client for {host}"))?;
    let name = ServerName::try_from(host.clone()).context("server name")?;
    let tls_upstream = TlsConnector::from(Arc::clone(&st.upstream))
        .connect(name, upstream)
        .await
        .with_context(|| format!("TLS with {host}"))?;
    let (mut client_read, mut client_write) = tokio::io::split(tls_client);
    let (mut up_read, mut up_write) = tokio::io::split(tls_upstream);
    let mut rewriter = Rewriter::new(st.cfg.swaps_for(&host));
    let requests = async {
        let mut chunk = vec![0u8; 16 * 1024];
        loop {
            let n = client_read.read(&mut chunk).await?;
            if n == 0 {
                let _ = up_write.shutdown().await;
                return Ok::<(), io::Error>(());
            }
            let out = rewriter.feed(chunk.get(..n).unwrap_or_default());
            up_write.write_all(&out).await?;
        }
    };
    let responses = async {
        tokio::io::copy(&mut up_read, &mut client_write).await?;
        let _ = client_write.shutdown().await;
        Ok::<(), io::Error>(())
    };
    let _ = tokio::join!(requests, responses);
    Ok(())
}

/// A stream that first replays bytes already read from it.
struct Prefixed {
    prefix: Vec<u8>,
    pos: usize,
    inner: TcpStream,
}

impl Prefixed {
    fn new(prefix: Vec<u8>, inner: TcpStream) -> Self {
        Self {
            prefix,
            pos: 0,
            inner,
        }
    }
}

impl AsyncRead for Prefixed {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if let Some(rest) = this.prefix.get(this.pos..)
            && !rest.is_empty()
        {
            let n = rest.len().min(buf.remaining());
            buf.put_slice(rest.get(..n).unwrap_or_default());
            this.pos = this.pos.saturating_add(n);
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for Prefixed {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, data)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::SecretRule;
    use crate::proxy::ca::new_ca;
    use crate::proxy::sni::tests::hello_for;

    fn state(upstream_ca: &Ca) -> Result<State> {
        let session = new_ca("test")?;
        Ok(State {
            ca: session.clone(),
            upstream: Arc::new(upstream_config(Some(&upstream_ca.cert_pem))?),
            servers: Mutex::new(HashMap::new()),
            cfg: ProxyConfig {
                ca_name: session.name,
                ca_cert: session.cert_pem,
                ca_key: session.key_pem,
                secrets: vec![SecretRule {
                    name: "MISTRAL_API_KEY".into(),
                    placeholder: "PH".into(),
                    secret: "REAL".into(),
                    hosts: vec!["api.test".into()],
                }],
                extra_roots: None,
            },
            port: 1,
        })
    }

    /// A TLS server for `api.test` that answers every request with the
    /// request's own header block.
    async fn echo_headers_server(ca: &Ca) -> Result<SocketAddr> {
        let (chain, key) = leaf(ca, "api.test")?;
        let config = ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()?
            .with_no_client_auth()
            .with_single_cert(chain, key)?;
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move {
            if let Ok((sock, _)) = listener.accept().await
                && let Ok(mut tls) = acceptor.accept(sock).await
            {
                let mut got = Vec::new();
                let mut b = [0u8; 1024];
                while !got.ends_with(b"\r\n\r\n") {
                    match tls.read(&mut b).await {
                        Ok(n) if n > 0 => got.extend_from_slice(&b[..n]),
                        _ => break,
                    }
                }
                let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", got.len());
                let _ = tls.write_all(head.as_bytes()).await;
                let _ = tls.write_all(&got).await;
                let _ = tls.shutdown().await;
            }
        });
        Ok(addr)
    }

    /// The proxy, serving one connection towards `dst`.
    async fn proxy_once(st: Arc<State>, dst: SocketAddr) -> Result<SocketAddr> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move {
            if let Ok((sock, _)) = listener.accept().await {
                let _ = relay(sock, dst, &st).await;
            }
        });
        Ok(addr)
    }

    #[test]
    fn a_host_with_a_key_gets_the_real_token_and_the_client_never_sees_it() -> Result<()> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let upstream_ca = new_ca("upstream")?;
            let st = Arc::new(state(&upstream_ca)?);
            let upstream = echo_headers_server(&upstream_ca).await?;
            let proxy = proxy_once(Arc::clone(&st), upstream).await?;

            let mut roots = RootCertStore::empty();
            for c in CertificateDer::pem_slice_iter(st.cfg.ca_cert.as_bytes()).flatten() {
                roots.add(c)?;
            }
            let client = ClientConfig::builder_with_provider(provider())
                .with_safe_default_protocol_versions()?
                .with_root_certificates(roots)
                .with_no_client_auth();
            let sock = TcpStream::connect(proxy).await?;
            let mut tls = TlsConnector::from(Arc::new(client))
                .connect(ServerName::try_from("api.test")?, sock)
                .await?;
            tls.write_all(b"GET / HTTP/1.1\r\nHost: api.test\r\nAuthorization: Bearer PH\r\n\r\n")
                .await?;
            let mut answer = Vec::new();
            let _ = tls.read_to_end(&mut answer).await;
            let answer = String::from_utf8_lossy(&answer);
            assert!(answer.contains("Authorization: Bearer REAL"), "{answer}");
            assert!(!answer.contains("Bearer PH"), "{answer}");
            Ok(())
        })
    }

    #[test]
    fn other_traffic_passes_through_untouched() -> Result<()> {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let upstream_ca = new_ca("upstream")?;
            let st = Arc::new(state(&upstream_ca)?);
            // An echo server for plain bytes and for a TLS hello to another host.
            let echo = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
            let echo_addr = echo.local_addr()?;
            tokio::spawn(async move {
                for _ in 0..2 {
                    if let Ok((mut s, _)) = echo.accept().await {
                        tokio::spawn(async move {
                            let mut b = [0u8; 4096];
                            if let Ok(n) = s.read(&mut b).await {
                                let _ = s.write_all(&b[..n]).await;
                            }
                        });
                    }
                }
            });
            for first in [b"SSH-2.0-test\r\n".to_vec(), hello_for("example.org")] {
                let proxy = proxy_once(Arc::clone(&st), echo_addr).await?;
                let mut c = TcpStream::connect(proxy).await?;
                c.write_all(&first).await?;
                let mut back = vec![0u8; first.len()];
                c.read_exact(&mut back).await?;
                assert_eq!(back, first);
            }
            Ok(())
        })
    }
}
