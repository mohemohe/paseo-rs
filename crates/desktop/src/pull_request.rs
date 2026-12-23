//! What the explorer's pull request tab loads and hands to a chat: the reviews and comments of
//! the pull request, and the logs of its failed checks (upstream `git/pull-request-panel`).
use std::collections::BTreeMap;
use std::time::Duration;

use paseo_protocol::{
    CheckDetails, Pipeline, PullRequestTimelineItem as Item, PullRequestTimelineKind as Kind,
    PullRequestTimelineLocation as Location, PullRequestTimelineResponse,
    PullRequestTimelineReviewState as ReviewState,
};

use crate::State;
use crate::bridge::{BridgeCommand, ExplorerReply, PullRequestRead};
use crate::composer;
use crate::explorer::ExplorerTab;
use crate::i18n::{Lang, tr, trf};
use crate::sidebar_model::{CheckKind, PrCheck, PrPipeline, PullRequestHint};
use crate::state::{ComposerDraftKey, Page};

/// One workspace's pull request tab.
#[derive(Debug, Default)]
pub(crate) struct Pane {
    /// The pull request the timeline was last asked for, without its checks.
    requested: Option<PullRequestHint>,
    request: Option<u64>,
    /// `None` before the first answer, and for a daemon that has no timelines.
    pub(crate) timeline: Option<Result<PullRequestTimelineResponse, String>>,
    /// Entries the user folded (`true`) or unfolded, by pull request and entry.
    folded: BTreeMap<(Option<u64>, String), bool>,
    /// Check groups the user folded.
    pub(crate) folded_checks: Vec<CheckKind>,
    /// The jobs of the GitLab pipeline last shown.
    jobs: Option<Jobs>,
    /// Failed checks on their way to a chat, by request.
    checks: BTreeMap<u64, PendingCheck>,
}

/// How often the jobs of a running pipeline are read again.
const LIVE_PIPELINE: Duration = Duration::from_secs(15);

/// The jobs of one GitLab pipeline (upstream `useGitLabPipeline`).
#[derive(Debug)]
pub(crate) struct Jobs {
    of: PrPipeline,
    request: Option<u64>,
    /// Asks again once the tab is visible.
    stale: bool,
    /// The last answer; `Ok(None)` is a check without a pipeline.
    pub(crate) result: Option<Result<Option<Pipeline>, String>>,
}

#[derive(Debug)]
struct PendingCheck {
    composer: ComposerDraftKey,
    pull_request: PullRequestHint,
    check: PrCheck,
}

impl Pane {
    pub(crate) fn loading(&self) -> bool {
        self.request.is_some()
    }

    pub(crate) fn adding(&self, check: &PrCheck) -> bool {
        self.checks.values().any(|pending| pending.check == *check)
    }

    /// Fails what is under way when the connection is lost.
    pub(crate) fn fail(&mut self, message: &str) {
        self.checks.clear();
        self.requested = None;
        self.expire_jobs();
        if self.request.take().is_some() {
            self.timeline = Some(Err(message.to_owned()));
        }
    }

    pub(crate) fn jobs_of(&self, pipeline: &PrPipeline) -> Option<&Jobs> {
        self.jobs.as_ref().filter(|jobs| jobs.of.id == pipeline.id)
    }

    fn expire_jobs(&mut self) {
        if let Some(jobs) = &mut self.jobs {
            jobs.request = None;
            jobs.stale = true;
        }
    }

    pub(crate) fn is_folded(&self, number: Option<u64>, entry: &Entry<'_>) -> bool {
        self.folded
            .get(&(number, entry.id()))
            .copied()
            .unwrap_or_else(|| entry.settled())
    }

    pub(crate) fn toggle_checks(&mut self, kind: CheckKind) {
        let before = self.folded_checks.len();
        self.folded_checks.retain(|folded| *folded != kind);
        if self.folded_checks.len() == before {
            self.folded_checks.push(kind);
        }
    }
}

