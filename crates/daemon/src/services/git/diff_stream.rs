//! `diff.subscribe` (upstream `packages/server/src/server/diff/{index,session}.ts`): a checkout
//! diff kept current as binary revisions that carry only the hunks of the files that changed.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Weak};

use paseo_core::workspace_provisioning::expand_tilde;
use paseo_protocol::binary_frames::{
    DiffChange, DiffEntry, DiffFrame, diff_body_size, encode_diff_bodies, encode_diff_frame,
};
use paseo_protocol::{
    DiffError, DiffErrorCode, DiffFileStatus, DiffSubscribeRequestPayload,
    DiffSubscribeResponsePayload, ParsedDiffFile, RequiredNullable, SessionOutboundMessage,
};
use serde_json::json;
use tokio::sync::watch;

use super::GitRuntimeService;
use super::diff::{self, Comparison};
use super::watch::{CheckoutWatch, DIFF_DEBOUNCE};
use crate::router::{OutboundSender, SessionContext};
use crate::services::access::grant::Needs;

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

type Outcome = Result<Comparison, DiffError>;
/// The newest result of a comparison, `None` until the first one.
type Latest = watch::Receiver<Option<Arc<Outcome>>>;

/// One comparison kept current for every subscription to it (upstream `Target`).
pub(super) struct Target {
    latest: Latest,
    task: tokio::task::AbortHandle,
}

