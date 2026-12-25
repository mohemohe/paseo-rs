//! Workspace-relative file buffers. Only the tab identity goes into the layout.
use super::{ActiveTab, Page, State, WorkspaceTab, WorkspaceTabSlot, open_workspace_tab};
use crate::bridge::{
    BINARY, BridgeCommand, FileOperation, FileReply, FileRequest, MAX_EDITABLE_BYTES,
};
use crate::file_panels::{FileKind, unread_kind};
use crate::i18n::{LangHandle, tr};
use crate::preferences::OpenSource;
use crate::vim::{Answer, Ask, Outcome, Place, Vim};
use paseo_protocol::{FileVersion, FileVersionKind, FileWriteResult, FsFileUpdatePayload};
use rune::{Image, ImageCache, ImageLimits, TextEdit, Tx};
use std::{
    cell::{Cell, RefCell},
    collections::BTreeMap,
    ops::Range,
    rc::Rc,
    sync::mpsc::Sender,
};

pub(crate) type Files = BTreeMap<(String, String), Model>;
type Commands<'a> = Option<&'a Sender<BridgeCommand>>;

/// Padding between the source viewport and the editor text, shared with the view.
pub(crate) const EDITOR_PADDING: f32 = 12.0;

pub(crate) fn is_home_relative_path(value: &str) -> bool {
    value == "~" || value.starts_with("~/") || value.starts_with("~\\")
}

fn trim_trailing_separators(value: &str) -> String {
    let normalized = value.replace('\\', "/");
    let bytes = normalized.as_bytes();
    let root = normalized == "/"
        || (bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || (bytes.len() == 3
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && bytes[2] == b'/');
    if root {
        normalized
    } else {
        normalized.trim_end_matches('/').to_owned()
    }
}

fn normalize_for_path_comparison(value: &str) -> String {
    let normalized = trim_trailing_separators(value);
    let bytes = normalized.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'/' {
        return format!(
            "{}{}",
            (bytes[0] as char).to_ascii_uppercase(),
            &normalized[1..]
        );
    }
    normalized
}

fn is_path_within_root(candidate: &str, root: &str) -> bool {
    let candidate = normalize_for_path_comparison(candidate);
    let root = normalize_for_path_comparison(root);
    if candidate.is_empty() || root.is_empty() {
        return false;
    }
    if root == "/" {
        return candidate.starts_with('/');
    }
    if candidate == root {
        return true;
    }
    candidate.starts_with(&format!("{root}/"))
}

/// Upstream `resolveFilePreviewReadTarget`: the `(cwd, path)` a file tab reads its path from.
/// Workspace-relative paths read from the workspace root; `~` paths from the home root; absolute
/// paths inside the workspace from the workspace root and other absolute paths from their
/// filesystem root.
pub(crate) fn resolve_file_preview_read_target(
    path: &str,
    workspace_root: &str,
) -> Option<(String, String)> {
    let preview_path = path.trim();
    if preview_path.is_empty() {
        return None;
    }
    if is_home_relative_path(preview_path) {
        return Some(("~".to_owned(), preview_path.to_owned()));
    }
    let workspace_root = workspace_root.trim();
    if !crate::file_links::is_absolute_link_path(preview_path) {
        if workspace_root.is_empty() || !crate::file_links::is_absolute_link_path(workspace_root) {
            return None;
        }
        return Some((workspace_root.to_owned(), preview_path.to_owned()));
    }
    // Directory probes run on the lexically collapsed path; compare and read the same path.
    let preview_path = collapsed_absolute(preview_path);
    let workspace_root = (!workspace_root.is_empty()
        && crate::file_links::is_absolute_link_path(workspace_root))
    .then(|| collapsed_absolute(workspace_root));
    if let Some(root) = workspace_root.as_deref()
        && is_path_within_root(&preview_path, root)
    {
        return Some((root.to_owned(), preview_path));
    }
    crate::sidebar_actions::filesystem_root(&preview_path).map(|root| (root, preview_path))
}

/// `value` with `.` and `..` folded lexically, using `/` separators. UNC paths keep their
/// `\\server\share` root, which `filesystem_root` needs to recognise the share.
pub(crate) fn collapsed_absolute(value: &str) -> String {
    if let Some(collapsed) = collapsed_unc(value) {
        return collapsed;
    }
    crate::file_links::collapse_path(std::path::Path::new(value))
        .to_string_lossy()
        .replace('\\', "/")
}

/// `value` folded lexically below its `\\server\share` root; `None` when it is not a UNC path
/// with both a server and a share. Accepts both `\\server\share` and the `//server/share` form
/// `resolve_path` produces, and returns the canonical backslash form `filesystem_root` reads.
pub(crate) fn collapsed_unc(value: &str) -> Option<String> {
    let rest = if let Some(rest) = value.strip_prefix("\\\\") {
        rest
    } else if value.starts_with("//") && !value.starts_with("///") {
        &value[2..]
    } else {
        return None;
    };
    let mut parts = rest.splitn(3, ['\\', '/']);
    let server = parts.next().filter(|part| !part.is_empty())?;
    let share = parts.next().filter(|part| !part.is_empty())?;
    let root = format!("\\\\{server}\\{share}");
    let mut segments: Vec<&str> = Vec::new();
    for segment in parts.next().unwrap_or_default().split(['\\', '/']) {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    Some(if segments.is_empty() {
        root
    } else {
        format!("{root}\\{}", segments.join("\\"))
    })
}

/// Upstream `AUTOSAVE_DELAY_MS`.
const AUTOSAVE_DELAY: f64 = 0.8;
/// Lines of context kept above a line link's target line.
const SCROLL_MARGIN_LINES: f32 = 3.0;
/// Frames to wait for the source panel's layout before dropping a pending line scroll.
const SCROLL_LAYOUT_RETRIES: u8 = 4;

/// The source editor viewport, reported by the view.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct FileViewport {
    /// Top of the scroll viewport in window points.
    pub(crate) top: f32,
    /// Vertical scroll offset of the source content.
    pub(crate) offset: f32,
    pub(crate) height: f32,
    /// Its left and right edges in window points.
    pub(crate) left: f32,
    pub(crate) right: f32,
}

impl FileViewport {
    /// How many lines fit without scrolling.
    pub(crate) fn rows(&self) -> usize {
        let height = self.height - 2. * EDITOR_PADDING;
        (height / crate::theme::type_scale::code().line_px()).max(1.) as usize
    }

    /// The part of the source that shows, in steps of half a viewport.
    pub(crate) fn step(&self, offset: f32) -> usize {
        let half = (self.rows() / 2).max(1) as f32;
        let lines = offset.max(0.) / crate::theme::type_scale::code().line_px();
        (lines / half) as usize
    }

    /// The lines of the step that shows and half a viewport around them. Rune paints a text as
    /// slowly as it has spans, shown or not.
    fn painted_lines(&self) -> Range<usize> {
        let half = (self.rows() / 2).max(1);
        let step = self.step(self.offset);
        step.saturating_sub(1) * half..(step + 5) * half
    }
}

/// Whether the lines of the file wrap: Markdown is prose (upstream `WRAPPED_EXTENSIONS`).
pub(crate) fn wraps(path: &str) -> bool {
    let extension = path.rsplit('.').next().unwrap_or_default();
    ["md", "markdown"]
        .iter()
        .any(|name| extension.eq_ignore_ascii_case(name))
}

/// A line link's scroll into the source viewport, consumed once it is laid out.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ScrollTarget {
    /// 1-based line to reveal, clamped to the document.
    line: u64,
    /// First byte of the linked logical line.
    byte: usize,
    /// Where the line goes; otherwise it is only brought into view.
    place: Option<Place>,
    /// Layout attempts made while waiting for the source panel to mount.
    retries: u8,
}

/// The scroll container key of the open file's source panel.
pub(crate) fn source_viewport_key(workspace: &str, path: &str) -> String {
    format!("file-source-{workspace}-{path}")
}

#[derive(PartialEq)]
pub(crate) struct Stamp {
    modified_at: String,
    revision: Option<String>,
}

/// The line breaks of a file (upstream `FileLineSeparator`). The editor's are all `\n`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum LineBreak {
    #[default]
    Lf,
    CrLf,
    Cr,
}

impl LineBreak {
    /// The first one of `text`.
    fn of(text: &str) -> Self {
        match text.find(['\r', '\n']).map(|at| &text[at..]) {
            Some(rest) if rest.starts_with("\r\n") => Self::CrLf,
            Some(rest) if rest.starts_with('\r') => Self::Cr,
            _ => Self::Lf,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Lf => "\n",
            Self::CrLf => "\r\n",
            Self::Cr => "\r",
        }
    }

    /// How large `text` of the editor is in the file.
    fn file_size(self, text: &str) -> u64 {
        let more = match self {
            Self::CrLf => text.bytes().filter(|byte| *byte == b'\n').count(),
            _ => 0,
        };
        (text.len() + more) as u64
    }

    /// `text` of the editor as the file has it.
    fn file_text(self, text: &str) -> String {
        match self {
            Self::Lf => text.to_owned(),
            _ => text.replace('\n', self.as_str()),
        }
    }
}

/// `text` of a file as the editor has it.
fn editor_text(text: String) -> String {
    if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text
    }
}

pub(crate) enum Conflict {
    Changed(Option<Stamp>),
    Deleted,
}

/// A decoded image file shown read-only in place of the source editor.
pub(crate) struct ImageState {
    pub(crate) image: Image,
    settled: bool,
}

#[derive(Default)]
pub(crate) struct Model {
    lang: LangHandle,
    subscription_id: String,
    generation: u64,
    cwd: String,
    path: String,
    pub(crate) edit: TextEdit,
    pub(crate) vim: Vim,
    // The last acknowledged text, never the contents of a dirty editor. Its line breaks are the
    // editor's.
    base: Option<(Stamp, String)>,
    /// The size of the file on disk.
    size: u64,
    /// What the file breaks its lines with.
    line_break: LineBreak,
    /// The image when the daemon classified the file as an image.
    pub(crate) image: Option<ImageState>,
    saving: Option<String>,
    refresh_after_save: bool,
    pub(crate) reloading: bool,
    pub(crate) conflict: Option<Conflict>,
    pub(crate) notice: Option<String>,
    /// A line range from a link, selected once the content arrives.
    pending_line: Option<(u64, u64)>,
    /// The lines of the link that opened the tab last, for the editor button.
    pub(crate) opened_lines: Option<(u64, u64)>,
    /// Opened from a timeline link: a file the tab cannot display opens in the preferred editor.
    from_timeline_link: bool,
    unreadable: bool,
    /// Measured source viewport, shared with the view's scroll observer.
    pub(crate) viewport: Rc<Cell<Option<FileViewport>>>,
    /// How far the source is scrolled, also while it is hidden.
    pub(crate) source_offset: Rc<Cell<f32>>,
    /// The text whose longest line was measured last, and how many cells that is.
    longest: RefCell<(String, usize)>,
    /// The text and the width whose wrapped lines were counted last, and how many rows each takes.
    wrapped: RefCell<(String, f32, Rc<[usize]>)>,
    /// A line link's scroll target waiting for the source panel to lay out.
    scroll_target: Option<ScrollTarget>,
    /// The user edited the file since the autosave was scheduled.
    pub(crate) edited: bool,
    /// When the edits are saved.
    autosave: Option<f64>,
    /// The last save failed.
    save_failed: bool,
    /// Which panel shows the file.
    pub(crate) panel: crate::file_panels::TabPanel,
}

impl Model {
    pub(crate) fn loaded(&self) -> bool {
        self.base.is_some() || self.image.is_some()
    }

    // Use the disk size so a draft that grows too large can still be trimmed.
    pub(crate) fn read_only(&self) -> bool {
        self.image.is_some() || (self.base.is_some() && self.size > MAX_EDITABLE_BYTES)
    }

    /// Whether the text cannot be edited now.
    pub(crate) fn locked(&self) -> bool {
        self.reloading || self.read_only()
    }

    /// The size of the file on disk, and the lines of the text shown.
    pub(crate) fn extent(&self) -> (u64, usize) {
        let lines = self.edit.text.bytes().filter(|byte| *byte == b'\n').count() + 1;
        (self.size, lines)
    }

    /// The line and column of `byte`, from 1. A column is a UTF-16 unit, as upstream counts.
    pub(crate) fn position(&self, byte: usize) -> (usize, usize) {
        let line = self.edit.line_of_byte(byte);
        let start = self.edit.line_range(line).start;
        let before = self.edit.text.get(start..byte);
        (
            line + 1,
            before.map_or(0, |text| text.encode_utf16().count()) + 1,
        )
    }

    /// Scrolls the line of the cursor to `place`.
    pub(crate) fn place_cursor(&mut self, place: Place) {
        let byte = self.vim.caret(&self.edit);
        self.scroll_target = Some(ScrollTarget {
            line: self.edit.line_of_byte(byte) as u64 + 1,
            byte,
            place: Some(place),
            retries: 0,
        });
    }

