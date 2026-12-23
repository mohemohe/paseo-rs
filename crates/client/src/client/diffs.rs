//! `diff.subscribe` (upstream `packages/client/src/diff/{index,stream}.ts`).
//!
//! The host sends a diff as numbered revisions that carry only the hunks of the files that
//! changed. This module puts each revision together and hands it out as the full snapshot of a
//! [`SessionOutboundMessage::CheckoutDiffUpdate`], the form older hosts send themselves.

use std::collections::{HashMap, HashSet};

use paseo_protocol::binary_frames::{DiffEntry, DiffFrame, decode_diff_frame};
use paseo_protocol::{
    CheckoutDiffCompare, CheckoutDiffMode, CheckoutDiffSubscriptionPayload, CheckoutError,
    CheckoutErrorCode, DiffEndpoint, DiffError, DiffErrorCode, DiffHunk,
    DiffSubscribeRequestPayload, DiffUnsubscribeRequestPayload, ParsedDiffFile, RequiredNullable,
    SessionInboundMessage, SessionOutboundMessage, SubscribeCheckoutDiffResponsePayload,
    WSOutboundMessage,
};
use tokio::time::timeout;

use super::{ClientError, DaemonClient, new_request_id, server_feature};

const FEATURE: &str = "diffSubscription";

struct Pending {
    revision: u64,
    base_revision: u64,
    entries: Vec<DiffEntry>,
    bodies: HashMap<String, Vec<DiffHunk>>,
}

/// The revisions of one subscription. `End` commits a revision.
#[derive(Default)]
pub(super) struct DiffStream {
    subscription_id: String,
    cwd: String,
    pending: Option<Pending>,
    committed: Option<(u64, Vec<ParsedDiffFile>)>,
}

impl DiffStream {
    fn update(
        &self,
        files: Vec<ParsedDiffFile>,
        diff_too_large: bool,
        error: Option<CheckoutError>,
    ) -> CheckoutDiffSubscriptionPayload {
        CheckoutDiffSubscriptionPayload {
            subscription_id: self.subscription_id.clone(),
            cwd: self.cwd.clone(),
            files,
            error: RequiredNullable::from(error),
            diff_too_large: Some(diff_too_large),
        }
    }

    fn receive(
        &mut self,
        revision: u64,
        frame: DiffFrame,
    ) -> Result<Option<CheckoutDiffSubscriptionPayload>, String> {
        match frame {
            DiffFrame::Begin {
                base_revision,
                entries,
                ..
            } => {
                let committed = self.committed.as_ref().map(|(revision, _)| *revision);
                if base_revision != 0 && Some(base_revision) != committed {
                    return Err("Unknown diff base revision".into());
                }
                let paths: HashSet<_> = entries.iter().map(|entry| &entry.path).collect();
                if paths.len() != entries.len() {
                    return Err("Duplicate diff entry".into());
                }
                self.pending = Some(Pending {
                    revision,
                    base_revision,
                    entries,
                    bodies: HashMap::new(),
                });
                Ok(None)
            }
            DiffFrame::Bodies { files } => {
                if let Some(pending) = self.pending.as_mut().filter(|p| p.revision == revision) {
                    for file in files {
                        if pending.bodies.insert(file.path, file.hunks).is_some() {
                            return Err("Duplicate diff body".into());
                        }
                    }
                }
                Ok(None)
            }
            DiffFrame::End {
                diff_too_large,
                omitted,
                error,
            } => {
                let Some(mut pending) = self.pending.take_if(|p| p.revision == revision) else {
                    return Ok(None);
                };
                let previous = self.committed.take();
                if let Some(error) = error {
                    let error = checkout_error(error);
                    return Ok(Some(self.update(Vec::new(), false, Some(error))));
                }
                let mut previous: HashMap<_, _> = previous
                    .filter(|_| pending.base_revision != 0)
                    .into_iter()
                    .flat_map(|(_, files)| files)
                    .map(|file| (file.path.clone(), file))
                    .collect();
                let omitted: HashSet<_> = omitted.into_iter().collect();
                let mut files = Vec::with_capacity(pending.entries.len());
                for entry in &pending.entries {
                    let omitted = omitted.contains(&entry.path);
                    if entry.binary || omitted {
                        files.push(entry.file(Vec::new(), omitted));
                    } else if entry.body {
                        let hunks = pending
                            .bodies
                            .remove(&entry.path)
                            .ok_or_else(|| format!("Missing diff body: {}", entry.path))?;
                        files.push(entry.file(hunks, false));
                    } else {
                        let old = previous
                            .remove(&entry.path)
                            .ok_or_else(|| format!("Missing inherited diff: {}", entry.path))?;
                        files.push(ParsedDiffFile {
                            status: old.status,
                            ..entry.file(old.hunks, false)
                        });
                    }
                }
                self.committed = Some((revision, files.clone()));
                Ok(Some(self.update(files, diff_too_large, None)))
            }
        }
    }
}