/// A review thread: the first comment and its replies.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Thread<'a> {
    pub(crate) id: &'a str,
    /// Absent for a discussion without a file position.
    pub(crate) location: Option<&'a Location>,
    pub(crate) resolved: Option<bool>,
    pub(crate) comments: Vec<&'a Item>,
}

/// Upstream `PrTimelineEntry`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Entry<'a> {
    Single(&'a Item),
    Thread(Thread<'a>),
    Review(&'a Item, Vec<Thread<'a>>),
}

impl Entry<'_> {
    pub(crate) fn id(&self) -> String {
        match self {
            Self::Single(item) | Self::Review(item, _) => item.id.clone(),
            Self::Thread(thread) => format!("thread:{}", thread.id),
        }
    }

    /// Resolved and outdated threads start folded.
    fn settled(&self) -> bool {
        match self {
            Self::Review(..) => false,
            Self::Single(item) => item.location.as_ref().is_some_and(|location| {
                location.is_resolved == Some(true) || location.is_outdated == Some(true)
            }),
            Self::Thread(thread) => {
                thread.resolved == Some(true)
                    || thread
                        .location
                        .is_some_and(|location| location.is_outdated == Some(true))
            }
        }
    }
}

/// Upstream `buildPrTimeline`: comments of one thread together, and threads under the review
/// they were submitted with.
pub(crate) fn entries(items: &[Item]) -> Vec<Entry<'_>> {
    let mut entries: Vec<Entry<'_>> = Vec::new();
    for item in items {
        let empty = item.body.trim().is_empty();
        if empty && (item.kind == Kind::Comment || review_state(item) == ReviewState::Commented) {
            continue;
        }
        let location = item.location.as_ref();
        let thread_id = item
            .thread_id
            .as_deref()
            .or_else(|| location?.thread_id.as_deref());
        let Some(id) = thread_id else {
            entries.push(Entry::Single(item));
            continue;
        };
        let open = entries.iter_mut().find_map(|entry| match entry {
            Entry::Thread(thread) if thread.id == id => Some(thread),
            _ => None,
        });
        match open {
            Some(thread) => thread.comments.push(item),
            None => entries.push(Entry::Thread(Thread {
                id,
                location,
                resolved: location
                    .and_then(|location| location.is_resolved)
                    .or(item.thread_is_resolved),
                comments: vec![item],
            })),
        }
    }
    let (threads, mut entries): (Vec<_>, Vec<_>) = entries
        .into_iter()
        .enumerate()
        .partition(|(_, entry)| matches!(entry, Entry::Thread(_)));
    for (index, entry) in threads {
        let Entry::Thread(thread) = entry else {
            continue;
        };
        let review = thread.comments[0].review_id.as_deref().and_then(|id| {
            entries.iter_mut().find(|(_, entry)| {
                matches!(entry, Entry::Single(item) | Entry::Review(item, _)
                    if item.kind == Kind::Review && item.id == id)
            })
        });
        match review {
            Some((_, Entry::Review(_, threads))) => threads.push(thread),
            Some((_, entry @ Entry::Single(_))) => {
                if let Entry::Single(item) = entry {
                    *entry = Entry::Review(item, vec![thread]);
                }
            }
            _ => entries.push((index, Entry::Thread(thread))),
        }
    }
    entries.sort_by_key(|(index, _)| *index);
    entries.into_iter().map(|(_, entry)| entry).collect()
}

pub(crate) fn review_state(item: &Item) -> ReviewState {
    item.review_state.unwrap_or_default()
}

/// Upstream `formatAge`.
pub(crate) fn age(lang: Lang, created_at: i64, now: i64) -> String {
    let minutes = now.saturating_sub(created_at).max(0) / 60_000;
    let (hours, days) = (minutes / 60, minutes / 1440);
    let (label, count) = match (minutes, hours, days) {
        (0, ..) => return tr(lang, "たった今").to_owned(),
        (_, 0, _) => ("{0}分前", minutes),
        (_, _, 0) => ("{0}時間前", hours),
        (_, _, ..30) => ("{0}日前", days),
        (_, _, ..365) => ("{0}か月前", days / 30),
        _ => ("{0}年前", days / 365),
    };
    trf(lang, label, &[&count.to_string()])
}