    /// Scrolls the line of `byte` into view.
    pub(crate) fn reveal(&mut self, byte: usize) {
        self.scroll_target = Some(ScrollTarget {
            line: self.edit.line_of_byte(byte) as u64 + 1,
            byte,
            place: None,
            retries: 0,
        });
    }

    /// How many rows each line takes in `width`.
    pub(crate) fn wrapped_rows(&self, width: f32) -> Rc<[usize]> {
        let mut wrapped = self.wrapped.borrow_mut();
        if wrapped.1 != width || wrapped.0 != self.edit.text {
            let style = crate::theme::type_scale::code();
            let rows = self.edit.text.split('\n').map(|line| {
                rune::text::measure_lines(line, style, Some(width))
                    .len()
                    .max(1)
            });
            *wrapped = (self.edit.text.clone(), width, rows.collect());
        }
        wrapped.2.clone()
    }

    /// How wide the source is without wrapping, or a little more.
    pub(crate) fn width(&self) -> f32 {
        use unicode_width::UnicodeWidthStr;

        let mut longest = self.longest.borrow_mut();
        if longest.0 != self.edit.text {
            let cells = |line: &str| {
                let tabs = line.bytes().filter(|byte| *byte == b'\t').count();
                let width = if line.is_ascii() {
                    line.len()
                } else {
                    line.width()
                };
                width + 3 * tabs
            };
            let cells = self.edit.text.lines().map(cells).max();
            *longest = (self.edit.text.clone(), cells.unwrap_or_default());
        }
        // Another font may draw some of it wider.
        let cells = longest.1 as f32 * 1.02 + 2.;
        cells * crate::view::terminal::cell_size().0 + 2. * EDITOR_PADDING
    }

    /// The part of the text that is painted in colour.
    pub(crate) fn painted(&self, path: &str) -> Range<usize> {
        let text = &self.edit.text;
        if wraps(path) {
            // How far down a line is depends on how the ones above it wrap.
            return 0..text.len();
        }
        // Before the first layout, more than fits.
        let viewport = self.viewport.get().filter(|viewport| viewport.height > 0.);
        let lines = viewport.map_or(0..200, |viewport| viewport.painted_lines());
        let mut ends = text.match_indices('\n').map(|(at, _)| at + 1);
        let start = match lines.start.checked_sub(1) {
            Some(before) => ends.nth(before).unwrap_or(text.len()),
            None => 0,
        };
        start..ends.nth(lines.len() - 1).unwrap_or(text.len())
    }

    /// How many lines the source viewport shows.
    pub(crate) fn visible_lines(&self) -> usize {
        let height = self.viewport.get().map_or(0., |viewport| viewport.height);
        (height / crate::theme::type_scale::code().line_px()) as usize
    }

    /// Whether a line link is still to scroll the source.
    pub(crate) fn scrolls_to_line(&self) -> bool {
        self.scroll_target.is_some()
    }

    pub(crate) fn dirty(&self) -> bool {
        !self.read_only()
            && self
                .base
                .as_ref()
                .is_some_and(|(_, text)| *text != self.edit.text)
    }

    /// Edits closing the tab would lose, of this editor or of a plugin's panel.
    pub(crate) fn unsaved(&self) -> bool {
        self.dirty() || self.panel.modified()
    }

    /// How the daemon addresses the file.
    pub(crate) fn target(&self) -> paseo_plugin_ui::PluginFileTarget {
        paseo_plugin_ui::PluginFileTarget {
            cwd: self.cwd.clone(),
            path: self.path.clone(),
        }
    }

    /// Whether the edits stay unsaved until the user edits or saves again.
    pub(crate) fn save_failed(&self) -> bool {
        self.save_failed && self.dirty() && !self.edited && self.autosave.is_none()
    }

    pub(crate) fn saving(&self) -> bool {
        self.saving.is_some()
    }

    pub(crate) fn can_save(&self, overwrite: bool) -> bool {
        !self.saving()
            && !self.read_only()
            && !self.reloading
            && self.line_break.file_size(&self.edit.text) <= MAX_EDITABLE_BYTES
            && match &self.conflict {
                None => !overwrite && self.dirty(),
                Some(Conflict::Changed(Some(_))) => overwrite,
                _ => false,
            }
    }

    pub(crate) fn close(&self, tx: Commands<'_>) {
        if let Some(tx) = tx.filter(|_| !self.subscription_id.is_empty()) {
            let _ = tx.send(BridgeCommand::File(FileRequest {
                subscription_id: self.subscription_id.clone(),
                generation: self.generation,
                operation: FileOperation::Close,
            }));
        }
    }

    fn send(&mut self, tx: Commands<'_>, operation: FileOperation) {
        self.generation += 1;
        self.notice = None;
        let request = FileRequest {
            subscription_id: self.subscription_id.clone(),
            generation: self.generation,
            operation,
        };
        if !tx.is_some_and(|tx| tx.send(BridgeCommand::File(request)).is_ok()) {
            self.fail(tr(self.lang.get(), "デーモンが利用できません").into());
        }
    }

    fn fail(&mut self, error: String) {
        self.save_failed = self.saving.take().is_some();
        self.reloading = false;
        self.notice = Some(error);
    }

    fn read(&mut self, tx: Commands<'_>, subscribe: bool) {
        if subscribe {
            self.subscription_id = paseo_client::new_request_id();
        }
        self.send(
            tx,
            FileOperation::Read {
                cwd: self.cwd.clone(),
                path: self.path.clone(),
                subscribe,
            },
        );
    }

    fn save(&mut self, tx: Commands<'_>, overwrite: bool) {
        if !self.can_save(overwrite) {
            return;
        }
        let stamp = match &self.conflict {
            Some(Conflict::Changed(Some(disk))) => disk,
            _ => &self.base.as_ref().unwrap().0,
        };
        self.saving = Some(self.edit.text.clone());
        (self.edited, self.autosave) = (false, None);
        self.save_failed = false;
        self.send(
            tx,
            FileOperation::Write {
                cwd: self.cwd.clone(),
                path: self.path.clone(),
                content: self.line_break.file_text(&self.edit.text),
                expected_modified_at: stamp.modified_at.clone(),
                expected_revision: stamp.revision.clone(),
            },
        );
    }

    fn changed(&mut self, version: FileVersion) {
        self.conflict = Some(match version {
            FileVersion::Missing { .. } => Conflict::Deleted,
            FileVersion::Ready {
                modified_at,
                revision,
                size,
                kind,
                ..
            } if size <= MAX_EDITABLE_BYTES
                && matches!(kind, None | Some(FileVersionKind::Text)) =>
            {
                Conflict::Changed(Some(Stamp {
                    modified_at,
                    revision,
                }))
            }
            _ => Conflict::Changed(None),
        });
    }

    fn select_line(&mut self, start: u64, end: u64) {
        if self.loaded() {
            self.apply_line(start, end);
        } else {
            self.pending_line = Some((start, end));
        }
    }

    /// Selects `start..=end` lines (1-based), clamping to the document as upstream's editor does.
    fn apply_line(&mut self, start: u64, end: u64) {
        let lines = self.edit.text.bytes().filter(|byte| *byte == b'\n').count() + 1;
        let first = (start.max(1) as usize - 1).min(lines - 1);
        let last = (end.max(start) as usize - 1).min(lines - 1);
        let from = self.edit.line_range(first).start;
        let to = self.edit.line_range(last).end;
        let head = if last > first { to } else { from };
        self.edit.set_selection(from, head);
        self.scroll_target = Some(ScrollTarget {
            line: first as u64 + 1,
            byte: from,
            place: None,
            retries: 0,
        });
    }

    fn load(&mut self, stamp: Stamp, content: String) {
        let size = content.len() as u64;
        let line_break = LineBreak::of(&content);
        let text = editor_text(content);
        if !self.reloading && self.dirty() && self.edit.text != text {
            // A read may have begun while clean, or on reconnect with unsaved edits.
            self.conflict = self
                .base
                .as_ref()
                .is_some_and(|(old, _)| *old != stamp)
                .then_some(Conflict::Changed(
                    (size <= MAX_EDITABLE_BYTES).then_some(stamp),
                ));
            self.edited = true;
            return;
        }
        if self.edit.text != text {
            let focused = self.edit.focused;
            self.edit = TextEdit::new(text.clone());
            self.edit.set_selection(0, 0);
            self.edit.focused = focused;
        }
        self.base = Some((stamp, text));
        (self.size, self.line_break) = (size, line_break);
        self.conflict = None;
        self.reloading = false;
        if let Some((start, end)) = self.pending_line.take() {
            self.apply_line(start, end);
        }
    }

    pub(crate) fn reply(&mut self, result: Result<FileReply, String>, cache: Option<&ImageCache>) {
        self.notice = None;
        match result {
            Ok(FileReply::Content(file)) => {
                self.unreadable = false;
                self.panel.kind = Some(FileKind::Text);
                self.image = None;
                self.load(
                    Stamp {
                        modified_at: file.modified_at,
                        revision: file.revision,
                    },
                    file.content.expect("bridge validated complete UTF-8 text"),
                );
            }
            Ok(FileReply::Image(file)) => {
                self.unreadable = false;
                self.panel.kind = Some(FileKind::Image);
                if self.dirty() && !self.reloading {
                    self.conflict = Some(Conflict::Changed(None));
                    self.reloading = false;
                    return;
                }
                self.base = None;
                self.edit = TextEdit::default();
                self.conflict = None;
                self.pending_line = None;
                self.scroll_target = None;
                self.reloading = false;
                self.saving = None;
                self.refresh_after_save = false;
                match cache {
                    Some(cache) => {
                        self.image = Some(ImageState {
                            image: decode_image(cache, file.bytes, &file.mime_type),
                            settled: false,
                        });
                    }
                    None => {
                        self.image = None;
                        self.notice = Some("画像を読み込めません".into());
                    }
                }
            }
            Ok(FileReply::ReadOnly(message)) => {
                self.unreadable = true;
                let binary = message == tr(self.lang.get(), BINARY);
                self.panel.kind = Some(unread_kind(&self.path, binary));
                if self.dirty() && !self.reloading {
                    self.conflict = Some(Conflict::Changed(None));
                } else {
                    self.base = None;
                    self.image = None;
                    self.edit = TextEdit::default();
                    self.conflict = None;
                }
                self.reloading = false;
                self.notice = Some(message.into());
            }
            Ok(FileReply::Written(FileWriteResult::Written {
                modified_at,
                revision,
                size,
            })) => {
                if let Some(sent) = self.saving.take() {
                    self.size = size;
                    // Edits made between pressing Save and the acknowledgement stay dirty.
                    self.base = Some((
                        Stamp {
                            modified_at,
                            revision,
                        },
                        sent,
                    ));
                    self.conflict = None;
                    self.edited = self.dirty();
                }
            }
            Ok(FileReply::Written(FileWriteResult::Conflict { version })) => {
                self.saving = None;
                self.changed(version);
            }
            Ok(FileReply::Written(FileWriteResult::Error { error })) | Err(error) => {
                self.fail(error)
            }
        }
    }
}

pub(crate) struct Discard {
    workspace: String,
    pub(crate) path: String,
    pub(crate) explorer_was_open: bool,
    was_active: bool,
}

impl Discard {
    pub(crate) fn is(&self, workspace: &str, path: &str) -> bool {
        self.workspace == workspace && self.path == path
    }
}

impl State {
    pub(crate) fn request_file_discard(&mut self, path: &str) {
        if self.file_discard.is_some() {
            return;
        }
        self.file_discard = Some(Discard {
            workspace: self.selected_workspace.clone(),
            path: path.to_owned(),
            explorer_was_open: self.explorer_open,
            was_active: matches!(&self.active_tab, ActiveTab::Other(WorkspaceTab::File { path: active }) if active == path),
        });
        // Mount the explorer's dialog layer even when its tree is hidden.
        self.explorer_open = true;
    }

    pub(crate) fn resolve_file_discard(&mut self, discard: bool) {
        let Some(pending) = self.file_discard.take() else {
            return;
        };
        self.explorer_open = pending.explorer_was_open;
        if pending.workspace != self.selected_workspace {
            return;
        }
        let tab = WorkspaceTab::File { path: pending.path };
        if discard {
            super::finish_workspace_tab_close(self, &tab);
            self.finish_explorer_sheet_discard(&tab);
        } else if pending.was_active {
            super::select_workspace_tab(self, &tab);
        }
    }

    pub(crate) fn open_file_tab(&mut self, path: &str) {
        self.open_file_tab_inner(path, None, false);
    }

    pub(crate) fn opens_beside(&self, source: OpenSource) -> bool {
        self.settings.open_in_side_pane.contains(&source)
    }