fn checkout_error(error: DiffError) -> CheckoutError {
    CheckoutError {
        code: match error.code {
            DiffErrorCode::NotGitRepo => CheckoutErrorCode::NotGitRepo,
            _ => CheckoutErrorCode::Unknown,
        },
        message: error.message,
    }
}

/// The endpoints of a checkout comparison. `None` when the caller leaves the base branch to
/// the host, which only the older request can.
fn endpoints(compare: &CheckoutDiffCompare) -> Option<(DiffEndpoint, DiffEndpoint, Option<bool>)> {
    let rev = |rev: &str| DiffEndpoint::Rev {
        rev: rev.to_owned(),
    };
    let head = match compare.mode {
        CheckoutDiffMode::Uncommitted => {
            return Some((rev("HEAD"), DiffEndpoint::Worktree, None));
        }
        CheckoutDiffMode::Base => rev("HEAD"),
        CheckoutDiffMode::All => DiffEndpoint::Worktree,
    };
    let base = compare.base_ref.as_deref()?.trim();
    (!base.is_empty()).then(|| (rev(base), head, Some(true)))
}

impl DaemonClient {
    /// Whether the host compares exact revisions and streams them per file. Such a host takes
    /// the checkout status's `comparisonBaseRef` as a base.
    pub fn supports_diff_subscription(&self) -> bool {
        server_feature(&self.server_info, FEATURE)
    }

    /// Whether [`Self::subscribe_checkout_diff`] streams `compare` with `diff.subscribe`. The
    /// older requests then have nothing to add: they compare with another base branch.
    pub fn streams_checkout_diff(&self, compare: &CheckoutDiffCompare) -> bool {
        self.supports_diff_subscription() && endpoints(compare).is_some()
    }

    /// Subscribes with `diff.subscribe` and waits for the first revision. `None` when the host
    /// or the comparison needs the older request.
    pub(super) async fn subscribe_diff_stream(
        &mut self,
        cwd: &str,
        compare: &CheckoutDiffCompare,
    ) -> Result<Option<SubscribeCheckoutDiffResponsePayload>, ClientError> {
        let Some((base, head, merge_base)) =
            endpoints(compare).filter(|_| self.supports_diff_subscription())
        else {
            return Ok(None);
        };
        let request_id = new_request_id();
        let message = SessionInboundMessage::DiffSubscribe(Box::new(DiffSubscribeRequestPayload {
            request_id: request_id.clone(),
            cwd: cwd.to_owned(),
            base,
            head,
            merge_base,
            ignore_whitespace: compare.ignore_whitespace,
            highlight: None,
        }));
        let SessionOutboundMessage::DiffSubscribeResponse { payload } =
            self.request(message, &request_id).await?
        else {
            return Err(ClientError::protocol(
                "expected diff.subscribe.response from daemon",
            ));
        };
        if let Some(error) = payload.error.0 {
            return Ok(Some(SubscribeCheckoutDiffResponsePayload {
                subscription_id: String::new(),
                cwd: cwd.to_owned(),
                files: Vec::new(),
                error: RequiredNullable::from(Some(checkout_error(error))),
                diff_too_large: None,
                request_id,
            }));
        }
        let id = payload.subscription_id;
        self.diff_streams.insert(
            payload.slot,
            DiffStream {
                subscription_id: id.clone(),
                cwd: cwd.to_owned(),
                ..Default::default()
            },
        );
        let first = match timeout(self.request_timeout, self.first_diff_revision(&id)).await {
            Ok(first) => first,
            Err(_) => Err(ClientError::Timeout {
                message: format!("daemon request {request_id} timed out"),
            }),
        };
        match first {
            Ok(first) => Ok(Some(SubscribeCheckoutDiffResponsePayload {
                subscription_id: id,
                cwd: first.cwd,
                files: first.files,
                error: first.error,
                diff_too_large: first.diff_too_large,
                request_id,
            })),
            Err(error) => {
                let _ = self.unsubscribe_checkout_diff(&id).await;
                Err(error)
            }
        }
    }