pub(crate) fn now_millis() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

/// `src/lib.rs:12-14`.
pub(crate) fn path_and_lines(location: &Location) -> String {
    match (location.start_line, location.line) {
        (Some(start), Some(line)) => format!("{}:{start}-{line}", location.path),
        (None, Some(line)) => format!("{}:{line}", location.path),
        _ => location.path.clone(),
    }
}

pub(crate) fn can_add(item: &Item) -> bool {
    !item.body.trim().is_empty()
        || (item.kind == Kind::Review && review_state(item) == ReviewState::ChangesRequested)
}

/// `body` with its HTML pictures as Markdown ones, which is how GitHub writes a pasted
/// screenshot (the `img` part of upstream `normalizeMarkdownHtml`).
pub(crate) fn markdown_pictures(body: &str) -> String {
    use pulldown_cmark::{Event, Parser, Tag};
    if !body.contains('<') {
        return body.to_owned();
    }
    let mut converted = String::new();
    let mut copied = 0;
    for (event, range) in Parser::new(body).into_offset_iter() {
        let block = match event {
            Event::Start(Tag::HtmlBlock) => true,
            Event::InlineHtml(_) => false,
            _ => continue,
        };
        // A picture among other tags needs its own paragraph to be read as Markdown.
        let apart = if block && !starts_picture(&body[range.clone()]) {
            "\n\n"
        } else {
            ""
        };
        let mut at = range.start;
        while let Some(found) = body[at..range.end].find('<') {
            at += found;
            let tag = &body[at..range.end];
            if tag.starts_with("<!--") {
                at += tag.find("-->").unwrap_or(tag.len());
                continue;
            }
            let (source, alt, length) = match picture(tag) {
                Some(picture) if starts_picture(tag) => picture,
                _ => {
                    at += 1;
                    continue;
                }
            };
            converted.push_str(&body[copied..at]);
            let source = source.replace('<', "%3C").replace('>', "%3E");
            let alt = alt.replace('[', "\\[").replace(']', "\\]");
            converted.push_str(&format!("{apart}![{alt}](<{source}>){apart}"));
            at += length;
            copied = at;
        }
    }
    converted.push_str(&body[copied..]);
    converted
}

fn starts_picture(tag: &str) -> bool {
    tag.get(..4)
        .is_some_and(|name| name.eq_ignore_ascii_case("<img"))
        && tag[4..].starts_with(|next: char| next.is_ascii_whitespace())
}

/// The source, the alternative text and the length of the `<img …>` that `tag` starts with.
fn picture(tag: &str) -> Option<(&str, &str, usize)> {
    let (mut source, mut alt) = (None, "");
    let mut rest = tag.get(4..)?;
    loop {
        rest = rest.trim_start_matches(|next: char| next.is_ascii_whitespace() || next == '/');
        if let Some(after) = rest.strip_prefix('>') {
            return Some((source?, alt, tag.len() - after.len()));
        }
        let end = rest.find(|next: char| next.is_ascii_whitespace() || "=/>".contains(next))?;
        let name = &rest[..end];
        rest = rest[end..].trim_start();
        let Some(value) = rest.strip_prefix('=') else {
            continue;
        };
        let value = value.trim_start();
        let quote = value.chars().next().filter(|quote| "\"'".contains(*quote));
        let value = &value[quote.map_or(0, char::len_utf8)..];
        let end = value.find(|next: char| match quote {
            Some(quote) => next == quote,
            None => next.is_ascii_whitespace() || next == '>',
        })?;
        rest = &value[end + quote.map_or(0, char::len_utf8)..];
        let value = value[..end].trim();
        if name.eq_ignore_ascii_case("src") && !value.is_empty() && !value.contains('\n') {
            source = Some(value);
        } else if name.eq_ignore_ascii_case("alt") {
            alt = value;
        }
    }
}

