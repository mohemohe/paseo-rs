//! `diff.subscribe` (upstream `packages/server/src/server/diff/{index,session}.ts`): a checkout
//! diff kept current as binary revisions that carry only the hunks of the files that changed.

use std::collections::{BTreeSet, HashMap};
use std::sync::{Arc, Mutex};

use paseo_core::workspace_provisioning::expand_tilde;
use paseo_protocol::binary_frames::{
    DiffChange, DiffEntry, DiffFrame, diff_body_size, encode_diff_bodies, encode_diff_frame,
};
use paseo_protocol::{
    DiffError, DiffErrorCode, DiffFileStatus, DiffSubscribeRequestPayload,
    DiffSubscribeResponsePayload, ParsedDiffFile, RequiredNullable, SessionOutboundMessage,
};

use super::GitRuntimeService;
use super::diff::{self, Comparison};
use super::watch::{CheckoutWatch, DIFF_DEBOUNCE};
use crate::router::{OutboundSender, SessionContext};

const BODIES_BYTES: usize = 256 * 1024;

/// The slots one connection's diff subscriptions use.
#[derive(Clone, Default)]
pub(crate) struct DiffSlots(Arc<Mutex<BTreeSet<u8>>>);

struct DiffSlot {
    slots: DiffSlots,
    slot: u8,
}

impl DiffSlots {
    fn reserve(&self) -> Option<DiffSlot> {
        let mut used = self.0.lock().expect("diff slots poisoned");
        let slot = (0..=u8::MAX).find(|slot| !used.contains(slot))?;
        used.insert(slot);
        Some(DiffSlot {
            slots: self.clone(),
            slot,
        })
    }
}

impl Drop for DiffSlot {
    fn drop(&mut self) {
        self.slots
            .0
            .lock()
            .expect("diff slots poisoned")
            .remove(&self.slot);
    }
}

fn entry(file: &ParsedDiffFile, sent: &HashMap<&str, &ParsedDiffFile>) -> DiffEntry {
    let binary = file.status == Some(DiffFileStatus::Binary);
    let unchanged = file.status == Some(DiffFileStatus::Ok)
        && sent
            .get(file.path.as_str())
            .is_some_and(|sent| sent.status == file.status && sent.hunks == file.hunks);
    DiffEntry {
        path: file.path.clone(),
        old_path: file.old_path.clone(),
        change: if file.is_new {
            DiffChange::Added
        } else if file.is_deleted {
            DiffChange::Deleted
        } else if file.old_path.is_some() {
            DiffChange::Renamed
        } else {
            DiffChange::Modified
        },
        binary,
        additions: file.additions as u64,
        deletions: file.deletions as u64,
        body: !binary && !unchanged,
    }
}

/// The revisions sent on one slot.
struct Revisions {
    slot: DiffSlot,
    revision: u64,
    sent: Option<Result<Comparison, DiffError>>,
}

impl Revisions {
    /// Sends `next` as one revision unless it is what the client already has. Returns whether
    /// the connection still takes frames.
    async fn send(
        &mut self,
        next: Result<Comparison, DiffError>,
        outbound: &OutboundSender,
    ) -> bool {
        if self.sent.as_ref() == Some(&next) {
            return true;
        }
        let slot = self.slot.slot;
        let base_revision = match &self.sent {
            Some(Ok(_)) => self.revision,
            _ => 0,
        };
        self.revision += 1;
        let revision = self.revision;
        let send = async |frame: DiffFrame| {
            outbound
                .send_binary_and_wait(encode_diff_frame(slot, revision, &frame))
                .await
        };
        let (omitted, error) = match &next {
            Ok(comparison) => {
                let sent: HashMap<_, _> = match &self.sent {
                    Some(Ok(sent)) => sent
                        .files
                        .iter()
                        .map(|file| (file.path.as_str(), file))
                        .collect(),
                    _ => HashMap::new(),
                };
                let entries: Vec<_> = comparison
                    .files
                    .iter()
                    .map(|file| entry(file, &sent))
                    .collect();
                let mut bodies = Vec::new();
                let mut omitted = Vec::new();
                for (file, entry) in comparison.files.iter().zip(&entries) {
                    if file.status == Some(DiffFileStatus::TooLarge) {
                        omitted.push(file.path.clone());
                    } else if entry.body {
                        bodies.push((file.path.as_str(), file.hunks.as_slice()));
                    }
                }
                if !send(DiffFrame::Begin {
                    base_revision,
                    base_sha: comparison.base_sha.clone(),
                    head_sha: comparison.head_sha.clone(),
                    merge_base_sha: comparison.merge_base_sha.clone(),
                    entries,
                })
                .await
                {
                    return false;
                }
                while !bodies.is_empty() {
                    let mut size = 0;
                    let count = bodies
                        .iter()
                        .take_while(|(path, hunks)| {
                            let first = size == 0;
                            size += diff_body_size(path, hunks);
                            first || size <= BODIES_BYTES
                        })
                        .count();
                    let frame = encode_diff_bodies(slot, revision, bodies.drain(..count));
                    if !outbound.send_binary_and_wait(frame).await {
                        return false;
                    }
                }
                (omitted, None)
            }
            Err(error) => {
                if !send(DiffFrame::Begin {
                    base_revision: 0,
                    base_sha: String::new(),
                    head_sha: String::new(),
                    merge_base_sha: String::new(),
                    entries: Vec::new(),
                })
                .await
                {
                    return false;
                }
                (Vec::new(), Some(error.clone()))
            }
        };
        let sent = send(DiffFrame::End {
            diff_too_large: !omitted.is_empty(),
            omitted,
            error,
        })
        .await;
        self.sent = Some(next);
        sent
    }
}

