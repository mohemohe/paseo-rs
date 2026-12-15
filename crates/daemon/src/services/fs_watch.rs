use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use notify::{Config, EventKindMask, PathOp, RecommendedWatcher, Watcher};
use paseo_protocol::{
    FileVersion, FsFileSubscribeRequestPayload, FsFileSubscribeResponsePayload,
    FsFileUnsubscribeRequestPayload, FsFileUnsubscribeResponsePayload, FsFileUpdatePayload,
    SessionOutboundMessage,
};
use tokio::sync::{oneshot, watch};

use super::{
    DaemonServices,
    file_explorer::{Workspace, file_version},
};
use crate::router::SessionContext;

#[derive(Default, Clone)]
pub(crate) struct Observers(Arc<Mutex<HashMap<PathBuf, watch::Sender<()>>>>);

impl Observers {
    fn listen(&self, target: PathBuf) -> watch::Receiver<()> {
        let mut observers = self.0.lock().expect("file observers poisoned");
        if let Some(changes) = observers.get(&target) {
            return changes.subscribe();
        }
        let (changes, listener) = watch::channel(());
        observers.insert(target.clone(), changes.clone());
        let registry = self.clone();
        let (signal, mut events) = watch::channel(false);
        let watcher = install(&target, signal);
        tokio::spawn(async move {
            let mut watcher = watcher;
            loop {
                tokio::select! {
                    _ = changes.closed() => {
                        // A new listener may have joined before we acquired the lock.
                        let mut observers = registry.0.lock().expect("file observers poisoned");
                        if changes.is_closed() {
                            observers.remove(&target);
                            return;
                        }
                    }
                    _ = next_change(&mut watcher, &mut events) => {
                        changes.send_replace(());
                    }
                }
            }
        });
        listener
    }
}

fn install(target: &Path, signal: watch::Sender<bool>) -> Option<RecommendedWatcher> {
    let name = target.file_name()?.to_owned();
    let mut watcher = RecommendedWatcher::new(
        move |result: notify::Result<notify::Event>| match result {
            Err(_) => {
                signal.send_replace(true);
            }
            Ok(event)
                if event.paths.is_empty()
                    || event.need_rescan()
                    || event.paths.iter().any(|p| p.file_name() == Some(&name)) =>
            {
                signal.send_modify(|_| {});
            }
            _ => {}
        },
        Config::default().with_event_kinds(EventKindMask::CORE),
    )
    .ok()?;
    watcher
        .update_paths(vec![PathOp::watch_non_recursive(target.parent()?)])
        .ok()?;
    Some(watcher)
}