    async fn first_diff_revision(
        &mut self,
        id: &str,
    ) -> Result<CheckoutDiffSubscriptionPayload, ClientError> {
        loop {
            let first = self.pending_events.iter().position(|event| {
                matches!(event, SessionOutboundMessage::CheckoutDiffUpdate { payload }
                    if payload.subscription_id == id)
            });
            if let Some(SessionOutboundMessage::CheckoutDiffUpdate { payload }) =
                first.and_then(|index| self.pending_events.remove(index))
            {
                return Ok(*payload);
            }
            match self.read_live_frame().await {
                Ok(Some(WSOutboundMessage::Session { message })) => {
                    self.pending_events.push_back(message);
                }
                // Another request's late failure.
                Ok(_) | Err(ClientError::Rpc { .. } | ClientError::InvalidResponse { .. }) => {}
                Err(error) => return Err(error),
            }
        }
    }

    /// Queues the snapshot a diff frame on one of this client's slots completes.
    pub(super) fn receive_diff_frame(&mut self, slot: u8, bytes: &[u8]) {
        let Some(stream) = self.diff_streams.get_mut(&slot) else {
            return;
        };
        let received = decode_diff_frame(bytes)
            .map_err(str::to_owned)
            .and_then(|(_, revision, frame)| stream.receive(revision, frame));
        let update = match received {
            Ok(None) => return,
            Ok(Some(update)) => update,
            Err(message) => {
                // The revisions no longer add up; ignore the slot until it is released.
                let error = CheckoutError {
                    code: CheckoutErrorCode::Unknown,
                    message,
                };
                let update = stream.update(Vec::new(), false, Some(error));
                self.diff_streams.remove(&slot);
                update
            }
        };
        self.pending_events
            .push_back(SessionOutboundMessage::CheckoutDiffUpdate {
                payload: Box::new(update),
            });
    }