/// How a forge names itself, a pull request and its number.
pub(crate) fn forge_words(url: &str) -> (&'static str, &'static str, &'static str, char) {
    if url.contains("/merge_requests/") {
        ("GitLab", "merge request", "Merge request", '!')
    } else if url.contains("/pulls/") {
        ("Gitea", "pull request", "Pull request", '#')
    } else {
        ("GitHub", "pull request", "Pull request", '#')
    }
}

/// Text for a chat, in the language of upstream's own attachments: agents read it.
struct Attachment {
    id: String,
    title: String,
    text: String,
}

fn heading(pull_request: &PullRequestHint, what: &str) -> Vec<String> {
    let (brand, noun, name, prefix) = forge_words(&pull_request.url);
    let number = pull_request.number.unwrap_or_default();
    vec![
        format!("{brand} {noun} {what}"),
        format!("{name}: {prefix}{number} {}", pull_request.details.title),
        format!("{name} URL: {}", pull_request.url),
    ]
}

fn attachment_id(pull_request: &PullRequestHint, id: &str) -> String {
    format!("{}:{id}", pull_request.number.unwrap_or_default())
}

fn activity_attachment(pull_request: &PullRequestHint, item: &Item, now: i64) -> Attachment {
    let review = item.kind == Kind::Review;
    let mut lines = heading(pull_request, if review { "review" } else { "comment" });
    lines.push(format!("URL: {}", item.url));
    lines.push(format!("Author: {}", item.author));
    if review {
        let state = match review_state(item) {
            ReviewState::Approved => "approved",
            ReviewState::ChangesRequested => "changes_requested",
            ReviewState::Commented => "commented",
        };
        lines.push(format!("State: {state}"));
    }
    lines.push(format!("Created: {}", age(Lang::En, item.created_at, now)));
    if let Some(location) = &item.location {
        lines.push(format!("Location: {}", path_and_lines(location)));
    }
    let body = item.body.trim();
    if !body.is_empty() {
        lines.extend([String::new(), body.to_owned()]);
    }
    Attachment {
        id: attachment_id(pull_request, &item.id),
        title: item.author.clone(),
        text: lines.join("\n"),
    }
}

fn thread_attachment(pull_request: &PullRequestHint, thread: &Thread<'_>, now: i64) -> Attachment {
    let mut lines = heading(pull_request, "review thread");
    lines.push(format!("URL: {}", thread.comments[0].url));
    let location = thread.location.map(path_and_lines);
    if let Some(location) = &location {
        lines.push(format!("Location: {location}"));
    }
    if let Some(resolved) = thread.resolved {
        let state = if resolved { "resolved" } else { "unresolved" };
        lines.push(format!("Thread state: {state}"));
    }
    if thread.location.and_then(|location| location.is_outdated) == Some(true) {
        lines.push("Note: this thread is outdated (the code it refers to has changed)".to_owned());
    }
    let comments: Vec<_> = thread
        .comments
        .iter()
        .map(|comment| {
            let age = age(Lang::En, comment.created_at, now);
            format!("{} ({age}):\n{}", comment.author, comment.body.trim())
        })
        .collect();
    lines.extend([String::new(), comments.join("\n\n---\n\n")]);
    Attachment {
        id: attachment_id(pull_request, &format!("thread:{}", thread.id)),
        title: location.unwrap_or_else(|| "Discussion thread".to_owned()),
        text: lines.join("\n"),
    }
}