    /// Opens a file where the user wants the ones picked from `source`. It takes the place of an
    /// unmodified file that shows there (upstream `openPreferredWorkspacePreview`).
    pub(crate) fn open_file_tab_at(&mut self, path: &str, source: OpenSource) {
        let tab = WorkspaceTabSlot::Other(WorkspaceTab::File { path: path.into() });
        let open = self
            .selected_workspace_layout()
            .is_some_and(|layout| layout.panes().any(|(pane, _)| pane.slots.contains(&tab)));
        self.focus_file_pane(path, source);
        let preview = self
            .selected_workspace_layout()
            .and_then(|layout| layout.focused().selected.clone())
            .filter(|_| !open && self.narrow_window.get() != Some(true))
            .and_then(|slot| match slot {
                WorkspaceTabSlot::Other(WorkspaceTab::File { path }) => Some(path),
                _ => None,
            })
            .filter(|shown| {
                self.file_tab(shown)
                    .is_none_or(|file| !file.unsaved() && !file.saving())
            });
        self.open_file_tab(path);
        if let Some(shown) = preview {
            self.replace_tab(&WorkspaceTab::File { path: shown }, &tab);
        }
    }

    /// Gives a tab of the focused pane the place of another one, which closes.
    fn replace_tab(&mut self, old: &WorkspaceTab, new: &WorkspaceTabSlot) {
        let old_slot = WorkspaceTabSlot::Other(old.clone());
        let Some(layout) = self.workspace_tabs.get_mut(&self.selected_workspace) else {
            return;
        };
        let tabs = &mut layout.focused_mut().slots;
        tabs.retain(|tab| tab != new);
        let Some(at) = tabs.iter().position(|tab| *tab == old_slot) else {
            tabs.push(new.clone());
            return;
        };
        tabs.insert(at, new.clone());
        for (workspace, tab, parent) in &mut self.tab_parents {
            if *workspace == self.selected_workspace {
                for slot in [tab, parent] {
                    if *slot == old_slot {
                        slot.clone_from(new);
                    }
                }
            }
        }
        super::remove_workspace_tab(self, old);
    }

    fn focus_file_pane(&mut self, path: &str, source: OpenSource) {
        if self.opens_beside(source) {
            let tab = WorkspaceTab::File { path: path.into() };
            self.focus_side_pane_for(&WorkspaceTabSlot::Other(tab));
        }
    }

    /// Opens a file referenced by a timeline reply link, handing what the tab cannot show to
    /// the preferred external editor.
    pub(crate) fn open_file_tab_from_link(&mut self, path: &str, line: Option<(u64, u64)>) {
        self.open_linked_file(path, line, false);
    }

    /// [`Self::open_file_tab_from_link`], or the same in the side panel whatever the settings
    /// say, taking the tab there when it is open elsewhere.
    pub(crate) fn open_linked_file(&mut self, path: &str, line: Option<(u64, u64)>, beside: bool) {
        // The link may be in a chat on a plugin's page.
        self.page = Page::Workspace;
        let (workspace, parent) = (self.selected_workspace.clone(), self.active_slot());
        if beside {
            let tab = WorkspaceTab::File { path: path.into() };
            self.move_to_side_pane(&WorkspaceTabSlot::Other(tab));
        } else {
            self.focus_file_pane(path, OpenSource::ChatFiles);
        }
        self.open_file_tab_inner(path, line, true);
        self.remember_parent_tab(&workspace, parent);
    }

    fn open_file_tab_inner(&mut self, path: &str, line: Option<(u64, u64)>, timeline_link: bool) {
        let was_active = matches!(
            &self.active_tab,
            ActiveTab::Other(WorkspaceTab::File { path: active }) if active == path
        );
        open_workspace_tab(self, WorkspaceTab::File { path: path.into() });
        self.ensure_file_tabs();
        // The external editor opens files on this machine; a remote host's path must stay in the tab.
        let local = self.row_actions.local && !self.plugin_opens_file(path);
        let mut external = false;
        let previewed = matches!(self.file_preview(path), Some((_, true)));
        if let Some(file) = self
            .files
            .get_mut(&(self.selected_workspace.clone(), path.into()))
        {
            file.from_timeline_link = timeline_link;
            file.opened_lines = line;
            file.panel.opened(line.is_some());
            if !was_active || (line.is_some() && previewed) {
                // Rune discards the scroll state of what is hidden, so the last measurement is
                // stale.
                file.viewport.set(None);
            }
            if let Some((start, end)) = line {
                file.select_line(start, end);
            } else {
                file.scroll_target = None;
            }
            if timeline_link && !file.loaded() && file.unreadable && file.notice.is_some() {
                file.from_timeline_link = false;
                external = local;
            }
        }
        if external {
            crate::sidebar_actions::open_file_external(self, path.to_owned(), None);
        }
    }

    pub(crate) fn rename_file_tabs(&mut self, workspace: &str, old: &str, new: &str) {
        let Some(layout) = self.workspace_tabs.get_mut(workspace) else {
            return;
        };
        let moves: BTreeMap<_, _> = self
            .files
            .keys()
            .filter(|(id, path)| id == workspace && crate::explorer::under(path, old))
            .map(|(_, path)| (path.clone(), format!("{new}{}", &path[old.len()..])))
            // A deleted destination may still have its own unsaved buffer.
            .filter(|(_, to)| !self.files.contains_key(&(workspace.into(), to.clone())))
            .collect();
        if moves.is_empty() {
            return;
        }
        let retarget = |tab: &mut WorkspaceTab| {
            if let WorkspaceTab::File { path } = tab
                && let Some(to) = moves.get(path)
            {
                path.clone_from(to);
            }
        };
        layout.update_panes(|pane| {
            for slot in pane
                .slots
                .iter_mut()
                .chain(&mut pane.selected)
                .chain(&mut pane.history)
            {
                if let WorkspaceTabSlot::Other(tab) = slot {
                    retarget(tab);
                }
            }
        });
        self.layout.dirty = true;
        for (_, tab, parent) in self
            .tab_parents
            .iter_mut()
            .filter(|(ws, ..)| ws == workspace)
        {
            for slot in [tab, parent] {
                if let WorkspaceTabSlot::Other(tab) = slot {
                    retarget(tab);
                }
            }
        }
        if workspace == self.selected_workspace
            && let ActiveTab::Other(tab) = &mut self.active_tab
        {
            retarget(tab);
        }
        for (from, to) in moves {
            let mut file = self.files.remove(&(workspace.into(), from)).unwrap();
            file.path.clone_from(&to);
            if !file.subscription_id.is_empty() {
                let tx = self.bridge_commands.as_ref();
                file.close(tx);
                file.saving = None;
                file.refresh_after_save = false;
                file.reloading = false;
                file.read(tx, true);
            }
            self.files.insert((workspace.into(), to), file);
        }
    }

    pub(super) fn ensure_file_tabs(&mut self) {
        let live = self.live_mode && self.is_connected() && self.file_events.is_some();
        for workspace in &self.workspaces {
            let Some(tabs) = self.workspace_tabs.get(&workspace.id) else {
                continue;
            };
            for slot in tabs.panes().flat_map(|(pane, _)| &pane.slots) {
                let WorkspaceTabSlot::Other(WorkspaceTab::File { path }) = slot else {
                    continue;
                };
                self.files
                    .entry((workspace.id.clone(), path.clone()))
                    .or_insert_with(|| {
                        let (cwd, read_path) =
                            resolve_file_preview_read_target(path, &workspace.path)
                                .unwrap_or_else(|| (workspace.path.clone(), path.clone()));
                        let mut model = Model {
                            lang: self.bridge_lang.clone(),
                            cwd,
                            path: read_path,
                            ..Default::default()
                        };
                        if live {
                            model.read(self.bridge_commands.as_ref(), true);
                        }
                        model
                    });
            }
        }
        if self.live_mode
            && self.is_connected()
            && self.file_events.is_none()
            && !self.files.is_empty()
        {
            self.watch_files();
        }
    }

    pub(crate) fn file_tab(&self, path: &str) -> Option<&Model> {
        self.files
            .get(&(self.selected_workspace.clone(), path.into()))
    }

    /// Sends a line link's pending scroll to the visible source viewport, using the editor's
    /// laid-out line rect so soft-wrapped lines land where they are drawn.
    pub(crate) fn poll_file_scroll(&mut self, tx: &mut Tx) -> bool {
        if self.page != Page::Workspace || self.remote_agent.is_some() {
            return false;
        }
        let ActiveTab::Other(WorkspaceTab::File { path }) = &self.active_tab else {
            return false;
        };
        let workspace = self.selected_workspace.clone();
        let path = path.clone();
        let key = (workspace.clone(), path.clone());
        let Some(file) = self.files.get(&key) else {
            return false;
        };
        let Some(target) = file.scroll_target else {
            return false;
        };
        let byte = target.byte.min(file.edit.text.len());
        let viewport = file.viewport.clone();
        let viewport_key = source_viewport_key(&workspace, &path);
        let editor_key = self.file_editor_key();
        // Lines that wrap do not scroll sideways.
        let sideways = editor_key.strip_suffix("/input").unwrap_or_default();
        let sideways = (!wraps(&path)).then(|| sideways.to_owned());
        let pane = Rc::new(Cell::new(None));
        if let Some(key) = sideways.clone() {
            let pane = pane.clone();
            tx.read_layout(key, move |_: &mut State, rect, tx| {
                pane.set(rect);
                tx.live_only();
            });
        }
        tx.text_line(editor_key, byte, move |state: &mut State, line, tx| {
            let Some(file) = state.files.get_mut(&key) else {
                return;
            };
            if file.scroll_target != Some(target) {
                return;
            }
            let measured = viewport.get().filter(|viewport| viewport.height > 0.0);
            let (Some(line), Some(viewport)) = (line, measured) else {
                let pending = file.scroll_target.as_mut().unwrap();
                pending.retries += 1;
                if pending.retries >= SCROLL_LAYOUT_RETRIES {
                    file.scroll_target = None;
                } else {
                    tx.request_poll();
                    tx.live_only();
                }
                return;
            };
            file.scroll_target = None;
            let [x, y, ..] = line.rect;
            // Where what is revealed starts and ends in its row.
            let (start, end) = file.edit.range();
            let (from, to) = if start == byte {
                (byte, end)
            } else {
                (byte, byte)
            };
            let row = file.edit.text.get(line.start..).unwrap_or_default();
            let row = row.lines().next().unwrap_or_default();
            let place = |at: usize| {
                let before = row.get(..at - line.start).unwrap_or(row);
                if before.is_empty() {
                    return x;
                }
                x + rune::text::measure(before, &[], crate::theme::type_scale::code(), None).0
            };
            let (left, mut right) = (place(from), place(to));
            if let (Some(key), Some([pane_left, _, width, _])) = (sideways, pane.get()) {
                let by = sideways_into_view(pane_left, width, left, right);
                if by != 0. {
                    tx.scroll_to_x(key, (pane_left + EDITOR_PADDING - x + by).max(0.));
                    right -= by;
                }
            }
            let offset = match target.place {
                Some(place) => Some(placed_offset(viewport, line.rect, place)),
                None if state.file_find.open_for(&key) => {
                    // Clear of the widget, which goes to the other side where it cannot be.
                    let find = &mut state.file_find;
                    let covered = find.clearance();
                    let inset = crate::file_find::INSET;
                    let beside = viewport.right - inset - crate::view::pane_find::WIDTH;
                    let above = y - viewport.top + viewport.offset;
                    find.bottom = above < covered && right > beside;
                    let mut clear = viewport;
                    clear.height -= covered;
                    if !find.bottom && right > beside {
                        clear.top += covered;
                    }
                    scroll_offset_for_line(clear, line.rect)
                }
                None => scroll_offset_for_line(viewport, line.rect),
            };
            if let Some(offset) = offset {
                tx.scroll_to_y(viewport_key, offset);
            }
        });
        true
    }

    /// Does what a Vim command left to do in the file `key`. Returns whether it took the key.
    pub(crate) fn finish_vim(
        &mut self,
        key: &(String, String),
        outcome: Outcome,
        tx: &mut Tx,
    ) -> bool {
        let Some(file) = self.files.get_mut(key) else {
            return outcome.consumed;
        };
        if let Some(place) = outcome.place {
            file.place_cursor(place);
        }
        if outcome.edited {
            file.edited = true;
            self.publish_unsaved();
        }
        if let Some(text) = outcome.copy {
            tx.copy(text);
        }
        if outcome.save {
            self.save_file(false);
        }
        if let Some(ask) = outcome.ask {
            self.ask_for_vim(key.clone(), ask, tx);
        }
        outcome.consumed
    }

    /// The editor changed the text of the file `key`.
    pub(crate) fn file_typed(&mut self, key: &(String, String), tx: &mut Tx) {
        let vim = self.settings.vim_keybindings;
        if let Some(file) = self.files.get_mut(key) {
            if vim {
                let (locked, lines) = (file.locked(), file.visible_lines());
                let taken = file.vim.typed(&mut self.vim, &mut file.edit, locked, lines);
                if let Some(outcome) = taken {
                    self.finish_vim(key, outcome, tx);
                    return;
                }
            }
            file.edited = true;
        }
        self.publish_unsaved();
    }

