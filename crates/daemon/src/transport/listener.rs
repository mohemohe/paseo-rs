use super::{DaemonError, file_download};
use paseo_core::{ListenTarget, parse_listen_string, split_listen};
use std::{io, net::SocketAddr};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
};

#[derive(Debug)]
pub(super) enum Target {
    Tcp(String, u16),
    #[cfg(unix)]
    Unix(String),
}

pub(super) fn parse(listen: &str) -> Result<(Target, Vec<String>), DaemonError> {
    let invalid = |reason: String| DaemonError::InvalidListen {
        listen: listen.to_owned(),
        reason,
    };
    let mut entries = split_listen(listen)
        .map_err(|error| invalid(error.to_string()))?
        .into_iter();
    let main = entries
        .next()
        .expect("split_listen always returns a main target");
    let target = match parse_listen_string(&main).map_err(|error| invalid(error.to_string()))? {
        ListenTarget::Tcp { host, port } => {
            if port.fract() != 0.0 || !(0.0..=65_535.0).contains(&port) {
                return Err(invalid(format!("invalid TCP port {port}")));
            }
            Target::Tcp(host, port as u16)
        }
        #[cfg(unix)]
        ListenTarget::Socket { path } => Target::Unix(path),
        #[cfg(not(unix))]
        ListenTarget::Socket { .. } => {
            return Err(DaemonError::UnsupportedListen {
                listen: listen.to_owned(),
                reason: "Unix socket listen targets are not supported on this platform".into(),
            });
        }
        ListenTarget::Pipe { .. } => {
            return Err(DaemonError::UnsupportedListen {
                listen: listen.to_owned(),
                reason: "Windows named pipe listen targets are not supported by paseo-rs".into(),
            });
        }
    };
    Ok((target, entries.collect()))
}

pub(super) enum Listener {
    Tcp(TcpListener, SocketAddr),
    #[cfg(unix)]
    Unix(tokio::net::UnixListener, String, SocketFile),
}

#[cfg(unix)]
pub(super) struct SocketFile {
    path: std::path::PathBuf,
    inode: u64,
}

#[cfg(unix)]
impl Drop for SocketFile {
    fn drop(&mut self) {
        use std::os::unix::fs::MetadataExt;
        // A replacement daemon may already have reclaimed the path.
        if self
            .path
            .symlink_metadata()
            .is_ok_and(|meta| meta.ino() == self.inode)
        {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl Listener {
    pub(super) async fn bind(target: Target) -> io::Result<Self> {
        match target {
            Target::Tcp(host, port) => {
                let listener = TcpListener::bind((host.as_str(), port)).await?;
                let addr = listener.local_addr()?;
                Ok(Self::Tcp(listener, addr))
            }
            #[cfg(unix)]
            Target::Unix(mut published) => {
                use std::os::unix::fs::MetadataExt;
                let path = match published.strip_prefix("~/") {
                    Some(rest) => std::env::home_dir()
                        .ok_or_else(|| io::Error::other("cannot resolve home directory"))?
                        .join(rest.trim_start_matches('/')),
                    None => {
                        let path = std::path::absolute(&published)?;
                        published = path
                            .to_str()
                            .ok_or_else(|| io::Error::other("socket path is not UTF-8"))?
                            .to_owned();
                        path
                    }
                };
                if let Err(error) = std::fs::remove_file(&path)
                    && error.kind() != io::ErrorKind::NotFound
                {
                    return Err(error);
                }
                let listener = tokio::net::UnixListener::bind(&path)?;
                let inode = path.symlink_metadata()?.ino();
                Ok(Self::Unix(listener, published, SocketFile { path, inode }))
            }
        }
    }

    pub(super) fn address(&self) -> (String, Option<SocketAddr>) {
        match self {
            Self::Tcp(_, address) => (address.to_string(), Some(*address)),
            #[cfg(unix)]
            Self::Unix(_, published, _guard) => (published.clone(), None),
        }
    }

    pub(super) async fn accept(&self) -> io::Result<Incoming> {
        match self {
            Self::Tcp(listener, _) => {
                let (stream, _) = listener.accept().await?;
                let _ = stream.set_nodelay(true);
                Ok(Incoming::Tcp(stream))
            }
            #[cfg(unix)]
            Self::Unix(listener, ..) => Ok(Incoming::Unix(listener.accept().await?.0)),
        }
    }
}

pub(super) enum Incoming {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
}

pub(super) trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

impl Incoming {
    pub(super) async fn websocket(
        self,
        tokens: &file_download::TokenStore,
    ) -> Option<Box<dyn Stream>> {
        match self {
            Self::Tcp(stream) => Some(Box::new(
                file_download::route(stream.into_split(), tokens)
                    .await
                    .ok()??,
            )),
            #[cfg(unix)]
            Self::Unix(stream) => Some(Box::new(
                file_download::route(stream.into_split(), tokens)
                    .await
                    .ok()??,
            )),
        }
    }
}