/// Upstream `buildPullRequestCheckContextAttachment`.
fn check_attachment(
    pull_request: &PullRequestHint,
    check: &PrCheck,
    details: Option<&CheckDetails>,
) -> Attachment {
    let some = |value: &paseo_protocol::OptionalNullable<String>| {
        value.as_value().filter(|value| !value.is_empty()).cloned()
    };
    let mut lines = heading(pull_request, "check");
    lines.push(format!("Check: {}", check.name));
    lines.push("Status: failure".to_owned());
    let conclusion = details.and_then(|details| some(&details.conclusion));
    lines.extend(conclusion.map(|conclusion| format!("Conclusion: {conclusion}")));
    let url = check.url.as_deref().unwrap_or(&pull_request.url);
    lines.push(format!("Check URL: {url}"));
    if let Some(details) = details {
        let url = some(&details.details_url).or_else(|| some(&details.url));
        lines.extend(url.map(|url| format!("Details URL: {url}")));
        if let Some(output) = details.output.as_value() {
            lines.extend(some(&output.title).map(|title| format!("Output title: {title}")));
            lines.extend(some(&output.summary).map(|text| format!("Output summary: {text}")));
            lines.extend(some(&output.text).map(|text| format!("Output text:\n{text}")));
        }
        if !details.annotations.is_empty() {
            lines.push("\nAnnotations:".to_owned());
        }
        for annotation in &details.annotations {
            let place = match (&annotation.path, annotation.start_line, annotation.end_line) {
                (None, ..) => "unknown location".to_owned(),
                (Some(path), Some(start), Some(end)) => format!("{path}:{start}-{end}"),
                (Some(path), Some(start), None) => format!("{path}:{start}"),
                (Some(path), None, _) => path.clone(),
            };
            let level = annotation.annotation_level.as_deref();
            let level = level.map(|level| format!(" {level}")).unwrap_or_default();
            let message = annotation.message.as_deref();
            let message = message.map(|text| format!(": {text}")).unwrap_or_default();
            lines.push(format!("- {place}{level}{message}"));
        }
        if !details.failed_jobs.is_empty() {
            lines.push("\nFailed jobs:".to_owned());
        }
        for job in &details.failed_jobs {
            let outcome = some(&job.conclusion).or_else(|| some(&job.status));
            let outcome = outcome.as_deref().unwrap_or("unknown");
            lines.push(format!("- {}: {outcome}", job.name));
            lines.extend(some(&job.url).map(|url| format!("  {url}")));
            if let Some(log) = &job.log_tail {
                lines.push("  ```".to_owned());
                lines.extend(log.split('\n').map(|line| format!("  {line}")));
                lines.push("  ```".to_owned());
            }
            if job.log_truncated == Some(true) {
                lines.push("  Log tail truncated to the latest capped lines.".to_owned());
            }
        }
        if details.truncated {
            let (brand, ..) = forge_words(&pull_request.url);
            lines.push(format!(
                "\nNote: Check details were truncated by {brand}/API or local caps."
            ));
        }
    }
    let id = match check.check_run_id {
        Some(id) => format!("check-run:{id}"),
        None => format!("check:{}", check.name),
    };
    Attachment {
        id: attachment_id(pull_request, &id),
        title: check.name.clone(),
        text: lines.join("\n"),
    }
}

impl State {
    pub(crate) fn pull_request_pane(&self) -> Option<&Pane> {
        self.explorer_model().map(|m| &m.pull_request)
    }

    fn pull_request_pane_mut(&mut self) -> &mut Pane {
        &mut self.explorer_model_mut().pull_request
    }

    /// Loads the timeline once the tab shows a pull request it does not have, or whose status
    /// changed since.
    pub(crate) fn sync_pull_request(&mut self) {
        self.sync_jobs(Duration::ZERO);
        let Some(shown) = self.visible_pull_request() else {
            return;
        };
        // Checks run on their own schedule and say nothing about reviews.
        let mut shown = shown.clone();
        shown.checks = None;
        shown.checks_quarters = 0;
        shown.details.checks.clear();
        shown.details.pipeline = None;
        let (Some(number), Some((owner, name))) = (shown.number, shown.details.repo.clone()) else {
            return;
        };
        let pane = self.pull_request_pane_mut();
        if pane.requested.as_ref() == Some(&shown) {
            return;
        }
        if pane
            .requested
            .as_ref()
            .is_some_and(|old| old.url != shown.url)
        {
            pane.timeline = None;
        }
        pane.requested = Some(shown);
        let request = self.read_pull_request(PullRequestRead::Timeline {
            number,
            owner,
            name,
        });
        self.pull_request_pane_mut().request = request;
    }