    fn answer_vim(&mut self, key: &(String, String), answer: Answer, tx: &mut Tx) {
        let Some(file) = self.files.get_mut(key) else {
            return;
        };
        let (locked, lines) = (file.locked(), file.visible_lines());
        let outcome = file
            .vim
            .answer(&mut self.vim, &mut file.edit, answer, locked, lines);
        self.finish_vim(key, outcome, tx);
    }

    fn ask_for_vim(&mut self, key: (String, String), ask: Ask, tx: &mut Tx) {
        let Some(file) = self.files.get(&key) else {
            return;
        };
        let editor = self.file_editor_key();
        let caret = file.vim.caret(&file.edit);
        let viewport = file.viewport.get().unwrap_or_default();
        let height = crate::theme::type_scale::code().line_px();
        match ask {
            Ask::Clipboard => tx.read_clipboard(move |s: &mut State, content, tx| {
                let text = editor_text(content.text().to_owned());
                s.answer_vim(&key, Answer::Text(text), tx);
            }),
            Ask::Edge(end) => tx.text_line(editor, caret, move |s: &mut State, line, tx| {
                let (Some(line), Some(file)) = (line, s.files.get(&key)) else {
                    return;
                };
                let text = &file.edit.text;
                let row = &text[line.start..line.next.unwrap_or(text.len())];
                let last = row.trim_end_matches('\n').char_indices().next_back();
                let last = last.filter(|_| end).map_or(0, |(offset, _)| offset);
                s.answer_vim(&key, Answer::Place(line.start + last), tx);
            }),
            Ask::Rows(by) => move_by_rows(key, editor, caret, None, by, tx),
            Ask::Row(place, from) => {
                let inside = height * (from as f32 + 0.5);
                let bottom = viewport.top + viewport.height - inside;
                let y = match place {
                    Place::Bottom => bottom,
                    Place::Top | Place::Center => viewport.top + inside,
                };
                let first = Rc::new(Cell::new(None));
                let found = first.clone();
                let asked = key.clone();
                tx.text_offset_at(editor.clone(), 0., y, move |s: &mut State, at, tx| {
                    if place == Place::Center {
                        found.set(at);
                    } else if let Some(at) = at {
                        s.answer_vim(&asked, Answer::Place(at), tx);
                    }
                });
                if place == Place::Center {
                    tx.text_offset_at(editor, 0., bottom, move |s: &mut State, last, tx| {
                        let middle = s.files.get(&key).and_then(|file| {
                            let line = |at| file.edit.line_of_byte(at);
                            let middle = (line(first.get()?) + line(last?)) / 2;
                            Some(file.edit.line_range(middle).start)
                        });
                        if let Some(middle) = middle {
                            s.answer_vim(&key, Answer::Place(middle), tx);
                        }
                    });
                }
            }
            Ask::Scroll(by) => {
                let end = Rc::new(Cell::new(0.));
                let bottom = end.clone();
                let len = file.edit.text.len();
                tx.text_line(editor.clone(), len, move |_: &mut State, line, _| {
                    let line = line.map_or([0.; 4], |line| line.rect);
                    bottom.set(line[1] + line[3] - viewport.top + viewport.offset);
                });
                let scrolled = source_viewport_key(&key.0, &key.1);
                let scrolled_editor = editor.clone();
                tx.text_line(editor, caret, move |_: &mut State, line, tx| {
                    let Some(line) = line else {
                        return;
                    };
                    let most = (end.get() + EDITOR_PADDING - viewport.height).max(0.);
                    let offset = (viewport.offset + by as f32 * height).clamp(0., most);
                    let from = line.rect[1] - viewport.top + viewport.offset;
                    tx.scroll_to_y(scrolled, offset);
                    let rows = rows_into_view(offset, viewport.height, from, height);
                    if rows != 0 {
                        move_by_rows(key, scrolled_editor, caret, None, rows, tx);
                        tx.request_poll();
                    }
                });
            }
        }
    }

    /// The editor key of the workspace's focused pane, matching the view's keying.
    pub(crate) fn file_editor_key(&self) -> String {
        let pane_id = self.selected_workspace_layout().and_then(|layout| {
            (matches!(layout.root, super::SplitNode::Group { .. })
                && !(self.explorer_open && self.explorer_sheet().is_some()))
            .then_some(layout.focused_pane_id)
        });
        // The input field is keyed `input` inside the code beside the line numbers.
        crate::view::pane_key(pane_id, "file-editor/file-code/input")
    }

    pub(super) fn poll_files(&mut self) -> bool {
        use crate::bridge::FileBridgeEvent;
        if !self.is_connected() || self.files.is_empty() {
            if self.file_events.take().is_some() {
                self.file_connection_changed(false);
                return true;
            }
            return false;
        }
        if self.file_events.is_none() {
            self.watch_files();
            return self.file_events.is_some();
        }
        let mut changed = false;
        while let Some(event) = self.file_events.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match event {
                FileBridgeEvent::Reply {
                    subscription_id,
                    generation,
                    result,
                } => self.apply_file(&subscription_id, generation, result),
                FileBridgeEvent::Update(update) => self.file_update(*update),
            }
            changed = true;
        }
        changed
    }

    fn watch_files(&mut self) {
        use crate::bridge::ProjectReply;
        let (reply, rx) = ProjectReply::channel();
        if self
            .bridge_commands
            .as_ref()
            .is_some_and(|tx| tx.send(BridgeCommand::WatchFiles(reply)).is_ok())
        {
            self.file_events = Some(rx);
            self.file_connection_changed(true);
        }
    }

    fn file_connection_changed(&mut self, connected: bool) {
        for file in self.files.values_mut() {
            file.saving = None;
            file.refresh_after_save = false;
            file.reloading = false;
            if connected {
                file.read(self.bridge_commands.as_ref(), true);
            } else {
                file.subscription_id.clear();
                file.fail(tr(self.settings.lang(), "ホストオフライン").into());
            }
        }
    }

    pub(crate) fn apply_file(
        &mut self,
        id: &str,
        generation: u64,
        result: Result<FileReply, String>,
    ) {
        let read_only = matches!(&result, Ok(FileReply::ReadOnly(_)));
        // The external editor opens files on this machine; a remote host's path must stay in the tab.
        let local = self.row_actions.local;
        let cache = self.compose.image_cache.clone();
        let mut external = None;
        if let Some(((workspace, _), file)) = self
            .files
            .iter_mut()
            .find(|(_, f)| f.subscription_id == id && f.generation == generation)
        {
            let workspace = workspace.clone();
            file.generation += 1;
            file.reply(result, Some(&cache));
            if std::mem::take(&mut file.refresh_after_save) {
                file.read(self.bridge_commands.as_ref(), false);
            }
            let link_open = std::mem::take(&mut file.from_timeline_link);
            if read_only && link_open && workspace == self.selected_workspace && local {
                external = Some(file.path.clone());
            }
        }
        if let Some(path) = external.filter(|path| !self.plugin_opens_file(path)) {
            crate::sidebar_actions::open_file_external(self, path, None);
        }
        self.publish_unsaved();
    }

    pub(crate) fn file_update(&mut self, update: FsFileUpdatePayload) {
        let Some(file) = self
            .files
            .values_mut()
            .find(|f| f.subscription_id == update.subscription_id)
        else {
            return;
        };
        if matches!(&update.version, FileVersion::Ready { modified_at, revision, .. }
            if file.base.as_ref().is_some_and(|(stamp, _)| stamp.modified_at == *modified_at && stamp.revision == *revision))
            && file.conflict.is_none()
        {
            return;
        }
        if file.saving() {
            // A notification can race the write response. Check the current
            // disk contents once the write has settled.
            file.refresh_after_save = true;
        } else if file.dirty() && !file.reloading
            || matches!(update.version, FileVersion::Missing { .. })
        {
            file.generation += 1;
            file.reloading = false;
            file.changed(update.version);
        } else {
            file.read(self.bridge_commands.as_ref(), false);
        }
    }

    /// The file whose tab is shown, with the lines it was opened at.
    pub(crate) fn shown_file(&self) -> Option<(&str, Option<(u64, u64)>)> {
        let ActiveTab::Other(WorkspaceTab::File { path }) = &self.active_tab else {
            return None;
        };
        let lines = self
            .files
            .get(&(self.selected_workspace.clone(), path.clone()))
            .and_then(|file| file.opened_lines);
        Some((path, lines))
    }

    fn active_file(&mut self) -> Option<(&mut Model, Commands<'_>)> {
        let ActiveTab::Other(WorkspaceTab::File { path }) = &self.active_tab else {
            return None;
        };
        if !self.is_connected() {
            return None;
        }
        let file = self
            .files
            .get_mut(&(self.selected_workspace.clone(), path.clone()))?;
        Some((file, self.bridge_commands.as_ref()))
    }

    pub(crate) fn save_file(&mut self, overwrite: bool) {
        if let Some((file, tx)) = self.active_file() {
            file.save(tx, overwrite);
        }
    }

    /// Saves edits once the user paused, on screen or not. Nothing is written while a dialog asks
    /// whether to discard them.
    pub(crate) fn poll_autosave(&mut self, seconds: f64, tx: &mut Tx) -> bool {
        if !self.is_connected() {
            return false;
        }
        let asking = self.quit_confirmation.is_some() || self.tab_actions.asks_to_close();
        let commands = self.bridge_commands.as_ref();
        let mut saved = false;
        for ((workspace, path), file) in &mut self.files {
            if std::mem::take(&mut file.edited) {
                file.autosave = Some(seconds + AUTOSAVE_DELAY);
            }
            let Some(due) = file.autosave else {
                continue;
            };
            if !file.can_save(false) {
                // Edits made during a save wait for it.
                if !file.saving() {
                    file.autosave = None;
                }
            } else if seconds < due {
                tx.wake_at(due);
            } else if !asking
                && self
                    .file_discard
                    .as_ref()
                    .is_none_or(|tab| !tab.is(workspace, path))
            {
                file.save(commands, false);
                saved = true;
            }
        }
        saved
    }

    pub(crate) fn reload_file(&mut self) {
        if let Some((file, tx)) = self.active_file().filter(|(f, _)| !f.saving()) {
            file.reloading = true;
            file.read(tx, false);
        }
    }

    /// Marks file images whose decode finished; a failed decode becomes the tab's notice.
    pub(crate) fn poll_file_images(&mut self) -> bool {
        let lang = self.settings.lang();
        let mut changed = false;
        for file in self.files.values_mut() {
            let Some(state) = &mut file.image else {
                continue;
            };
            if state.settled || !state.image.is_ready() {
                continue;
            }
            state.settled = true;
            if state.image.error().is_some() {
                file.notice = Some(tr(lang, "画像を読み込めません").into());
            }
            changed = true;
        }
        changed
    }
}

/// Decodes daemon image bytes off the UI thread, fitting rasters to a timeline-size preview and
/// rasterizing SVGs at the same scale.
fn decode_image(cache: &ImageCache, bytes: Vec<u8>, mime_type: &str) -> Image {
    if mime_type.eq_ignore_ascii_case("image/svg+xml") {
        cache.svg(bytes, 960.0, 2.0)
    } else {
        let limits = ImageLimits::new().with_max_source_side(32_768);
        cache.load_scaled_with_limits(bytes, 960.0, 2.0, limits)
    }
}

/// Scroll offset revealing a laid-out line rect, or `None` when it is already fully visible.
/// `line_rect` is in window points after the current scroll, as `Tx::text_line` reports it.
fn scroll_offset_for_line(viewport: FileViewport, line_rect: [f32; 4]) -> Option<f32> {
    if line_rect[1] >= viewport.top - 0.5
        && line_rect[1] + line_rect[3] <= viewport.top + viewport.height + 0.5
    {
        return None;
    }
    let line_height = if line_rect[3] > 0.0 {
        line_rect[3]
    } else {
        crate::theme::type_scale::code().line_px()
    };
    let content_y = line_rect[1] - viewport.top + viewport.offset;
    Some((content_y - SCROLL_MARGIN_LINES * line_height).max(0.0))
}

/// How far to scroll the pane sideways to show what is between `left` and `right`, or at least
/// where it starts.
fn sideways_into_view(pane: f32, width: f32, left: f32, right: f32) -> f32 {
    let (first, last) = (pane + EDITOR_PADDING, pane + width - EDITOR_PADDING);
    if left < first {
        left - first
    } else {
        (right - last).max(0.).min(left - first)
    }
}

/// How many rows down from the one at `from` is the first in the viewport scrolled to `offset`.
fn rows_into_view(offset: f32, viewport: f32, from: f32, height: f32) -> isize {
    // Less than what shows of a line.
    const SLACK: f32 = 0.5;
    let above = offset - from;
    let below = from + height - offset - viewport;
    if above > SLACK {
        ((above - SLACK) / height).ceil() as isize
    } else if below > SLACK {
        -(((below - SLACK) / height).ceil() as isize)
    } else {
        0
    }
}

