//! Connection transport: plain TCP or TLS (rustls).

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

pub enum Conn {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>),
}

impl Conn {
    pub fn plain(stream: TcpStream) -> Conn {
        Conn::Plain(stream)
    }

    pub fn is_tls(&self) -> bool {
        matches!(self, Conn::Tls(_))
    }

    /// Clone the underlying plain TCP stream (used for deferred OK/ERR acks).
    pub fn try_clone_plain(&self) -> Option<TcpStream> {
        match self {
            Conn::Plain(stream) => stream.try_clone().ok(),
            Conn::Tls(_) => None,
        }
    }

    /// Perform the server side of the TLS handshake and return the upgraded
    /// connection. The caller must ensure no application-level bytes have been
    /// exchanged yet (the SSLRequest packet is consumed before this call).
    pub fn upgrade(self, config: Arc<rustls::ServerConfig>) -> io::Result<Conn> {
        let stream = match self {
            Conn::Plain(stream) => stream,
            Conn::Tls(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "connection is already encrypted",
                ))
            }
        };
        let _ = stream.set_nodelay(true);
        let session = rustls::ServerConnection::new(config)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
        let mut tls = rustls::StreamOwned::new(session, stream);
        tls.conn
            .complete_io(&mut tls.sock)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        Ok(Conn::Tls(Box::new(tls)))
    }
}

impl Read for Conn {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(stream) => stream.read(buf),
            Conn::Tls(tls) => tls.read(buf),
        }
    }
}

impl Write for Conn {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(stream) => stream.write(buf),
            Conn::Tls(tls) => tls.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Conn::Plain(stream) => stream.flush(),
            Conn::Tls(tls) => tls.flush(),
        }
    }
}

/// Load a PEM certificate chain + private key into a rustls server config.
pub fn load_server_config(cert_path: &str, key_path: &str) -> io::Result<Arc<rustls::ServerConfig>> {
    use std::fs::File;
    use std::io::BufReader;

    let certs = rustls_pemfile::certs(&mut BufReader::new(File::open(cert_path)?))
        .collect::<Result<Vec<_>, _>>()?;
    if certs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("no certificates found in '{}'", cert_path),
        ));
    }
    let key = rustls_pemfile::private_key(&mut BufReader::new(File::open(key_path)?))?
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("no private key found in '{}'", key_path),
            )
        })?;

    // Post-quantum key exchange is outside the v1.0 scope; the ring provider's
    // classical defaults are what we want, so the deprecation is accepted.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_files_are_reported() {
        assert!(load_server_config("/nonexistent/cert.pem", "/nonexistent/key.pem").is_err());
    }

    #[test]
    fn garbage_pem_is_rejected() {
        let dir = std::env::temp_dir().join(format!("yasql-tls-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cert = dir.join("bad.crt");
        let key = dir.join("bad.key");
        std::fs::write(&cert, b"not a certificate").unwrap();
        std::fs::write(&key, b"not a key").unwrap();
        let err = load_server_config(cert.to_str().unwrap(), key.to_str().unwrap()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