    fn visible_pull_request(&self) -> Option<&PullRequestHint> {
        let visible = self.live_mode
            && self.page == Page::Workspace
            && self.is_connected()
            && self.explorer_open
            && self.explorer_tab() == ExplorerTab::PullRequest;
        self.selected_pull_request().filter(|_| visible)
    }

    /// Loads the jobs of a visible pipeline, `after` a while if they are only out of date.
    fn sync_jobs(&mut self, after: Duration) {
        let Some((number, of)) = self
            .visible_pull_request()
            .and_then(|shown| shown.number.zip(shown.details.pipeline.clone()))
            .filter(|_| self.host_supports("forgeCheckDetails"))
        else {
            return;
        };
        let pane = self.pull_request_pane_mut();
        let old = pane.jobs.take();
        let mut jobs = match old {
            Some(jobs) if jobs.of == of && (jobs.request.is_some() || !jobs.stale) => {
                pane.jobs = Some(jobs);
                return;
            }
            // Another status of the same pipeline keeps the jobs until the answer.
            Some(jobs) if jobs.of.id == of.id => jobs,
            _ => Jobs {
                of: of.clone(),
                request: None,
                stale: true,
                result: None,
            },
        };
        let after = if jobs.of == of { after } else { Duration::ZERO };
        let id = of.id;
        jobs.of = of;
        jobs.request = self.read_pull_request(PullRequestRead::Pipeline { number, id, after });
        self.pull_request_pane_mut().jobs = Some(jobs);
    }

    pub(crate) fn refresh_pull_request(&mut self) {
        let pane = self.pull_request_pane_mut();
        pane.requested = None;
        pane.expire_jobs();
        self.sync_pull_request();
    }

    fn read_pull_request(&mut self, read: PullRequestRead) -> Option<u64> {
        let workspace = self.selected_workspace()?;
        let (workspace, cwd) = (workspace.id.clone(), workspace.path.clone());
        let generation = self.next_explorer_generation();
        self.bridge_commands
            .as_ref()?
            .send(BridgeCommand::ExplorerPullRequest {
                workspace,
                cwd,
                read,
                generation,
            })
            .ok()
            .map(|()| generation)
    }

    /// Takes an answer the tab of workspace `id` waits for, or gives it back.
    pub(crate) fn apply_pull_request(
        &mut self,
        id: &str,
        generation: u64,
        result: Result<ExplorerReply, String>,
    ) -> Option<Result<ExplorerReply, String>> {
        let Some(m) = self.explorers.get_mut(id) else {
            return Some(result);
        };
        let pane = &mut m.pull_request;
        if pane.request == Some(generation) {
            pane.request = None;
            pane.timeline = match result {
                Ok(ExplorerReply::Timeline(timeline)) => timeline.map(|timeline| Ok(*timeline)),
                Ok(_) => None,
                Err(message) => Some(Err(message)),
            };
            return None;
        }
        if let Some(jobs) = &mut pane.jobs
            && jobs.request == Some(generation)
        {
            jobs.request = None;
            jobs.stale = jobs.of.active();
            jobs.result = Some(match result {
                Ok(ExplorerReply::Check(details)) => Ok(details.pipeline.as_value().cloned()),
                Ok(_) => Ok(None),
                Err(message) => Err(message),
            });
            if id == self.selected_workspace {
                self.sync_jobs(LIVE_PIPELINE);
            }
            return None;
        }
        let Some(pending) = pane.checks.remove(&generation) else {
            return Some(result);
        };
        // The check itself is worth attaching even without its log.
        let details = match result {
            Ok(ExplorerReply::Check(details)) => Some(details),
            _ => None,
        };
        self.attach_check(&pending, details.as_deref());
        None
    }