/// Finds the place `by` rows below `at`, as the lines wrap, for the Vim command that asked.
/// `cells` is how wide the text before the cursor in its row is.
fn move_by_rows(
    key: (String, String),
    editor: String,
    at: usize,
    cells: Option<usize>,
    by: isize,
    tx: &mut Tx,
) {
    use unicode_width::UnicodeWidthChar;

    tx.text_line(editor.clone(), at, move |s: &mut State, line, tx| {
        let (Some(line), Some(file)) = (line, s.files.get(&key)) else {
            return;
        };
        let text = &file.edit.text;
        let cell = |c: char| c.width().unwrap_or(1);
        let before = text.get(line.start..at).unwrap_or_default();
        let cells = cells.unwrap_or_else(|| before.chars().map(cell).sum());
        let next = if by > 0 { line.next } else { line.prev };
        if let Some(next) = next.filter(|_| by != 0) {
            move_by_rows(key, editor, next, Some(cells), by - by.signum(), tx);
            tx.request_poll();
            tx.live_only();
            return;
        }
        // The row itself, or the last there is.
        let row = &text[line.start..line.next.unwrap_or(text.len())];
        let mut passed = 0;
        let mut place = line.start;
        for (offset, c) in row.char_indices().take_while(|(_, c)| *c != '\n') {
            place = line.start + offset;
            passed += cell(c);
            if passed > cells {
                break;
            }
        }
        s.answer_vim(&key, Answer::Place(place), tx);
    });
}

/// Scroll offset that puts a laid-out line rect at `place`.
fn placed_offset(viewport: FileViewport, line_rect: [f32; 4], place: Place) -> f32 {
    let above = match place {
        Place::Top => 0.,
        Place::Center => (viewport.height - line_rect[3]) / 2.,
        Place::Bottom => viewport.height - line_rect[3],
    };
    (line_rect[1] - viewport.top + viewport.offset - above).max(0.)
}

