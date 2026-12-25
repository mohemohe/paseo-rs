use super::{DaemonError, file_download};
use paseo_core::{ListenTarget, parse_listen_string, split_listen};
use std::{io, net::SocketAddr};
#[cfg(windows)]
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::{TcpListener, TcpStream},
};

#[derive(Debug)]
pub(super) enum Target {
    Tcp(String, u16),
    #[cfg(unix)]
    Unix(String),
    #[cfg(windows)]
    Pipe(String),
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
        #[cfg(windows)]
        ListenTarget::Pipe { path } => Target::Pipe(path),
        #[cfg(not(windows))]
        ListenTarget::Pipe { .. } => {
            return Err(DaemonError::UnsupportedListen {
                listen: listen.to_owned(),
                reason: "Windows named pipe listen targets are not supported on this platform"
                    .into(),
            });
        }
    };
    Ok((target, entries.collect()))
}

pub(crate) enum Listener {
    Tcp(TcpListener, SocketAddr),
    #[cfg(unix)]
    Unix(tokio::net::UnixListener, String, SocketFile),
    /// The end that the next client gets, and the name.
    #[cfg(windows)]
    Pipe(tokio::sync::Mutex<NamedPipeServer>, String),
}

#[cfg(unix)]
pub(crate) struct SocketFile {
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

#[cfg(unix)]
fn unix_socket_paths(socket: String) -> io::Result<(std::path::PathBuf, String)> {
    if let Some(rest) = socket.strip_prefix("~/") {
        let path = std::env::home_dir()
            .ok_or_else(|| io::Error::other("cannot resolve home directory"))?
            .join(rest.trim_start_matches('/'));
        return Ok((path, socket));
    }

    // Keep the bind and cleanup path short enough for sockaddr_un even in a deep cwd.
    let published = std::path::absolute(&socket)?
        .into_os_string()
        .into_string()
        .map_err(|_| io::Error::other("socket path is not UTF-8"))?;
    Ok((socket.into(), published))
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
            Target::Unix(socket) => {
                use std::os::unix::fs::MetadataExt;
                let (path, published) = unix_socket_paths(socket)?;
                if let Err(error) = std::fs::remove_file(&path)
                    && error.kind() != io::ErrorKind::NotFound
                {
                    return Err(error);
                }
                let listener = tokio::net::UnixListener::bind(&path)?;
                let inode = path.symlink_metadata()?.ino();
                Ok(Self::Unix(listener, published, SocketFile { path, inode }))
            }
            #[cfg(windows)]
            Target::Pipe(path) => {
                let mut options = ServerOptions::new();
                // Another daemon may listen there.
                let server = options.first_pipe_instance(true).create(&path)?;
                Ok(Self::Pipe(server.into(), path))
            }
        }
    }

    pub(super) fn address(&self) -> (String, Option<SocketAddr>) {
        match self {
            Self::Tcp(_, address) => (address.to_string(), Some(*address)),
            #[cfg(unix)]
            Self::Unix(_, published, _guard) => (published.clone(), None),
            #[cfg(windows)]
            Self::Pipe(_, path) => (path.clone(), None),
        }
    }

    pub(crate) async fn accept(&self) -> io::Result<Incoming> {
        match self {
            Self::Tcp(listener, _) => {
                let (stream, _) = listener.accept().await?;
                let _ = stream.set_nodelay(true);
                Ok(Incoming::Tcp(stream))
            }
            #[cfg(unix)]
            Self::Unix(listener, ..) => Ok(Incoming::Unix(listener.accept().await?.0)),
            #[cfg(windows)]
            Self::Pipe(server, path) => {
                let mut server = server.lock().await;
                if let Err(error) = server.connect().await {
                    // The client has left already. The next one can come.
                    let _ = server.disconnect();
                    return Err(error);
                }
                let next = ServerOptions::new().create(path)?;
                Ok(Incoming::Pipe(std::mem::replace(&mut *server, next)))
            }
        }
    }
}

pub(crate) enum Incoming {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
    #[cfg(windows)]
    Pipe(NamedPipeServer),
}

pub(super) trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

impl Incoming {
    pub(super) async fn websocket(
        self,
        services: &crate::services::DaemonServices,
    ) -> Option<Box<dyn Stream>> {
        match self {
            Self::Tcp(stream) => {
                let peer = stream.peer_addr().ok()?.ip();
                Some(Box::new(
                    file_download::route(stream.into_split(), services, Some(peer), false)
                        .await
                        .ok()??,
                ))
            }
            #[cfg(unix)]
            Self::Unix(stream) => Some(Box::new(
                file_download::route(stream.into_split(), services, None, false)
                    .await
                    .ok()??,
            )),
            #[cfg(windows)]
            Self::Pipe(stream) => Some(Box::new(
                file_download::route(tokio::io::split(stream), services, None, false)
                    .await
                    .ok()??,
            )),
        }
    }
}

/// Upstream `createLoopbackAgentEndpoint`: where agents on this machine call and report to a
/// daemon whose main listener they cannot reach over loopback.
pub(super) async fn serve_agent_endpoint(
    listener: TcpListener,
    services: std::sync::Arc<crate::services::DaemonServices>,
) {
    let mut connections = tokio::task::JoinSet::new();
    loop {
        let Ok((stream, peer)) = listener.accept().await else {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            continue;
        };
        while connections.try_join_next().is_some() {}
        let services = std::sync::Arc::clone(&services);
        connections.spawn(async move {
            let _ =
                file_download::route(stream.into_split(), &services, Some(peer.ip()), true).await;
        });
    }
}

#[cfg(all(test, unix))]
#[test]
fn relative_unix_target_binds_as_given_and_publishes_absolute_path() {
    let (Target::Unix(socket), _) = parse("unix://p.sock").unwrap() else {
        panic!("expected Unix target");
    };
    let (path, published) = unix_socket_paths(socket).unwrap();
    assert_eq!(path, std::path::Path::new("p.sock"));
    assert_eq!(
        std::path::Path::new(&published),
        std::env::current_dir().unwrap().join("p.sock")
    );
}