impl Drop for Target {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The comparisons being watched, by what they compare.
#[derive(Default)]
pub(super) struct Targets(Mutex<HashMap<String, Weak<Target>>>);

/// The revisions sent on one slot.
struct Revisions {
    slot: DiffSlot,
    revision: u64,
    /// The last revision sent whole, and what it held.
    sent: Option<(u64, Arc<Outcome>)>,
}

impl Revisions {
    /// Sends the newest result as one revision unless it is what the client already has. A
    /// revision left without its `End` because a newer result arrived is dropped by the client.
    /// Returns whether the connection still takes frames.
    async fn send(&mut self, latest: &mut Latest, outbound: &OutboundSender) -> bool {
        let Some(next) = latest.borrow_and_update().clone() else {
            return true;
        };
        if self.sent.as_ref().is_some_and(|(_, sent)| *sent == next) {
            return true;
        }
        let superseded = || latest.has_changed().unwrap_or(false);
        let slot = self.slot.slot;
        let base_revision = match &self.sent {
            Some((revision, sent)) if sent.is_ok() => *revision,
            _ => 0,
        };
        self.revision += 1;
        let revision = self.revision;
        let send = async |frame: DiffFrame| {
            outbound
                .send_binary_and_wait(encode_diff_frame(slot, revision, &frame))
                .await
        };
        let (omitted, error) = match next.as_ref() {
            Ok(comparison) => {
                let sent: HashMap<_, _> = self
                    .sent
                    .iter()
                    .filter_map(|(_, sent)| sent.as_ref().as_ref().ok())
                    .flat_map(|sent| &sent.files)
                    .map(|file| (file.path.as_str(), file))
                    .collect();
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
                    if superseded() {
                        return true;
                    }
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
        if superseded() {
            return true;
        }
        let sent = send(DiffFrame::End {
            diff_too_large: !omitted.is_empty(),
            omitted,
            error,
        })
        .await;
        self.sent = Some((revision, next));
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
    /// The comparison `request` asks for, computed once however many subscribe to it.
    fn diff_target(&self, root: PathBuf, request: Arc<DiffSubscribeRequestPayload>) -> Arc<Target> {
        let key = serde_json::json!([
            root.to_string_lossy(),
            request.base,
            request.head,
            request.merge_base == Some(true),
            request.ignore_whitespace == Some(true),
            request.highlight != Some(false),
        ])
        .to_string();
        let mut targets = self
            .inner
            .diff_targets
            .0
            .lock()
            .expect("diff targets poisoned");
        targets.retain(|_, target| target.strong_count() > 0);
        if let Some(target) = targets.get(&key).and_then(Weak::upgrade) {
            return target;
        }
        let (results, latest) = watch::channel(None);
        let task = tokio::spawn(self.clone().compute_diff(root, request, results));
        let target = Arc::new(Target {
            latest,
            task: task.abort_handle(),
        });
        targets.insert(key, Arc::downgrade(&target));
        target
    }

    async fn compute_diff(
        self,
        root: PathBuf,
        request: Arc<DiffSubscribeRequestPayload>,
        results: watch::Sender<Option<Arc<Outcome>>>,
    ) {
        // Observe before reading so changes during the first read remain pending.
        let wake = Arc::new(tokio::sync::Notify::new());
        let watch =
            CheckoutWatch::start(&self, &root.to_string_lossy(), wake.clone(), DIFF_DEBOUNCE).await;
        loop {
            let (path, asked) = (root.clone(), Arc::clone(&request));
            let next = Arc::new(blocking(move || diff::compare(&path, &asked)).await);
            results.send_if_modified(|latest| {
                let changed = latest.as_ref() != Some(&next);
                *latest = Some(next);
                changed
            });
            match &watch {
                Some(watch) => watch.wait_for_change(&wake).await,
                None => tokio::time::sleep(self.poll_interval()).await,
            }
        }
    }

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
        let place = json!({"type": "diff.subscribe.request", "cwd": request.cwd});
        let target = self.diff_target(root, request);
        let subscription_id = ids.response_id.clone();
        let owner = ids.id.clone();
        let number = slot.slot;
        let outbound = ctx.subscription_outbound(&ids.id);
        let mut disconnect = ctx.disconnect_watch();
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
            let mut latest = target.latest.clone();
            while revisions.send(&mut latest, &outbound).await {
                tokio::select! {
                    _ = disconnect.wait_for(|closed| *closed) => return,
                    changed = latest.changed() => if changed.is_err() {
                        return;
                    }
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
        ctx.hold_subscription_to(&owner, Needs::place(place));
        if respond(subscription_id, number, None).await {
            let _ = start.send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::{OutboundFrame, outbound_channel};
    use paseo_protocol::binary_frames::decode_diff_frame;
    use paseo_protocol::{DiffEndpoint, DiffHunk, DiffLine, DiffLineType};

    fn request(base: DiffEndpoint, highlight: Option<bool>) -> Arc<DiffSubscribeRequestPayload> {
        Arc::new(DiffSubscribeRequestPayload {
            request_id: uuid::Uuid::new_v4().to_string(),
            cwd: "ignored".into(),
            base,
            head: DiffEndpoint::Worktree,
            merge_base: None,
            ignore_whitespace: None,
            highlight,
        })
    }

    #[tokio::test]
    async fn the_same_comparison_is_computed_once() {
        let home = tempfile::tempdir().unwrap();
        let git = GitRuntimeService::new(
            home.path().into(),
            "gh".into(),
            std::time::Duration::from_secs(5),
            Arc::default(),
        );
        let root = home.path().to_path_buf();
        let index = || request(DiffEndpoint::Index, None);
        let first = git.diff_target(root.clone(), index());
        let second = git.diff_target(root.clone(), index());
        assert!(Arc::ptr_eq(&first, &second));
        let other = git.diff_target(root.clone(), request(DiffEndpoint::Empty, None));
        assert!(!Arc::ptr_eq(&first, &other));
        // Plain text is not the same as colored text.
        let plain = git.diff_target(root.clone(), request(DiffEndpoint::Index, Some(false)));
        assert!(!Arc::ptr_eq(&first, &plain));
        drop(plain);
        // The last subscription to leave stops it.
        let gone = Arc::downgrade(&first);
        drop(first);
        assert!(gone.upgrade().is_some());
        drop(second);
        assert!(gone.upgrade().is_none());
        git.diff_target(root, request(DiffEndpoint::Empty, None));
        assert_eq!(git.inner.diff_targets.0.lock().unwrap().len(), 1);
    }

    /// Three files whose bodies each fill a frame.
    fn comparison(content: &str) -> Option<Arc<Outcome>> {
        let files = ["a", "b", "c"].map(|path| ParsedDiffFile {
            path: path.into(),
            old_path: None,
            is_new: true,
            is_deleted: false,
            additions: 1.,
            deletions: 0.,
            hunks: vec![DiffHunk {
                old_start: 0.,
                old_count: 0.,
                new_start: 1.,
                new_count: 1.,
                lines: vec![DiffLine {
                    r#type: DiffLineType::Add,
                    content: content.repeat(BODIES_BYTES),
                    tokens: None,
                }],
            }],
            status: Some(DiffFileStatus::Ok),
        });
        Some(Arc::new(Ok(Comparison {
            base_sha: String::new(),
            head_sha: String::new(),
            merge_base_sha: String::new(),
            files: files.into(),
        })))
    }

    #[tokio::test]
    async fn a_newer_result_cuts_the_revision_being_sent_short() {
        let (_open, closed) = watch::channel(false);
        let (outbound, mut frames) = outbound_channel(1, closed);
        let (results, mut latest) = watch::channel(comparison("x"));
        let sending = tokio::spawn(async move {
            let mut revisions = Revisions {
                slot: DiffSlots::default().reserve().unwrap(),
                revision: 0,
                sent: None,
            };
            while revisions.send(&mut latest, &outbound).await {
                if latest.changed().await.is_err() {
                    return;
                }
            }
        });
        let mut results = Some(results);
        let mut seen = Vec::new();
        while let Some(frame) = frames.recv().await {
            let OutboundFrame::Binary(bytes) = frame else {
                panic!("a diff frame");
            };
            let (_, revision, frame) = decode_diff_frame(&bytes).unwrap();
            let kind = match frame {
                DiffFrame::Begin { base_revision, .. } => {
                    assert_eq!(base_revision, 0, "nothing was committed yet");
                    // The rest of this revision is out of date before it is sent.
                    if revision == 1 {
                        let results = results.as_ref().unwrap();
                        results.send_replace(comparison("y"));
                    }
                    "begin"
                }
                DiffFrame::Bodies { files } => {
                    if revision == 2 {
                        assert!(files[0].hunks[0].lines[0].content.starts_with('y'));
                    }
                    "bodies"
                }
                DiffFrame::End { .. } => {
                    // Nothing more to wait for.
                    results = None;
                    "end"
                }
            };
            seen.push((revision, kind));
        }
        sending.await.unwrap();
        assert!(!seen.contains(&(1, "end")), "{seen:?}");
        assert!(seen.iter().filter(|(revision, _)| *revision == 1).count() < 4);
        let second: Vec<_> = seen.iter().filter(|(revision, _)| *revision == 2).collect();
        assert_eq!(second.len(), 5);
        assert_eq!(second[4].1, "end");
    }
}