    fn attach_check(&mut self, pending: &PendingCheck, details: Option<&CheckDetails>) {
        let attachment = check_attachment(&pending.pull_request, &pending.check, details);
        self.attach(&pending.composer, attachment);
    }

    fn attach(&mut self, key: &ComposerDraftKey, attachment: Attachment) {
        composer::attach_text(self, key, attachment.id, attachment.title, attachment.text);
    }

    /// Adds a failed check to the open chat, with its log if the forge has one.
    pub(crate) fn add_check_to_chat(&mut self, check: &PrCheck) {
        let Some(composer) = self
            .selected_composer_key()
            .filter(|_| self.explorer_chat_target())
        else {
            return;
        };
        let Some(pull_request) = self.selected_pull_request().cloned() else {
            return;
        };
        if self
            .pull_request_pane()
            .is_some_and(|pane| pane.adding(check))
        {
            return;
        }
        let read = pull_request
            .details
            .repo
            .clone()
            .filter(|_| check.check_run_id.is_some() || check.workflow_run_id.is_some())
            .filter(|_| self.live_mode && self.host_supports("forgeCheckDetails"))
            .map(|(owner, name)| PullRequestRead::Check {
                number: pull_request.number,
                owner,
                name,
                check_run_id: check.check_run_id,
                workflow_run_id: check.workflow_run_id,
            });
        let pending = PendingCheck {
            composer,
            pull_request,
            check: check.clone(),
        };
        match read.and_then(|read| self.read_pull_request(read)) {
            Some(request) => {
                self.pull_request_pane_mut().checks.insert(request, pending);
            }
            None => self.attach_check(&pending, None),
        }
    }

    /// Adds one entry of the timeline to the open chat, or everything that is not resolved.
    pub(crate) fn add_activity_to_chat(&mut self, only: Option<&str>) {
        let Some(key) = self
            .selected_composer_key()
            .filter(|_| self.explorer_chat_target())
        else {
            return;
        };
        let now = now_millis();
        let mut attachments = Vec::new();
        if let Some(pull_request) = self.selected_pull_request()
            && let Some(Ok(timeline)) = self.pull_request_pane().and_then(|p| p.timeline.as_ref())
        {
            let wanted = |id: &str| only.is_none_or(|only| only == id);
            let mut item = |item: &Item| {
                if wanted(&item.id) && can_add(item) {
                    attachments.push(activity_attachment(pull_request, item, now));
                }
            };
            let (mut open, mut whole) = (Vec::new(), Vec::new());
            for entry in entries(&timeline.items) {
                match entry {
                    Entry::Single(single) => item(single),
                    Entry::Thread(thread) => open.push(thread),
                    Entry::Review(review, threads) => {
                        item(review);
                        open.extend(threads);
                    }
                }
            }
            for thread in open {
                if only.is_some() {
                    thread.comments.iter().for_each(|comment| item(comment));
                }
                let id = format!("thread:{}", thread.id);
                if wanted(&id) && (only.is_some() || thread.resolved != Some(true)) {
                    whole.push(thread_attachment(pull_request, &thread, now));
                }
            }
            attachments.extend(whole);
        }
        for attachment in attachments {
            self.attach(&key, attachment);
        }
    }

    pub(crate) fn fold_activity(&mut self, entry: String, folded: bool) {
        let number = self.selected_pull_request().and_then(|pr| pr.number);
        let pane = self.pull_request_pane_mut();
        pane.folded.insert((number, entry), folded);
    }

    pub(crate) fn toggle_check_group(&mut self, kind: CheckKind) {
        self.pull_request_pane_mut().toggle_checks(kind);
    }
}

#[cfg(test)]
#[path = "pull_request_tests.rs"]
mod tests;