    pub async fn unsubscribe_checkout_diff(
        &mut self,
        subscription_id: &str,
    ) -> Result<(), ClientError> {
        let streams = self.diff_streams.len();
        self.diff_streams
            .retain(|_, stream| stream.subscription_id != subscription_id);
        if self.owned_subscriptions() {
            return self.release_subscription(subscription_id).await;
        }
        let message = if self.diff_streams.len() < streams {
            SessionInboundMessage::DiffUnsubscribe(Box::new(DiffUnsubscribeRequestPayload {
                subscription_id: subscription_id.to_owned(),
            }))
        } else {
            crate::unsubscribe_checkout_diff_request(subscription_id)
        };
        self.send(message).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use paseo_protocol::DiffFileStatus;
    use paseo_protocol::binary_frames::{DiffBody, DiffChange};

    fn entry(path: &str, body: bool) -> DiffEntry {
        DiffEntry {
            path: path.into(),
            old_path: None,
            change: DiffChange::Modified,
            binary: false,
            additions: 1,
            deletions: 0,
            body,
        }
    }

    fn begin(base_revision: u64, entries: Vec<DiffEntry>) -> DiffFrame {
        DiffFrame::Begin {
            base_revision,
            base_sha: String::new(),
            head_sha: String::new(),
            merge_base_sha: String::new(),
            entries,
        }
    }

    fn bodies(files: &[(&str, f64)]) -> DiffFrame {
        DiffFrame::Bodies {
            files: files
                .iter()
                .map(|(path, start)| DiffBody {
                    path: (*path).into(),
                    hunks: vec![DiffHunk {
                        old_start: *start,
                        old_count: 0.0,
                        new_start: 1.0,
                        new_count: 0.0,
                        lines: vec![],
                    }],
                })
                .collect(),
        }
    }

    fn end(omitted: &[&str]) -> DiffFrame {
        DiffFrame::End {
            diff_too_large: !omitted.is_empty(),
            omitted: omitted.iter().map(|path| (*path).into()).collect(),
            error: None,
        }
    }

    fn starts(update: &CheckoutDiffSubscriptionPayload) -> Vec<(&str, Option<f64>)> {
        update
            .files
            .iter()
            .map(|file| {
                (
                    file.path.as_str(),
                    file.hunks.first().map(|hunk| hunk.old_start),
                )
            })
            .collect()
    }

    #[test]
    fn a_revision_keeps_the_hunks_of_unchanged_files() {
        let mut stream = DiffStream::default();
        let first = begin(
            0,
            vec![entry("a", true), entry("b", true), entry("c", true)],
        );
        assert_eq!(stream.receive(1, first), Ok(None));
        assert_eq!(stream.receive(1, bodies(&[("a", 1.0)])), Ok(None));
        assert_eq!(stream.receive(1, bodies(&[("b", 2.0)])), Ok(None));
        let update = stream.receive(1, end(&["c"])).unwrap().unwrap();
        assert_eq!(
            starts(&update),
            [("a", Some(1.0)), ("b", Some(2.0)), ("c", None)]
        );
        assert_eq!(update.files[2].status, Some(DiffFileStatus::TooLarge));
        assert_eq!(update.diff_too_large, Some(true));

        // A newer Begin replaces a revision the host gave up on.
        let abandoned = begin(1, vec![entry("a", true)]);
        assert_eq!(stream.receive(2, abandoned), Ok(None));
        let next = begin(1, vec![entry("a", false), entry("b", true)]);
        assert_eq!(stream.receive(3, next), Ok(None));
        assert_eq!(stream.receive(2, end(&[])), Ok(None));
        assert_eq!(stream.receive(3, bodies(&[("b", 9.0)])), Ok(None));
        let update = stream.receive(3, end(&[])).unwrap().unwrap();
        assert_eq!(starts(&update), [("a", Some(1.0)), ("b", Some(9.0))]);

        // After an error the host starts over.
        assert_eq!(stream.receive(4, begin(0, vec![])), Ok(None));
        let failed = DiffFrame::End {
            diff_too_large: false,
            omitted: vec![],
            error: Some(DiffError {
                code: DiffErrorCode::RefNotFound,
                message: "gone".into(),
            }),
        };
        let update = stream.receive(4, failed).unwrap().unwrap();
        assert_eq!(update.error.0.unwrap().message, "gone");
        assert!(stream.receive(5, begin(3, vec![])).is_err());
    }

    #[test]
    fn incomplete_revisions_are_errors() {
        for (base, body) in [(0, true), (0, false)] {
            let mut stream = DiffStream::default();
            let frame = begin(base, vec![entry("a", body)]);
            assert_eq!(stream.receive(1, frame), Ok(None));
            assert!(stream.receive(1, end(&[])).is_err());
        }
        let mut stream = DiffStream::default();
        let twice = begin(0, vec![entry("a", true), entry("a", true)]);
        assert!(stream.receive(1, twice).is_err());
    }

    #[test]
    fn a_base_comparison_needs_its_branch() {
        let compare = |mode, base: Option<&str>| CheckoutDiffCompare {
            mode,
            base_ref: base.map(str::to_owned),
            ignore_whitespace: None,
        };
        let rev = |rev: &str| DiffEndpoint::Rev { rev: rev.into() };
        assert_eq!(
            endpoints(&compare(CheckoutDiffMode::Uncommitted, None)),
            Some((rev("HEAD"), DiffEndpoint::Worktree, None))
        );
        assert_eq!(endpoints(&compare(CheckoutDiffMode::All, None)), None);
        assert_eq!(endpoints(&compare(CheckoutDiffMode::Base, Some(" "))), None);
        assert_eq!(
            endpoints(&compare(CheckoutDiffMode::Base, Some("origin/main"))),
            Some((rev("origin/main"), rev("HEAD"), Some(true)))
        );
        assert_eq!(
            endpoints(&compare(CheckoutDiffMode::All, Some("origin/main"))),
            Some((rev("origin/main"), DiffEndpoint::Worktree, Some(true)))
        );
    }
}