async fn blocking<T: Send + 'static>(
    op: impl FnOnce() -> Result<T, DiffError> + Send + 'static,
) -> Result<T, DiffError> {
    tokio::task::spawn_blocking(op).await.unwrap_or_else(|err| {
        Err(DiffError {
            code: DiffErrorCode::Unknown,
            message: err.to_string(),
        })
    })
}

impl GitRuntimeService {
    pub(crate) async fn stream_diff(
        &self,
        ctx: &SessionContext,
        request: DiffSubscribeRequestPayload,
    ) {
        let request_id = request.request_id.clone();
        let ids = match ctx.begin_subscription(&request_id, None) {
            Ok(ids) => ids,
            Err(message) => {
                ctx.send_handler_error(request_id, "diff.subscribe.request", message)
                    .await;
                return;
            }
        };
        let respond = |subscription_id: String, slot: u8, error: Option<DiffError>| {
            ctx.send_session(SessionOutboundMessage::DiffSubscribeResponse {
                payload: Box::new(DiffSubscribeResponsePayload {
                    request_id: request_id.clone(),
                    subscription_id,
                    slot,
                    error: RequiredNullable::from(error),
                }),
            })
        };
        let Some(slot) = ctx.diff_slots().reserve() else {
            let error = DiffError {
                code: DiffErrorCode::TooManySubscriptions,
                message: "Too many diff subscriptions".into(),
            };
            respond(String::new(), 0, Some(error)).await;
            return;
        };
        let request = Arc::new(request);
        let checked = Arc::clone(&request);
        let root = match blocking(move || {
            diff::validate(&checked)?;
            diff::worktree_root(&expand_tilde(&checked.cwd))
        })
        .await
        {
            Ok(root) => root,
            Err(error) => {
                respond(String::new(), 0, Some(error)).await;
                return;
            }
        };
        // Observe before reading so changes during the first read remain pending.
        let wake = Arc::new(tokio::sync::Notify::new());
        let watch =
            CheckoutWatch::start(self, &root.to_string_lossy(), wake.clone(), DIFF_DEBOUNCE).await;
        let subscription_id = ids.response_id.clone();
        let number = slot.slot;
        let outbound = ctx.subscription_outbound(&ids.id);
        let mut disconnect = ctx.disconnect_watch();
        let git = self.clone();
        let family = format!("diff:{subscription_id}");
        let (start, ready) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let mut revisions = Revisions {
                slot,
                revision: 0,
                sent: None,
            };
            if ready.await.is_err() {
                return;
            }
            loop {
                let (root, request) = (root.clone(), Arc::clone(&request));
                let next = blocking(move || diff::compare(&root, &request)).await;
                if !revisions.send(next, &outbound).await {
                    return;
                }
                tokio::select! {
                    _ = disconnect.wait_for(|closed| *closed) => return,
                    _ = async {
                        match &watch {
                            Some(watch) => watch.wait_for_change(&wake).await,
                            None => tokio::time::sleep(git.poll_interval()).await,
                        }
                    } => {}
                }
            }
        });
        for release in ctx.register_subscription(
            &family,
            ids,
            Box::new(move || {
                Box::pin(async move {
                    // The task owns the slot, which is free again once it ended.
                    task.abort();
                    let _ = task.await;
                })
            }),
        ) {
            release().await;
        }
        if respond(subscription_id, number, None).await {
            let _ = start.send(());
        }
    }
}