pub(crate) fn open_dirty_file(s: &mut State, path: &str) {
    s.open_file_tab(path);
    let file = s
        .files
        .get_mut(&(s.selected_workspace.clone(), path.into()))
        .unwrap();
    file.base = Some((
        Stamp {
            modified_at: "initial".into(),
            revision: None,
        },
        String::new(),
    ));
    file.edit = TextEdit::new("edited");
    s.publish_unsaved();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::{close_workspace_tab, select_workspace};
    use std::sync::mpsc::{Receiver, channel};

    const PATH: &str = "src/main.rs";

    #[track_caller]
    fn request(rx: &Receiver<BridgeCommand>) -> FileRequest {
        rx.try_iter()
            .find_map(|cmd| match cmd {
                BridgeCommand::File(request) => Some(request),
                _ => None,
            })
            .expect("file command")
    }

    fn fixture() -> (State, Receiver<BridgeCommand>, FileRequest) {
        let (tx, rx) = channel();
        let mut state = State {
            live_mode: true,
            bridge_commands: Some(tx),
            ..Default::default()
        };
        state.explorer_press_row(PATH);
        let req = request(&rx);
        assert!(matches!(
            req.operation,
            FileOperation::Read {
                subscribe: true,
                ..
            }
        ));
        content(&mut state, &req, "initial");
        (state, rx, req)
    }

    fn content(state: &mut State, req: &FileRequest, value: &str) {
        let file = paseo_protocol::FileExplorerFile {
            path: PATH.into(),
            kind: "text".into(),
            encoding: "utf-8".into(),
            content: Some(value.into()),
            size: value.len() as u64,
            modified_at: value.into(),
            revision: Some(format!("r-{value}")),
            mime_type: None,
        };
        state.apply_file(
            &req.subscription_id,
            req.generation,
            Ok(FileReply::Content(file)),
        );
    }

    fn version(value: &str) -> FileVersion {
        FileVersion::Ready {
            cwd: "/work".into(),
            path: PATH.into(),
            size: value.len() as u64,
            kind: Some(FileVersionKind::Text),
            mime_type: None,
            modified_at: value.into(),
            revision: Some(format!("r-{value}")),
        }
    }

    fn update(state: &mut State, req: &FileRequest, value: &str) {
        state.file_update(FsFileUpdatePayload {
            subscription_id: req.subscription_id.clone(),
            version: version(value),
        });
    }

    fn edit(state: &mut State, value: &str) {
        state.active_file().unwrap().0.edit = TextEdit::new(value);
    }

    #[test]
    fn rename_retargets_dirty_file_and_replaces_subscription() {
        let (mut s, rx, old) = fixture();
        let workspace = s.selected_workspace.clone();
        let renamed = "src/lib.rs";
        edit(&mut s, "draft");
        s.rename_file_tabs(&workspace, PATH, renamed);
        let tab = WorkspaceTab::File {
            path: renamed.into(),
        };
        assert_eq!(s.active_tab, ActiveTab::Other(tab.clone()));
        let pane = s.workspace_tabs[&workspace].focused();
        let slot = WorkspaceTabSlot::Other(tab);
        assert!(pane.slots.contains(&slot));
        assert_eq!(pane.selected.as_ref(), Some(&slot));
        assert!(s.file_tab(PATH).is_none());
        let close = request(&rx);
        assert_eq!(close.subscription_id, old.subscription_id);
        assert!(matches!(close.operation, FileOperation::Close));
        let new = request(&rx);
        assert_ne!(new.subscription_id, old.subscription_id);
        assert!(matches!(&new.operation,
            FileOperation::Read { path, subscribe: true, .. } if path == renamed));
        content(&mut s, &new, "initial");
        update(&mut s, &old, "stale");
        assert!(s.file_tab(renamed).unwrap().dirty());
        s.save_file(false);
        assert!(matches!(request(&rx).operation,
            FileOperation::Write { path, content, .. } if path == renamed && content == "draft"));
    }

    #[test]
    fn edits_are_saved_after_a_pause_unless_a_dialog_asks_to_discard_them() {
        let (s, rx, _) = fixture();
        let mut rt = rune::Runtime::new(s, crate::view, (900., 600.), rune::Env::new(true, 1.));
        let typed = |rt: &mut rune::Runtime<State>, value: &str| {
            edit(&mut rt.state, value);
            let key = (rt.state.selected_workspace.clone(), PATH.to_owned());
            rt.state.files.get_mut(&key).unwrap().edited = true;
        };
        let poll = |rt: &mut rune::Runtime<State>, seconds| {
            let mut saved = false;
            rt.update(|s, tx| saved = s.poll_autosave(seconds, tx));
            saved
        };
        let written = |rx: &Receiver<BridgeCommand>| {
            let save = request(rx);
            let FileOperation::Write { content, .. } = &save.operation else {
                panic!("expected a write");
            };
            (content.clone(), save)
        };
        typed(&mut rt, "one");
        assert!(!poll(&mut rt, 1.));
        typed(&mut rt, "two");
        assert!(!poll(&mut rt, 1.5) && !poll(&mut rt, 1.9));
        assert!(poll(&mut rt, 2.3));
        let (content, save) = written(&rx);
        assert_eq!(content, "two");

        // What was typed during the save is saved after it.
        typed(&mut rt, "three");
        assert!(!poll(&mut rt, 3.) && !poll(&mut rt, 4.));
        rt.state.apply_file(
            &save.subscription_id,
            save.generation,
            Ok(FileReply::Written(FileWriteResult::Written {
                modified_at: "2".into(),
                revision: None,
                size: 3,
            })),
        );
        assert!(!poll(&mut rt, 4.));
        rt.state.request_file_discard(PATH);
        assert!(!poll(&mut rt, 5.));
        rt.state.resolve_file_discard(false);
        assert!(poll(&mut rt, 5.));
        let (content, save) = written(&rx);
        assert_eq!(content, "three");

        // A failed save waits for the next edit.
        let failed = Err("disk full".to_owned());
        rt.state
            .apply_file(&save.subscription_id, save.generation, failed);
        assert!(!poll(&mut rt, 6.) && !poll(&mut rt, 9.));
        assert!(rt.state.file_tab(PATH).unwrap().save_failed());
        typed(&mut rt, "four");
        assert!(!rt.state.file_tab(PATH).unwrap().save_failed());
        assert!(!poll(&mut rt, 10.) && poll(&mut rt, 11.));
    }

    #[test]
    fn the_caret_counts_from_one_in_utf16_units() {
        let file = Model {
            edit: TextEdit::new("ab\n😀c\n"),
            ..Default::default()
        };
        for (byte, at) in [(0, (1, 1)), (2, (1, 3)), (7, (2, 3)), (9, (3, 1))] {
            assert_eq!(file.position(byte), at);
        }
        assert_eq!(file.extent(), (0, 3));
    }

    #[test]
    fn large_text_is_visible_read_only_until_replaced_by_editable_text() {
        let mut file = Model::default();
        let stamp = || Stamp {
            modified_at: "now".into(),
            revision: None,
        };
        let large = "x".repeat(2 * 1024 * 1024);
        file.load(stamp(), large.clone());
        assert!(file.loaded() && file.read_only());
        assert_eq!(file.edit.text, large);
        assert!(!file.dirty() && !file.can_save(false) && !file.can_save(true));

        file.load(stamp(), "x".repeat(MAX_EDITABLE_BYTES as usize));
        assert!(!file.read_only());
        file.edit.text.push('y');
        assert!(file.dirty() && !file.read_only() && !file.can_save(false));
        file.edit.text.truncate(2);
        assert!(file.can_save(false));
    }

    #[test]
    fn edits_are_saved_with_the_line_breaks_of_the_file() {
        for (content, saved) in [
            ("a\r\nb\n", "a\r\nx\r\nb\r\n"),
            ("a\rb\r", "a\rx\rb\r"),
            ("a\nb\r\n", "a\nx\nb\n"),
        ] {
            let (tx, rx) = channel();
            let mut file = Model::default();
            let stamp = || Stamp {
                modified_at: "now".into(),
                revision: None,
            };
            file.load(stamp(), content.into());
            assert_eq!(file.edit.text, "a\nb\n");
            assert_eq!(file.extent(), (content.len() as u64, 3));
            assert!(!file.dirty());
            file.edit.set_caret(1);
            file.edit.insert("\nx");
            file.save(Some(&tx), false);
            let FileOperation::Write { content, .. } = request(&rx).operation else {
                panic!("a write");
            };
            assert_eq!(content, saved);
            let size = file.line_break.file_size(&file.edit.text);
            assert_eq!(size, saved.len() as u64);
            file.reply(
                Ok(FileReply::Written(FileWriteResult::Written {
                    modified_at: "later".into(),
                    revision: None,
                    size: saved.len() as u64,
                })),
                None,
            );
            assert_eq!(file.extent(), (saved.len() as u64, 4));
            assert!(!file.dirty());
        }
    }

    #[test]
    fn dirty_file_close_requires_confirmation_before_unsubscribing() {
        let (mut s, rx, open) = fixture();
        edit(&mut s, "keep this draft");
        assert!(s.close_active_tab());
        let spec = crate::spec();
        let mut rt = rune::Runtime::new(s, spec.view, spec.size, rune::Env::new(true, 1.0));
        rt.frame(0.);
        rt.click("tab-cancel");
        assert_eq!(
            rt.state.file_tab(PATH).unwrap().edit.text,
            "keep this draft"
        );
        assert!(
            !rx.try_iter()
                .any(|cmd| matches!(cmd, BridgeCommand::File(_)))
        );

        assert!(rt.state.close_active_tab());
        rt.frame(0.);
        rt.click("tab-archive");
        assert!(rt.state.file_tab(PATH).is_none());
        let close = request(&rx);
        assert_eq!(close.subscription_id, open.subscription_id);
        assert!(matches!(close.operation, FileOperation::Close));
    }

    #[test]
    fn open_deduplicates_per_workspace_and_cleanup_invalidates_old_ids() {
        let (mut s, rx, first) = fixture();
        let tab = WorkspaceTab::File { path: PATH.into() };
        let ws = s.selected_workspace.clone();
        let count = s.selected_workspace_tabs().len();
        s.active_tab = ActiveTab::Agent;
        s.explorer_press_row(PATH);
        assert_eq!(s.active_tab, ActiveTab::Other(tab.clone()));
        assert_eq!(s.selected_workspace_tabs().len(), count);
        assert!(rx.try_recv().is_err());
        let other = s.workspaces.iter().find(|w| w.id != ws).unwrap().id.clone();
        select_workspace(&mut s, &other);
        s.open_file_tab(PATH);
        let second = request(&rx);
        assert_ne!(first.subscription_id, second.subscription_id);
        assert_eq!(s.files.len(), 2);
        close_workspace_tab(&mut s, &tab);
        let close = request(&rx);
        assert_eq!(close.subscription_id, second.subscription_id);
        assert!(matches!(close.operation, FileOperation::Close));
        s.open_file_tab(PATH);
        let third = request(&rx);
        content(&mut s, &second, "old");
        assert!(!s.file_tab(PATH).unwrap().loaded());
        content(&mut s, &third, "new");
        assert_eq!(s.file_tab(PATH).unwrap().edit.text, "new");
        s.replace_live_workspaces(vec![]);
        assert!(s.files.is_empty());
        for _ in 0..2 {
            assert!(matches!(request(&rx).operation, FileOperation::Close));
        }
    }

    #[test]
    fn follows_clean_content_and_preserves_edits_across_updates_and_reconnect() {
        let (mut s, rx, open) = fixture();
        update(&mut s, &open, "first");
        let old = request(&rx);
        update(&mut s, &open, "second");
        let latest = request(&rx);
        content(&mut s, &latest, "second");
        content(&mut s, &old, "first");
        assert_eq!(s.file_tab(PATH).unwrap().edit.text, "second");
        edit(&mut s, "mine");
        update(&mut s, &open, "external");
        s.save_file(false);
        assert!(rx.try_recv().is_err());
        assert!(s.file_tab(PATH).unwrap().conflict.is_some());
        assert_eq!(s.file_tab(PATH).unwrap().edit.text, "mine");
        s.file_connection_changed(false);
        s.file_connection_changed(true);
        let reconnect = request(&rx);
        assert_ne!(open.subscription_id, reconnect.subscription_id);
        content(&mut s, &reconnect, "external");
        update(&mut s, &open, "stale");
        assert_eq!(s.file_tab(PATH).unwrap().edit.text, "mine");
        s.reload_file();
        content(&mut s, &request(&rx), "external");
        let file = s.file_tab(PATH).unwrap();
        assert_eq!(file.edit.text, "external");
        assert!(!file.dirty() && file.conflict.is_none());
    }

    #[test]
    fn save_conflict_overwrite_uses_new_version_and_acknowledges_only_sent_text() {
        let (mut s, rx, _) = fixture();
        edit(&mut s, "mine");
        s.save_file(false);
        let save = request(&rx);
        assert!(
            matches!(&save.operation, FileOperation::Write { expected_modified_at, expected_revision: Some(r), content, .. }
            if expected_modified_at == "initial" && r == "r-initial" && content == "mine")
        );
        s.apply_file(
            &save.subscription_id,
            save.generation,
            Ok(FileReply::Written(FileWriteResult::Conflict {
                version: version("external"),
            })),
        );
        assert!(s.file_tab(PATH).unwrap().can_save(true));
        s.save_file(true);
        let overwrite = request(&rx);
        assert!(
            matches!(&overwrite.operation, FileOperation::Write { expected_modified_at, expected_revision: Some(r), .. }
            if expected_modified_at == "external" && r == "r-external")
        );
        edit(&mut s, "newer input");
        let written = || {
            Ok(FileReply::Written(FileWriteResult::Written {
                modified_at: "saved".into(),
                revision: Some("r-saved".into()),
                size: 4,
            }))
        };
        s.apply_file(&overwrite.subscription_id, overwrite.generation, written());
        let file = s.file_tab(PATH).unwrap();
        assert!(file.dirty() && file.conflict.is_none());
        assert_eq!(file.edit.text, "newer input");
        s.save_file(false);
        let last = request(&rx);
        s.apply_file(&last.subscription_id, last.generation, written());
        assert!(!s.file_tab(PATH).unwrap().dirty());
    }

    #[test]
    fn editor_mod_s_submits_the_active_buffer_and_displays_a_conflict() {
        use crate::bridge::FileBridgeEvent;
        use rune::{Env, Key, KeyEvent, Mods, Runtime};

        let mut s = State::default();
        crate::scenes::explorer_files(&mut s);
        let (tx, rx) = channel();
        s.bridge_commands = Some(tx);
        s.live_mode = true;
        let spec = crate::spec();
        let mut rt = Runtime::new(s, spec.view, spec.size, Env::new(true, 1.0));
        rt.on_key = spec.on_key;
        rt.frame(0.);
        rt.click("explorer-row-src/main.rs");
        let events = rx
            .try_iter()
            .find_map(|cmd| match cmd {
                BridgeCommand::WatchFiles(events) => Some(events),
                _ => None,
            })
            .unwrap();
        let open = request(&rx);
        rt.update(|s, _| content(s, &open, "hello"));
        rt.frame(0.);
        rt.click("file-editor");
        rt.key(KeyEvent::from(Key::Text("!".into())));
        rt.frame(0.);
        let file = rt.state.file_tab(PATH).unwrap();
        assert!(file.dirty());
        let buffer = file.edit.text.clone();
        assert!(file.can_save(false));
        rt.key(KeyEvent {
            key: Key::Command('s'),
            mods: Mods {
                cmd: true,
                ..Default::default()
            },
        });
        rt.frame(0.);
        assert!(rt.state.file_tab(PATH).unwrap().saving());
        let save = request(&rx);
        assert!(
            matches!(save.operation, FileOperation::Write { content, .. } if content == buffer)
        );
        events.send(FileBridgeEvent::Reply {
            subscription_id: save.subscription_id,
            generation: save.generation,
            result: Ok(FileReply::Written(FileWriteResult::Conflict {
                version: version("changed"),
            })),
        });
        rt.update(|s, _| assert!(s.poll_files()));
        rt.frame(0.);
        assert!(rt.find("file-conflict-alert").is_some());
        assert!(rt.find("file-overwrite").is_some());
        assert!(rt.find("file-reload").is_some());
        rt.click("file-reload");
        rt.frame(0.);
        assert!(rt.state.file_tab(PATH).unwrap().reloading);
        content(&mut rt.state, &request(&rx), "changed");
        assert_eq!(rt.state.file_tab(PATH).unwrap().edit.text, "changed");
    }

    #[test]
    fn finds_and_replaces_in_the_source() {
        use rune::{Env, Key, KeyEvent, Mods, Runtime};

        let mut s = State::default();
        crate::scenes::explorer_files(&mut s);
        let (tx, rx) = channel();
        s.bridge_commands = Some(tx);
        s.live_mode = true;
        let spec = crate::spec();
        let mut rt = Runtime::new(s, spec.view, spec.size, Env::new(true, 1.0));
        rt.on_key = spec.on_key;
        rt.poll = spec.poll;
        rt.frame(0.);
        rt.click("explorer-row-src/main.rs");
        let lines: String = (1..=200).map(|line| format!("line {line}\n")).collect();
        let open = request(&rx);
        rt.update(|s, _| content(s, &open, &lines));
        rt.frame(0.);
        rt.click("file-editor");
        let mut now = 2.;
        let mut press = |rt: &mut Runtime<State>, key: Key, shift: bool| {
            let cmd = matches!(key, Key::Command(_));
            let mods = Mods {
                shift,
                cmd,
                ctrl: cmd && !cfg!(target_os = "macos"),
                ..Default::default()
            };
            rt.key(KeyEvent { key, mods });
            for _ in 0..3 {
                now += 0.02;
                rt.frame(now);
            }
        };
        let status = |rt: &Runtime<State>| {
            let file = rt.state.file_tab(PATH).unwrap();
            let status = rt.state.file_find.status(&file.edit, crate::i18n::Lang::Ja);
            (status, file.edit.selected().to_owned())
        };
        let position = |rt: &Runtime<State>| {
            let file = rt.state.file_tab(PATH).unwrap();
            file.position(file.edit.range().0).0
        };
        rt.update(|s, _| {
            let file = s.files.values_mut().next().unwrap();
            file.edit.set_caret(0);
        });
        press(&mut rt, Key::Command('f'), false);
        assert!(rt.find("file-find").is_some());
        for key in ["L", "i", "n", "e", " ", "1", "9"] {
            press(&mut rt, Key::Text(key.into()), false);
        }
        assert_eq!(status(&rt), ("1 / 11".into(), "line 19".into()));
        assert_eq!(position(&rt), 19);
        press(&mut rt, Key::Enter, false);
        assert_eq!(position(&rt), 190);
        // The widget does not cover the match.
        let viewport = rt.state.file_tab(PATH).unwrap().viewport.get().unwrap();
        let line = crate::theme::type_scale::code().line_px();
        let top = EDITOR_PADDING + 189. * line - viewport.offset;
        assert!(top >= rt.state.file_find.clearance() - 0.5, "{top}");
        assert!(top + line <= viewport.height + 0.5, "{top}");
        press(&mut rt, Key::Enter, true);
        press(&mut rt, Key::Enter, true);
        assert_eq!(status(&rt).0, "11 / 11");
        press(&mut rt, Key::Command('g'), false);
        assert_eq!(status(&rt).0, "1 / 11");
        // Replacing goes on to the next match.
        rt.click("file-find-toggle-replace");
        press(&mut rt, Key::Tab, false);
        rt.click("file-find-replacement");
        press(&mut rt, Key::Text("x".into()), false);
        rt.click("file-find-replace");
        press(&mut rt, Key::Function(1), false);
        let text = |rt: &Runtime<State>| rt.state.file_tab(PATH).unwrap().edit.text.clone();
        assert!(text(&rt).contains("line 18\nx\nline 20\n"));
        assert_eq!((position(&rt), status(&rt).0), (190, "1 / 10".into()));
        rt.click("file-find-replace-all");
        press(&mut rt, Key::Function(1), false);
        assert!(
            text(&rt).ends_with("line 189\nx0\nx1\nx2\nx3\nx4\nx5\nx6\nx7\nx8\nx9\nline 200\n")
        );
        assert_eq!(status(&rt).0, "一致なし");
        assert!(rt.state.file_tab(PATH).unwrap().dirty());
        press(&mut rt, Key::Escape, false);
        assert!(rt.find("file-find").is_none());
        assert!(rt.state.file_tab(PATH).unwrap().edit.focused);
        press(&mut rt, Key::Command('z'), false);
        assert!(text(&rt).contains("line 190\nline 191\n"));
        press(&mut rt, Key::Command('z'), false);
        assert_eq!(text(&rt), lines);
        // What is selected is searched for, and the widget moves off a match at the top.
        rt.update(|s, _| {
            let file = s.files.values_mut().next().unwrap();
            file.edit.set_selection(0, 6);
        });
        press(&mut rt, Key::Command('f'), false);
        assert_eq!(status(&rt).0, "1 / 111");
        assert!(!rt.state.file_find.bottom);
        press(&mut rt, Key::Escape, false);
        let field = "file-editor/file-code/input";
        let left = rt.text_line(field, 0).unwrap().rect[0];
        let cell = crate::view::terminal::cell_size().0;
        let before = ((viewport.right - left) / cell) as usize - 12;
        let long = format!("{} end\n{lines}", "a".repeat(before));
        rt.update(|s, _| {
            let file = s.files.values_mut().next().unwrap();
            file.edit.set_selection(0, file.edit.text.len());
            file.edit.insert(&long);
            file.edit.set_selection(before + 1, before + 4);
        });
        press(&mut rt, Key::Command('f'), false);
        assert_eq!(status(&rt).0, "1 / 1");
        assert!(rt.state.file_find.bottom);
    }

    #[test]
    fn keys_indent_the_source_and_a_match_far_right_scrolls_into_view() {
        use rune::{Env, Key, KeyEvent, Mods, Runtime};

        for vim in [false, true] {
            let mut s = State::default();
            crate::scenes::explorer_files(&mut s);
            crate::state::update_settings(&mut s, |s| s.vim_keybindings = vim);
            let (tx, rx) = channel();
            s.bridge_commands = Some(tx);
            s.live_mode = true;
            let spec = crate::spec();
            let mut rt = Runtime::new(s, spec.view, spec.size, Env::new(true, 1.0));
            rt.on_key = spec.on_key;
            rt.poll = spec.poll;
            rt.frame(0.);
            rt.click("explorer-row-src/main.rs");
            let open = request(&rx);
            rt.update(|s, _| content(s, &open, "fn main()"));
            rt.frame(0.);
            rt.click("file-editor");
            let mut now = 2.;
            let mut press = |rt: &mut Runtime<State>, key: Key, shift: bool| {
                let mods = Mods {
                    shift,
                    ..Default::default()
                };
                rt.key(KeyEvent { key, mods });
                for _ in 0..3 {
                    now += 0.02;
                    rt.frame(now);
                }
            };
            let text = |rt: &Runtime<State>| rt.state.file_tab(PATH).unwrap().edit.text.clone();
            if vim {
                press(&mut rt, Key::Text("A".into()), true);
            } else {
                press(&mut rt, Key::End, false);
            }
            for key in [" ", "{", "\n", "a", ":", "\n", "b", "\n", "}"] {
                let key = match key {
                    "\n" => Key::Enter,
                    key => Key::Text(key.into()),
                };
                press(&mut rt, key, false);
            }
            assert_eq!(text(&rt), "fn main() {\n  a:\n  b\n}", "{vim}");
            press(&mut rt, Key::Tab, false);
            assert_eq!(text(&rt), "fn main() {\n  a:\n  b\n  }", "{vim}");
            press(&mut rt, Key::Tab, true);
            assert_eq!(text(&rt), "fn main() {\n  a:\n  b\n}", "{vim}");
            assert!(rt.state.file_tab(PATH).unwrap().dirty());
            if vim {
                press(&mut rt, Key::Escape, false);
                assert!(!rt.state.file_tab(PATH).unwrap().vim.inserts());
                // A macro indents as it did when it was recorded.
                for key in "qaA{\nx\u{1b}q@a".chars() {
                    let key = match key {
                        '\n' => Key::Enter,
                        '\u{1b}' => Key::Escape,
                        key => Key::Text(key.into()),
                    };
                    press(&mut rt, key, false);
                }
                let played = "fn main() {\n  a:\n  b\n}{\n  x{\n    x";
                assert_eq!(text(&rt), played);
                // So does what went after the caret, when a command is repeated.
                for key in "ggdGif({},{})\u{1b}hi\nx\u{1b}k0f}.".chars() {
                    let key = match key {
                        '\n' => Key::Enter,
                        '\u{1b}' => Key::Escape,
                        key => Key::Text(key.into()),
                    };
                    press(&mut rt, key, false);
                }
                assert_eq!(text(&rt), "f({\n  x\n},{\n  x\n})");
                continue;
            }
            rt.update(|s, _| {
                let file = s.files.values_mut().next().unwrap();
                let len = file.edit.text.len();
                file.edit.set_selection(0, len);
            });
            press(&mut rt, Key::Tab, false);
            assert_eq!(text(&rt), "  fn main() {\n    a:\n    b\n  }");
            // A match far to the right scrolls into view, and back.
            let long = format!("one\n\t{} two\n", "x".repeat(400));
            rt.update(|s, _| {
                let file = s.files.values_mut().next().unwrap();
                file.edit.set_selection(0, file.edit.text.len());
                file.edit.insert(&long);
                file.edit.set_caret(0);
                s.file_find.input = rune::TextEdit::new("two");
            });
            press(&mut rt, Key::Function(1), false);
            let field = "file-editor/file-code/input";
            let x = |rt: &Runtime<State>| rt.text_line(field, 0).unwrap().rect[0];
            let first = x(&rt);
            rt.update(|s, tx| {
                assert!(s.open_file_find(tx));
                s.step_file_find(false, tx);
            });
            press(&mut rt, Key::Function(1), false);
            let cell = crate::view::terminal::cell_size().0;
            let right = rt
                .state
                .file_tab(PATH)
                .unwrap()
                .viewport
                .get()
                .unwrap()
                .right;
            let end = x(&rt) + 408. * cell;
            assert!((end - (right - EDITOR_PADDING)).abs() < 2., "{end} {right}");
            rt.update(|s, tx| {
                s.file_find.input = rune::TextEdit::new("one");
                s.step_file_find(false, tx);
            });
            press(&mut rt, Key::Function(1), false);
            assert_eq!(x(&rt), first);
        }
    }

    #[test]
    fn line_numbers_follow_the_rows_and_wrapping_is_for_prose() {
        use rune::{Env, Runtime};

        for (path, wrapped) in [("docs/a.md", true), ("src/a.rs", false)] {
            let mut s = State::default();
            crate::scenes::explorer_files(&mut s);
            let spec = crate::spec();
            let mut rt = Runtime::new(s, spec.view, spec.size, Env::new(true, 1.0));
            rt.frame(0.);
            let long = "a word and 日本語 ".repeat(40);
            let text = format!("{long}\n\n").repeat(60);
            rt.update(move |state, _| {
                state.open_file_tab(path);
                crate::scenes::load_file(state, path, &text);
                state.show_file_source(path, true);
            });
            for frame in 1..5 {
                rt.frame(frame as f64);
            }
            let height = |rt: &Runtime<State>, path: &str| {
                let elements = rt.elements();
                let mut found = elements
                    .iter()
                    .filter(|element| element.path.ends_with(path));
                found.next().unwrap().rect[3]
            };
            let lines = height(&rt, "file-lines/#0");
            let line = crate::theme::type_scale::code().line_px();
            assert_eq!(lines, height(&rt, "file-code/#0/input"));
            assert_eq!(lines > 121. * line, wrapped, "{lines}");
        }
    }

    #[test]
    fn vim_keys_edit_the_file_and_show_their_mode() {
        use rune::{Env, Key, KeyEvent, Runtime};

        let mut s = State::default();
        crate::scenes::explorer_files(&mut s);
        let (tx, rx) = channel();
        s.bridge_commands = Some(tx);
        s.live_mode = true;
        crate::state::update_settings(&mut s, |s| s.vim_keybindings = true);
        let spec = crate::spec();
        let mut rt = Runtime::new(s, spec.view, spec.size, Env::new(true, 1.0));
        rt.on_key = spec.on_key;
        rt.poll = spec.poll;
        rt.frame(0.);
        rt.click("explorer-row-src/main.rs");
        let lines: String = (1..=200).map(|line| format!("line {line}\n")).collect();
        let open = request(&rx);
        rt.update(|s, _| content(s, &open, &lines));
        rt.frame(0.);
        rt.click("file-editor");
        let mut now = 2.;
        let mut keys = |rt: &mut Runtime<State>, keys: &str| {
            for key in keys.chars() {
                rt.key(KeyEvent::from(match key {
                    '\u{1b}' => Key::Escape,
                    '\n' => Key::Enter,
                    key => Key::Text(key.into()),
                }));
                now += 0.02;
                rt.frame(now);
                rt.frame(now);
            }
        };
        let shown = |rt: &Runtime<State>, key: &str| {
            let tree = rt.accessibility_tree();
            let mut nodes = tree.nodes.iter();
            nodes
                .find(|(_, node)| node.author_id() == Some(key))
                .and_then(|(_, node)| node.label().map(str::to_owned))
        };
        let file = |rt: &Runtime<State>| {
            let file = rt.state.file_tab(PATH).unwrap();
            let first = file.edit.text.lines().next().unwrap().to_owned();
            (first, file.position(file.vim.caret(&file.edit)).0)
        };
        let mode = "file-vim-mode";
        assert_eq!(shown(&rt, mode).unwrap(), "Vim モード NORMAL");
        keys(&mut rt, "ggdw");
        assert_eq!(file(&rt), ("1".into(), 1));
        assert!(rt.state.file_tab(PATH).unwrap().dirty());
        keys(&mut rt, "ia");
        assert_eq!(shown(&rt, mode).unwrap(), "Vim モード INSERT");
        keys(&mut rt, "\u{1b}");
        assert!(rt.state.file_tab(PATH).unwrap().edit.focused);
        assert_eq!(file(&rt), ("a1".into(), 1));
        keys(&mut rt, "v");
        assert_eq!(shown(&rt, mode).unwrap(), "Vim モード VISUAL");
        keys(&mut rt, "\u{1b}");
        rt.ime(rune::Ime::Commit("あ".into()));
        rt.frame(1.9);
        assert_eq!(file(&rt), ("a1".into(), 1));
        rt.paste("bc");
        rt.frame(1.9);
        assert_eq!(shown(&rt, mode).unwrap(), "Vim モード INSERT");
        keys(&mut rt, "\u{1b}");
        assert_eq!(file(&rt), ("abc1".into(), 1));
        keys(&mut rt, "u");
        // The page does not take the keys of a search, and the cursor stays in view.
        keys(&mut rt, "?line 150");
        let prompt = |rt: &Runtime<State>| {
            let file = rt.state.file_tab(PATH).unwrap();
            file.vim.prompt().map(str::to_owned)
        };
        assert_eq!(prompt(&rt).as_deref(), Some("?line 150"));
        assert!(rt.find("file-vim-search").is_some());
        keys(&mut rt, "\n");
        assert_eq!(file(&rt).1, 150);
        let offset = |rt: &Runtime<State>| {
            let viewport = rt.state.file_tab(PATH).unwrap().viewport.get().unwrap();
            (viewport.offset, viewport.height)
        };
        let line = crate::theme::type_scale::code().line_px();
        let top = |line_number: f32| EDITOR_PADDING + (line_number - 1.) * line;
        let (at, height) = offset(&rt);
        assert!(at <= top(150.) && top(151.) <= at + height, "{at} {height}");
        keys(&mut rt, "zt");
        assert!((offset(&rt).0 - top(150.)).abs() < 1.5, "{:?}", offset(&rt));
        keys(&mut rt, "u");
        assert_eq!(file(&rt).0, "1");
        // The lines at the edges of the viewport, and scrolling with the cursor kept in it.
        keys(&mut rt, "150Gzt");
        let shown_lines = (offset(&rt).1 / line) as usize;
        keys(&mut rt, "L");
        assert!(
            file(&rt).1.abs_diff(150 + shown_lines) <= 1,
            "{:?}",
            file(&rt)
        );
        keys(&mut rt, "M");
        assert!(file(&rt).1.abs_diff(150 + shown_lines / 2) <= 1);
        keys(&mut rt, "3H");
        assert_eq!(file(&rt).1, 152);
        keys(&mut rt, "H");
        let control = |key: &str| KeyEvent {
            key: Key::Text(key.into()),
            mods: rune::Mods {
                ctrl: true,
                cmd: !cfg!(target_os = "macos"),
                ..Default::default()
            },
        };
        let scrolled = offset(&rt).0;
        rt.key(control("e"));
        rt.frame(20.);
        rt.frame(20.1);
        assert_eq!(file(&rt).1, 151);
        assert!((offset(&rt).0 - scrolled - line).abs() < 1.5);
        // A row of a line that wraps.
        const PROSE: &str = "docs/a.md";
        let lines: String = (1..=200).map(|line| format!("line {line}\n")).collect();
        rt.update(move |state, _| {
            state.open_file_tab(PROSE);
            crate::scenes::load_file(state, PROSE, &lines);
            state.show_file_source(PROSE, true);
        });
        rt.frame(21.);
        rt.frame(21.1);
        rt.click("file-editor");
        let file = |rt: &Runtime<State>| {
            let file = rt.state.file_tab(PROSE).unwrap();
            ((), file.position(file.vim.caret(&file.edit)).0)
        };
        let long = "word ".repeat(200);
        keys(&mut rt, "ggO");
        rt.paste(&long);
        keys(&mut rt, "\u{1b}0lgj");
        let caret = |rt: &Runtime<State>| {
            let file = rt.state.file_tab(PROSE).unwrap();
            file.vim.caret(&file.edit)
        };
        assert_eq!(file(&rt).1, 1);
        assert!(caret(&rt) > 10 && caret(&rt) % 5 == 1, "{}", caret(&rt));
        keys(&mut rt, "gk");
        assert_eq!(caret(&rt), 1);
        // The edges of that row.
        keys(&mut rt, "gjg0");
        let start = caret(&rt);
        assert!(start > 10 && start % 5 == 0, "{start}");
        keys(&mut rt, "gkg$");
        assert_eq!(caret(&rt), start - 1);
        keys(&mut rt, "0lzt");
        rt.key(control("e"));
        for at in 0..4 {
            rt.frame(40. + at as f64 / 10.);
        }
        assert_eq!(file(&rt).1, 1);
        assert!(caret(&rt) > 10, "{}", caret(&rt));
        keys(&mut rt, "0");
        keys(&mut rt, "5gj");
        assert!(caret(&rt) > 100 || file(&rt).1 > 1);
        keys(&mut rt, "gg0\"+yw");
        assert_eq!(rt.copy_request.take().as_deref(), Some("word "));
        keys(&mut rt, "/nowhere\n");
        assert!(rt.find("file-vim-notice").is_some());
        keys(&mut rt, ":s/word/x/c\n");
        let asks = crate::vim::Notice::Replace("x".into());
        let file_tab = rt.state.file_tab(PROSE).unwrap();
        assert_eq!(file_tab.vim.notice(), Some(&asks));
        assert!(rt.find("file-vim-notice").is_some());
        keys(&mut rt, "nqa");
        assert!(rt.find("file-vim-notice").is_none());
        assert!(rt.find("file-vim-recording").is_some());
        keys(&mut rt, "q");
        crate::state::update_settings(&mut rt.state, |s| s.vim_keybindings = false);
        rt.update(|_, _| {});
        rt.frame(9.);
        assert_eq!(shown(&rt, mode), None);
    }

    #[test]
    fn timeline_link_opens_the_file_tab_at_its_line() {
        let (tx, rx) = channel();
        let mut state = State {
            live_mode: true,
            bridge_commands: Some(tx),
            ..Default::default()
        };
        crate::sidebar_actions::open_timeline_link(&mut state, None, "src/query/filter.rs:2-3");
        let suggestions = rx
            .try_iter()
            .find_map(|command| match command {
                BridgeCommand::DirectorySuggestions(request) => Some(request),
                _ => None,
            })
            .expect("suffix lookup for a nested relative link");
        assert_eq!(suggestions.query, "src/query/filter.rs");
        assert!(crate::sidebar_actions::finish_link_suggestions(
            &mut state,
            &suggestions.request_id,
            &[paseo_protocol::DirectorySuggestionEntry {
                path: "src/query/filter.rs".into(),
                kind: paseo_protocol::DirectorySuggestionKind::File,
            }],
        ));
        assert_eq!(
            state.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "src/query/filter.rs".into(),
            })
        );
        let req = request(&rx);
        assert!(matches!(
            &req.operation,
            FileOperation::Read {
                cwd,
                path,
                subscribe: true,
            } if cwd == "/workspaces/awayuki-desktop" && path == "src/query/filter.rs"
        ));
        let text = "one\ntwo\nthree\nfour\n";
        let file = paseo_protocol::FileExplorerFile {
            path: "src/query/filter.rs".into(),
            kind: "text".into(),
            encoding: "utf-8".into(),
            content: Some(text.into()),
            size: text.len() as u64,
            modified_at: "1".into(),
            revision: Some("r1".into()),
            mime_type: None,
        };
        state.apply_file(
            &req.subscription_id,
            req.generation,
            Ok(FileReply::Content(file)),
        );
        assert_eq!(
            state
                .file_tab("src/query/filter.rs")
                .unwrap()
                .edit
                .selected(),
            "two\nthree"
        );
    }

    #[test]
    fn timeline_link_read_only_reply_opens_the_editor() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("large.txt"), "hello").unwrap();
        let mut state = State::default();
        state.workspaces[0].path = dir.path().to_string_lossy().into_owned();
        crate::sidebar_actions::open_timeline_link(&mut state, None, "large.txt");
        let key = (state.selected_workspace.clone(), "large.txt".to_owned());
        {
            let file = state.files.get_mut(&key).unwrap();
            file.subscription_id = "sub".into();
            file.generation = 0;
        }
        state.apply_file(
            "sub",
            0,
            Ok(FileReply::ReadOnly("バイナリプレビューが利用できません")),
        );
        assert_eq!(
            state.outgoing_actions,
            [crate::state::MockOutgoingAction::OpenFileRequested {
                editor_id: Some("vscode".to_owned()),
                path: "large.txt".to_owned(),
            }]
        );
    }

    #[test]
    fn remote_timeline_link_read_only_reply_shows_the_message_in_the_tab() {
        let message = "バイナリプレビューが利用できません";
        let mut state = State::default();
        state.row_actions.local = false;
        state.open_file_tab_from_link("logo.png", None);
        let key = (state.selected_workspace.clone(), "logo.png".to_owned());
        {
            let file = state.files.get_mut(&key).unwrap();
            file.subscription_id = "sub".into();
            file.generation = 0;
        }
        state.apply_file("sub", 0, Ok(FileReply::ReadOnly(message)));
        assert!(state.outgoing_actions.is_empty());
        let file = state.file_tab("logo.png").unwrap();
        assert_eq!(file.notice.as_deref(), Some(message));
        assert!(!file.loaded());
        assert!(file.unreadable);

        // Reopening the same timeline link keeps it in the tab instead of handing the remote
        // path to a local editor.
        state.open_file_tab_from_link("logo.png", None);
        assert!(state.outgoing_actions.is_empty());

        let spec = crate::spec();
        let mut rt = rune::Runtime::new(state, spec.view, spec.size, rune::Env::new(true, 1.0));
        rt.frame(0.);
        assert!(rt.find("file-panel").is_some());
        assert!(
            rt.elements()
                .iter()
                .any(|element| { element.text.as_deref() == Some(message) })
        );
    }

    #[test]
    fn image_reply_shows_a_read_only_image_preview() {
        let (tx, rx) = channel();
        let mut state = State {
            live_mode: true,
            bridge_commands: Some(tx),
            ..Default::default()
        };
        state.open_file_tab("pixel.png");
        let req = request(&rx);
        assert!(matches!(
            req.operation,
            FileOperation::Read {
                subscribe: true,
                ..
            }
        ));
        let png = rune::FramePixels {
            width: 2,
            height: 2,
            scale: 1.0,
            rgba: vec![255; 2 * 2 * 4].into(),
        }
        .to_png()
        .unwrap();
        state.apply_file(
            &req.subscription_id,
            req.generation,
            Ok(FileReply::Image(crate::bridge::ImageFile {
                bytes: png.clone(),
                mime_type: "image/png".into(),
                size: png.len() as u64,
                modified_at: "1".into(),
                revision: Some("r1".into()),
            })),
        );
        {
            let file = state.file_tab("pixel.png").unwrap();
            assert!(file.loaded());
            assert!(file.read_only());
            assert!(!file.dirty());
            assert!(!file.can_save(false) && !file.can_save(true));
            let image = file.image.as_ref().expect("image state");
            assert!(image.image.wait().is_ok());
        }
        assert!(state.poll_file_images());
        assert!(!state.poll_file_images());
        let spec = crate::spec();
        let mut rt = rune::Runtime::new(state, spec.view, spec.size, rune::Env::new(true, 1.0));
        rt.frame(0.);
        assert!(rt.find("file-image").is_some());
        assert!(rt.find("file-editor").is_none());
        assert!(rt.find("file-save").is_none());
    }

    #[test]
    fn image_reply_keeps_a_dirty_draft_as_a_conflict() {
        let (mut s, rx, _) = fixture();
        edit(&mut s, "draft");
        let key = (s.selected_workspace.clone(), PATH.to_owned());
        let image = || {
            let png = rune::FramePixels {
                width: 1,
                height: 1,
                scale: 1.0,
                rgba: vec![255; 4].into(),
            }
            .to_png()
            .unwrap();
            FileReply::Image(crate::bridge::ImageFile {
                bytes: png.clone(),
                mime_type: "image/svg+xml".into(),
                size: png.len() as u64,
                modified_at: "2".into(),
                revision: Some("r2".into()),
            })
        };
        let generation = s.files.get(&key).unwrap().generation;
        let subscription = s.files.get(&key).unwrap().subscription_id.clone();
        s.apply_file(&subscription, generation, Ok(image()));
        let file = s.file_tab(PATH).unwrap();
        assert_eq!(file.edit.text, "draft");
        assert!(file.dirty());
        assert!(file.loaded());
        assert!(matches!(file.conflict, Some(Conflict::Changed(None))));
        assert!(file.image.is_none());

        // An explicit reload replaces the draft with the image.
        s.reload_file();
        let reload = request(&rx);
        s.apply_file(&reload.subscription_id, reload.generation, Ok(image()));
        let file = s.file_tab(PATH).unwrap();
        assert!(file.image.is_some());
        assert!(file.conflict.is_none());
        assert!(!file.dirty());
        assert_eq!(file.edit.text, "");
    }

    #[test]
    fn unc_preview_paths_keep_their_share_root() {
        let (root, path) =
            resolve_file_preview_read_target(r"\\server\share\notes.md", "").expect("read target");
        assert_eq!(root, r"\\server\share");
        assert_eq!(path, r"\\server\share\notes.md");
        let (root, path) =
            resolve_file_preview_read_target(r"\\server\share\sub\notes.md", r"\\server\share")
                .expect("read target");
        assert_eq!(root, r"\\server\share");
        assert_eq!(path, r"\\server\share\sub\notes.md");
        // Existing POSIX and drive-letter behaviour stays unchanged.
        assert_eq!(
            resolve_file_preview_read_target("/repo/../other/notes.md", "/repo"),
            Some(("/".into(), "/other/notes.md".into()))
        );
        assert_eq!(
            resolve_file_preview_read_target("C:/repo/../other/notes.md", ""),
            Some(("C:/".into(), "C:/other/notes.md".into()))
        );
    }

    #[test]
    fn slash_unc_preview_paths_keep_their_share_root() {
        let resolved =
            crate::file_links::resolve_path(Some(r"\\nas\share\repo\src"), "../../shared/notes.md")
                .expect("resolved path");
        assert_eq!(resolved.to_string_lossy(), "//nas/share/shared/notes.md");
        let (root, path) =
            resolve_file_preview_read_target(&resolved.to_string_lossy(), r"\\nas\share\repo")
                .expect("read target");
        assert_eq!(root, r"\\nas\share");
        assert_eq!(path, r"\\nas\share\shared\notes.md");
        // A single leading slash stays a POSIX path from the POSIX root.
        assert_eq!(
            resolve_file_preview_read_target("/nas/share/shared/notes.md", ""),
            Some(("/".into(), "/nas/share/shared/notes.md".into()))
        );
    }

    #[test]
    fn line_link_requests_a_scroll_to_the_linked_line() {
        let text = (1..=200)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let stamp = || Stamp {
            modified_at: "now".into(),
            revision: None,
        };
        let mut file = Model::default();
        // The link target arrives before the content: it is applied once the read completes.
        file.select_line(120, 130);
        assert_eq!(file.pending_line, Some((120, 130)));
        file.load(stamp(), text);
        let target = file.scroll_target.expect("pending line scroll target");
        assert_eq!(target.line, 120);
        assert_eq!(target.byte, file.edit.line_range(119).start);

        // Selecting another line on the loaded tab retargets the scroll.
        file.select_line(150, 150);
        let target = file.scroll_target.expect("select scroll target");
        assert_eq!(target.line, 150);
        assert_eq!(target.byte, file.edit.line_range(149).start);
    }

    #[test]
    fn wrapped_line_scroll_uses_the_laid_out_line_rect() {
        let line_height = crate::theme::type_scale::code().line_px();
        let viewport = FileViewport {
            top: 40.0,
            offset: 0.0,
            height: 300.0,
            left: 0.,
            right: 0.,
        };
        // Soft wrapping pushed line 120 far below its fixed-height estimate.
        let rect = [12.0, 900.0, 280.0, line_height];
        let offset = scroll_offset_for_line(viewport, rect).expect("out of view");
        assert_eq!(
            offset,
            900.0 - viewport.top - SCROLL_MARGIN_LINES * line_height
        );

        // A line already fully inside the measured viewport does not move it.
        let visible = [12.0, 100.0, 280.0, line_height];
        assert_eq!(scroll_offset_for_line(viewport, visible), None);
    }

    #[test]
    fn reselecting_a_hidden_file_tab_requests_the_line_scroll_again() {
        let (tx, rx) = channel();
        let mut state = State {
            live_mode: true,
            bridge_commands: Some(tx),
            ..Default::default()
        };
        state.open_file_tab(PATH);
        let open = request(&rx);
        let text = (1..=200)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        content(&mut state, &open, &text);
        let key = (state.selected_workspace.clone(), PATH.to_owned());
        // The hidden tab keeps the last measured viewport, which can look like the line is shown.
        state
            .files
            .get_mut(&key)
            .unwrap()
            .viewport
            .set(Some(FileViewport {
                top: 40.0,
                offset: 2000.0,
                height: 400.0,
                left: 0.,
                right: 0.,
            }));
        state.active_tab = ActiveTab::Agent;
        state.open_file_tab_from_link(PATH, Some((120, 120)));
        let file = state.file_tab(PATH).unwrap();
        assert!(file.viewport.get().is_none());
        let target = file.scroll_target.expect("reselect scroll target");
        assert_eq!(target.line, 120);
        assert_eq!(target.byte, file.edit.line_range(119).start);
    }

    #[test]
    fn explorer_read_only_reply_keeps_the_tab_without_opening_the_editor() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("large.txt"), "hello").unwrap();
        let mut state = State::default();
        state.workspaces[0].path = dir.path().to_string_lossy().into_owned();
        state.open_file_tab("large.txt");
        let key = (state.selected_workspace.clone(), "large.txt".to_owned());
        {
            let file = state.files.get_mut(&key).unwrap();
            file.subscription_id = "sub".into();
            file.generation = 0;
        }
        state.apply_file(
            "sub",
            0,
            Ok(FileReply::ReadOnly("バイナリプレビューが利用できません")),
        );
        assert!(state.outgoing_actions.is_empty());
        assert!(state.file_tab("large.txt").unwrap().notice.is_some());
        assert!(!state.file_tab("large.txt").unwrap().loaded());
    }

    #[test]
    fn file_tab_layout_restores_identity_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("layout.json");
        let layout = || {
            let mut s = State::default();
            s.set_layout_store_path(&path);
            s.connect_layout("server", "mock");
            s.replace_live_workspaces(s.workspaces.clone());
            s
        };
        let mut s = layout();
        s.open_file_tab(PATH);
        assert!(s.split_pane(super::super::PaneDirection::Right));
        s.open_file_tab("second.txt");
        s.open_file_tab(PATH);
        assert_eq!(s.workspace_tabs[&s.selected_workspace].panes().count(), 2);
        edit(&mut s, "unsaved text");
        s.flush_layout();
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("unsaved text")
        );
        let restored = layout();
        assert_eq!(s.active_tab, restored.active_tab);
        assert!(restored.file_tab(PATH).is_some());
        assert!(restored.file_tab("second.txt").is_some());
        let mut restored = restored;
        assert!(restored.focus_adjacent_pane(super::super::PaneDirection::Right));
        assert_eq!(
            restored.active_tab,
            ActiveTab::Other(WorkspaceTab::File {
                path: "second.txt".into(),
            })
        );
        restored.open_file_tab(PATH);
        assert!(restored.focus_adjacent_pane(super::super::PaneDirection::Right));
    }
}