async fn next_change(watcher: &mut Option<RecommendedWatcher>, events: &mut watch::Receiver<bool>) {
    if watcher.is_some() {
        let mut event = events.changed().await;
        while event.is_ok() && !*events.borrow() {
            match tokio::time::timeout(Duration::from_millis(50), events.changed()).await {
                Ok(next) => event = next,
                Err(_) => return,
            }
        }
        *watcher = None;
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
}

struct FileRequest {
    home: PathBuf,
    cwd: String,
    path: String,
}

impl FileRequest {
    fn target(&self) -> io::Result<PathBuf> {
        let workspace = Workspace::new(&self.home, &self.cwd)?;
        let requested = workspace.requested(&self.path)?;
        // Check the nearest existing ancestor even for missing files.
        for ancestor in requested.ancestors() {
            match workspace.target(ancestor) {
                Ok(real) if requested == ancestor => return Ok(real),
                Ok(real) => return Ok(real.join(requested.strip_prefix(ancestor).unwrap())),
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::ErrorKind::NotFound.into())
    }

    fn error(&self, error: impl ToString) -> FileVersion {
        FileVersion::Error {
            cwd: self.cwd.clone(),
            path: self.path.clone(),
            error: error.to_string(),
        }
    }

    async fn version(self: &Arc<Self>) -> FileVersion {
        let file = self.clone();
        tokio::task::spawn_blocking(move || {
            if let Err(err) = file.target() {
                return file.error(err);
            }
            let mut version = file_version(&file.cwd, &file.path);
            match &mut version {
                FileVersion::Ready { cwd, path, .. }
                | FileVersion::Missing { cwd, path }
                | FileVersion::Error { cwd, path, .. } => {
                    cwd.clone_from(&file.cwd);
                    path.clone_from(&file.path);
                }
            }
            version
        })
        .await
        .unwrap_or_else(|err| self.error(err))
    }
}

fn unchanged(previous: &FileVersion, next: &FileVersion) -> bool {
    match (previous, next) {
        (
            FileVersion::Ready {
                revision: a,
                size: s,
                modified_at: m,
                ..
            },
            FileVersion::Ready {
                revision: b,
                size: t,
                modified_at: n,
                ..
            },
        ) => match (a, b) {
            (Some(a), Some(b)) => a == b,
            _ => s == t && m == n,
        },
        (FileVersion::Missing { .. }, FileVersion::Missing { .. })
        | (FileVersion::Error { .. }, FileVersion::Error { .. }) => true,
        _ => false,
    }
}

pub(crate) async fn subscribe(
    ctx: &SessionContext,
    services: &DaemonServices,
    request: FsFileSubscribeRequestPayload,
) {
    let ids = match ctx.begin_subscription(&request.request_id, request.subscription_id.as_deref())
    {
        Ok(ids) => ids,
        Err(message) => {
            ctx.send_handler_error(request.request_id, "fs.file.subscribe.request", message)
                .await;
            return;
        }
    };
    let subscription_id = ids.response_id.clone();
    let file = Arc::new(FileRequest {
        home: services.paseo_home.clone(),
        cwd: request.cwd,
        path: request.path,
    });
    let observers = services.file_observers.clone();
    let bootstrap = file.clone();
    let listener = tokio::task::spawn_blocking(move || {
        bootstrap.target().map(|target| observers.listen(target))
    })
    .await
    .map_err(io::Error::other)
    .and_then(|result| result);
    let (start, ready) = oneshot::channel();
    let initial = match listener {
        Err(err) => file.error(err),
        Ok(mut changes) => {
            let initial = file.version().await;
            let mut previous = initial.clone();
            let outbound = ctx.subscription_outbound(&ids.id);
            let id = subscription_id.clone();
            let task = tokio::spawn(async move {
                if ready.await.is_err() {
                    return;
                }
                while changes.changed().await.is_ok() {
                    let version = file.version().await;
                    if unchanged(&previous, &version) {
                        continue;
                    }
                    previous = version.clone();
                    if !outbound
                        .send_session(SessionOutboundMessage::FsFileUpdate {
                            payload: Box::new(FsFileUpdatePayload {
                                subscription_id: id.clone(),
                                version,
                            }),
                        })
                        .await
                    {
                        break;
                    }
                }
            });
            for release in ctx.register_subscription(
                &format!("file:{subscription_id}"),
                ids,
                Box::new(move || {
                    Box::pin(async move {
                        task.abort();
                        let _ = task.await;
                    })
                }),
            ) {
                release().await;
            }
            initial
        }
    };
    if ctx
        .send_session(SessionOutboundMessage::FsFileSubscribeResponse {
            payload: Box::new(FsFileSubscribeResponsePayload {
                request_id: request.request_id,
                subscription_id,
                initial,
            }),
        })
        .await
    {
        let _ = start.send(());
    }
}

pub(crate) async fn unsubscribe(
    ctx: &SessionContext,
    _services: &DaemonServices,
    request: FsFileUnsubscribeRequestPayload,
) {
    if let Some(release) = ctx.take_subscription_release(&request.subscription_id) {
        release().await;
    }
    ctx.send_session(SessionOutboundMessage::FsFileUnsubscribeResponse {
        payload: Box::new(FsFileUnsubscribeResponsePayload {
            request_id: request.request_id,
            subscription_id: request.subscription_id,
        }),
    })
    .await;
}
