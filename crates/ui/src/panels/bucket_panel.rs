//! MinIO / S3 bucket browser with prefix navigation, uploads and a preview pane.
//!
//! The panel talks to the [`ObjectStorageProvider`] capability of the shared session, so it never
//! links an S3 SDK. Listings are virtualized and paged; prefixes are folders that navigate into
//! their own listing, and media objects are previewed by downloading at most 16 mebibytes.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants as _};
use gpui_kit::component::dock::{BasePanel, Panel as DockPanel, PanelEvent};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::scroll::{Scrollbar, ScrollbarAxis, ScrollbarMode};
use gpui_kit::component::spinner::Spinner;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, StyledExt as _,
    WindowExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use kestrel_core::{
    AgentFocus, ConnectionProfile, CoreError, CoreResult, ObjectData, ObjectEntry, ServiceKind,
};
use uuid::Uuid;

use crate::connection_color;
use crate::connections::{ConnectionEvent, ConnectionManager, ConnectionStatus};
use crate::icons::{Lucide, service_brand_icon};
use crate::panels::format_util::{human_bytes, split_prefix_breadcrumbs};
use crate::panels::pdf_preview::{self, MAX_MEDIA_PREVIEW_BYTES};
use crate::runtime;
use crate::session::SavedTab;
use crate::state::{ProfilesModel, StatusMessage};
use crate::syntax::{detect_language, format_preview_body, highlight_text};

/// Height of the compact single-row toolbar.
const TOOLBAR_HEIGHT: Pixels = px(40.);

/// Height of one virtualized object row.
const ROW_HEIGHT: Pixels = px(26.);

/// Objects requested per listing page.
const LIST_PAGE: usize = 200;

/// Maximum number of bytes downloaded for a preview.
const PREVIEW_LIMIT: u64 = 1_048_576;

/// Maximum object size loaded into memory for an upload.
const MAX_UPLOAD_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum object size loaded into memory for a download.
const MAX_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;

/// Base display width (at 100%) for zoomed PDF pages and images.
const PREVIEW_ZOOM_BASE_WIDTH: f32 = 620.0;

/// Zoom presets offered by the preview zoom controls.
const PREVIEW_ZOOM_STEPS: [u16; 7] = [50, 75, 100, 125, 150, 200, 250];

/// Maximum number of data rows rendered in a CSV / TSV preview.
const MAX_CSV_PREVIEW_ROWS: usize = 500;

/// Maximum number of columns rendered in a CSV / TSV preview.
const MAX_CSV_PREVIEW_COLS: usize = 100;

/// Minimum pixel width of a CSV / TSV preview column.
const CSV_PREVIEW_MIN_COL_WIDTH: f32 = 72.0;

/// Maximum pixel width of a CSV / TSV preview column.
const CSV_PREVIEW_MAX_COL_WIDTH: f32 = 280.0;

/// Estimated pixel width of one monospace character at `text_xs`.
const CSV_PREVIEW_CHAR_WIDTH: f32 = 6.8;

/// Horizontal padding applied to each CSV / TSV preview cell.
const CSV_PREVIEW_CELL_PADDING: f32 = 16.0;

/// Height of one CSV / TSV preview row.
const CSV_PREVIEW_ROW_HEIGHT: Pixels = px(24.);

/// Number of data rows sampled when sizing CSV / TSV preview columns.
const CSV_PREVIEW_WIDTH_SAMPLE_ROWS: usize = 100;

/// Kind of delimited object recognized by the preview pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DelimitedKind {
    /// Comma- or semicolon-separated values.
    Csv,
    /// Tab-separated values.
    Tsv,
}

/// Parsed CSV / TSV preview table.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DelimitedTable {
    /// Delimiter the table was parsed with (`','`, `';'` or `'\t'`).
    delimiter: char,
    /// Header cells from the first record, padded to the column count.
    header: Vec<String>,
    /// Data rows (capped at [`MAX_CSV_PREVIEW_ROWS`]).
    rows: Vec<Vec<String>>,
    /// Whether more data rows existed after the display cap.
    truncated: bool,
}

impl DelimitedTable {
    /// Number of columns represented by the table.
    fn column_count(&self) -> usize {
        self.header.len()
    }

    /// Badge label shown in the preview sub-toolbar.
    fn badge(&self) -> &'static str {
        if self.delimiter == '\t' { "TSV" } else { "CSV" }
    }

    /// Compact row/column summary shown next to the view toggle.
    fn summary_label(&self) -> String {
        let rows = self.rows.len();
        let cols = self.column_count();
        if self.truncated {
            format!("{rows}+ rows · {cols} cols")
        } else if rows == 1 {
            format!("1 row · {cols} cols")
        } else {
            format!("{rows} rows · {cols} cols")
        }
    }

    /// Computes a pixel width for every column from the header and sampled rows.
    fn column_widths(&self) -> Vec<f32> {
        let columns = self.column_count();
        let mut max_chars = vec![0usize; columns];
        for (index, cell) in self.header.iter().enumerate().take(columns) {
            max_chars[index] = max_chars[index].max(display_cell_len(cell));
        }
        for row in self.rows.iter().take(CSV_PREVIEW_WIDTH_SAMPLE_ROWS) {
            for (index, cell) in row.iter().enumerate().take(columns) {
                max_chars[index] = max_chars[index].max(display_cell_len(cell));
            }
        }
        max_chars
            .into_iter()
            .map(|chars| {
                let width = chars as f32 * CSV_PREVIEW_CHAR_WIDTH + CSV_PREVIEW_CELL_PADDING;
                width.clamp(CSV_PREVIEW_MIN_COL_WIDTH, CSV_PREVIEW_MAX_COL_WIDTH)
            })
            .collect()
    }
}

/// Length of a cell after newlines/tabs are flattened for single-line display.
fn display_cell_len(cell: &str) -> usize {
    cell.chars().count().min(512)
}

/// Flattens control whitespace so a cell stays on one line inside a table row.
fn display_cell(cell: &str) -> String {
    cell.chars()
        .map(|ch| match ch {
            '\r' | '\n' | '\t' => ' ',
            _ => ch,
        })
        .collect()
}

/// Events raised by [`BucketPanel`] so the workspace can drop its tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BucketPanelEvent {
    /// The panel left the dock; the tab for this connection can be forgotten.
    Closed(Uuid),
    /// The persisted state of the panel changed and should be saved.
    SessionChanged,
}

/// What the preview pane shows for the selected object.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Preview {
    /// UTF-8 text body with an optional detected syntax language.
    Text {
        /// Preview body, pretty-printed when it is JSON.
        text: String,
        /// Detected highlight language, if any.
        language: Option<&'static str>,
        /// Parsed CSV / TSV table when the object is a delimited file with at least two columns.
        table: Option<DelimitedTable>,
        /// Whether the user switched a delimited preview to raw text.
        raw_view: bool,
    },
    /// Body that is not valid UTF-8.
    Binary {
        /// Full size reported by the server.
        size: u64,
        /// Whether the preview stopped at [`PREVIEW_LIMIT`].
        truncated: bool,
    },
    /// Native in-app PDF preview.
    Pdf {
        /// Raw PDF bytes, capped at [`MAX_MEDIA_PREVIEW_BYTES`].
        bytes: Arc<Vec<u8>>,
        /// Zero-based index of the page currently shown.
        page_index: usize,
        /// Zero-based index of the page most recently requested for rendering.
        requested_page: usize,
        /// Total number of pages once the document has been parsed.
        page_count: Option<usize>,
        /// PNG-rendered current page.
        image: Option<Arc<gpui_kit::Image>>,
        /// Pixel width of the rendered page.
        width: u32,
        /// Pixel height of the rendered page.
        height: u32,
        /// Whether a page is currently being rasterized.
        rendering: bool,
        /// Last rendering error, if any.
        error: Option<String>,
    },
    /// PDF object that exceeded the preview size limit.
    PdfTooLarge,
    /// Native in-app image preview.
    Image {
        /// Decoded image source shared with the GPUI image element.
        image: Arc<gpui_kit::Image>,
        /// Short label of the detected image format (for example `PNG`).
        format_label: String,
        /// Size of the image in bytes.
        byte_len: usize,
    },
    /// Image object that exceeded the preview size limit.
    ImageTooLarge,
    /// The download failed.
    Error(String),
}

/// Active click-and-drag pan gesture in a zoomed image or PDF preview.
#[derive(Debug, Clone, Copy)]
struct PreviewPanDrag {
    /// Pointer position of the previous drag update.
    last_position: Point<Pixels>,
}

/// Zoom mode for the PDF and image preview pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreviewZoom {
    /// Fit the preview to the available pane width.
    Fit,
    /// Display at an explicit zoom percentage.
    Percent(u16),
}

impl PreviewZoom {
    /// Next larger zoom preset, or the current value at the maximum.
    fn zoom_in(self) -> Self {
        match self {
            Self::Fit => Self::Percent(100),
            Self::Percent(current) => Self::Percent(
                PREVIEW_ZOOM_STEPS
                    .iter()
                    .copied()
                    .find(|step| *step > current)
                    .unwrap_or(current),
            ),
        }
    }

    /// Next smaller zoom preset, returning to [`PreviewZoom::Fit`] below the minimum.
    fn zoom_out(self) -> Self {
        match self {
            Self::Fit => Self::Fit,
            Self::Percent(current) => PREVIEW_ZOOM_STEPS
                .iter()
                .copied()
                .rev()
                .find(|step| *step < current)
                .map(Self::Percent)
                .unwrap_or(Self::Fit),
        }
    }

    /// Label shown on the zoom reset button.
    fn label(self) -> String {
        match self {
            Self::Fit => "Fit".to_string(),
            Self::Percent(percent) => format!("{percent}%"),
        }
    }

    /// Pixel width for zoomed content, or `None` to fill the pane in [`PreviewZoom::Fit`].
    fn width_px(self) -> Option<Pixels> {
        match self {
            Self::Fit => None,
            Self::Percent(percent) => Some(px(PREVIEW_ZOOM_BASE_WIDTH * percent as f32 / 100.0)),
        }
    }

    /// Rasterization scale passed to the PDF renderer for crisp zoomed output.
    fn pdf_render_scale(self) -> f32 {
        match self {
            Self::Fit => pdf_preview::DEFAULT_PDF_SCALE,
            Self::Percent(percent) => pdf_preview::DEFAULT_PDF_SCALE * percent as f32 / 100.0,
        }
    }
}

/// A dockable bucket browser bound to one connection profile.
pub struct BucketPanel {
    profile: ConnectionProfile,
    read_only: bool,
    missing: bool,
    profiles: Entity<ProfilesModel>,
    connections: Entity<ConnectionManager>,
    focus_handle: FocusHandle,
    filter_input: Entity<InputState>,

    buckets: Vec<String>,
    bucket: String,
    prefix: String,

    entries: Vec<ObjectEntry>,
    cursor: Option<String>,
    listing: bool,
    selected: Option<String>,

    preview: Option<Preview>,
    preview_loading: bool,
    preview_seq: u64,
    preview_content_type: Option<String>,
    preview_zoom: PreviewZoom,
    preview_expanded: bool,
    /// Persistent scroll state of the image/PDF preview viewport.
    preview_scroll: ScrollHandle,
    /// Active pan drag of the zoomed preview viewport, if any.
    preview_pan: Option<PreviewPanDrag>,
    pdf_render_seq: u64,
    transferring: bool,

    status: Option<StatusMessage>,
    generation: u64,
    scroll: UniformListScrollHandle,
    buckets_task: Option<Task<()>>,
    list_task: Option<Task<()>>,
    preview_task: Option<Task<()>>,
    transfer_task: Option<Task<()>>,
    needs_connect: bool,
    _subscriptions: Vec<Subscription>,
}

impl BucketPanel {
    /// Builds the panel state and leases the connection without touching the network.
    fn build(
        profile: ConnectionProfile,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let bucket = profile.database.clone().unwrap_or_default();
        let filter_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Filter folders & files...")
                .clean_on_escape()
        });

        let mut this = Self {
            read_only: profile.read_only,
            profile,
            missing: false,
            profiles,
            connections: connections.clone(),
            focus_handle: cx.focus_handle(),
            filter_input,
            buckets: Vec::new(),
            bucket,
            prefix: String::new(),
            entries: Vec::new(),
            cursor: None,
            listing: false,
            selected: None,
            preview: None,
            preview_loading: false,
            preview_seq: 0,
            preview_content_type: None,
            preview_zoom: PreviewZoom::Fit,
            preview_expanded: false,
            preview_scroll: ScrollHandle::new(),
            preview_pan: None,
            pdf_render_seq: 0,
            transferring: false,
            status: None,
            generation: 0,
            scroll: UniformListScrollHandle::new(),
            buckets_task: None,
            list_task: None,
            preview_task: None,
            transfer_task: None,
            needs_connect: false,
            _subscriptions: Vec::new(),
        };
        this.subscribe(window, cx);
        let id = this.profile.id;
        connections.update(cx, |manager, _| manager.add_lease(id));
        this
    }

    /// Opens the shared session and loads the bucket list.
    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.profile.id;
        self.connections
            .update(cx, |manager, cx| manager.ensure_connected(id, cx));
        self.load_buckets(window, cx);
    }

    /// Builds the panel and leases the connection from `connections`.
    pub fn new(
        profile: ConnectionProfile,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::build(profile, profiles, connections, window, cx);
        this.connect(window, cx);
        this
    }

    /// Builds a lazily restorable panel; the first activation connects it.
    pub fn restored(
        profile: ConnectionProfile,
        profiles: Entity<ProfilesModel>,
        connections: Entity<ConnectionManager>,
        bucket: String,
        prefix: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::build(profile, profiles, connections, window, cx);
        this.bucket = bucket;
        this.prefix = prefix;
        this.needs_connect = true;
        this
    }

    /// Persisted session description of this panel.
    pub fn saved_tab(&self, _cx: &App) -> SavedTab {
        SavedTab::Bucket {
            connection_id: self.profile.id,
            bucket: self.bucket.clone(),
            prefix: self.prefix.clone(),
        }
    }

    /// The profile this panel is bound to.
    pub fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }

    /// Focus context for the AI Copilot.
    pub fn agent_focus(&self) -> AgentFocus {
        AgentFocus::Object {
            connection: self.profile.id,
            bucket: (!self.bucket.trim().is_empty()).then(|| self.bucket.clone()),
            key: self.selected.clone(),
        }
    }

    /// Replaces the snapshot shown by the panel after an edit.
    pub fn set_profile(&mut self, profile: ConnectionProfile, cx: &mut Context<Self>) {
        self.read_only = profile.read_only;
        self.profile = profile;
        self.missing = false;
        cx.notify();
    }

    /// Replaces the preview, evicting the decoded asset of the outgoing preview.
    fn set_preview(&mut self, next: Option<Preview>, window: Option<&mut Window>, cx: &mut App) {
        if let Some(previous) = self.preview.take() {
            Self::evict_preview_image(&previous, window, cx);
        }
        self.preview = next;
    }

    /// Removes the decoded assets held by `preview` from GPUI's asset cache.
    fn evict_preview_image(preview: &Preview, window: Option<&mut Window>, cx: &mut App) {
        match preview {
            Preview::Image { image, .. } => Self::evict_image(image, window, cx),
            Preview::Pdf {
                image: Some(image), ..
            } => Self::evict_image(image, window, cx),
            _ => {}
        }
    }

    /// Removes one decoded image from GPUI's asset cache so its texture can be reaped.
    fn evict_image(image: &Arc<gpui_kit::Image>, _window: Option<&mut Window>, cx: &mut App) {
        image.clone().remove_asset(cx);
    }

    /// Returns the scroll position of the zoomed preview viewport to its origin.
    fn reset_preview_scroll(&mut self) {
        self.preview_scroll.set_offset(point(px(0.), px(0.)));
        self.preview_pan = None;
    }

    /// Marks the panel as pointing at a profile that no longer exists.
    pub fn mark_missing(&mut self, cx: &mut Context<Self>) {
        self.missing = true;
        self.stop_tasks();
        self.entries.clear();
        self.selected = None;
        self.preview_seq = self.preview_seq.wrapping_add(1);
        self.set_preview(None, None, cx);
        self.preview_content_type = None;
        self.preview_expanded = false;
        self.preview_zoom = PreviewZoom::Fit;
        self.reset_preview_scroll();
        self.status = None;
        cx.notify();
    }

    /// Switches to `bucket` and lists its root prefix.
    pub fn focus_bucket(&mut self, bucket: String, window: &mut Window, cx: &mut Context<Self>) {
        let changed = self.bucket != bucket;
        self.bucket = bucket;
        if changed {
            self.clear_filter(window, cx);
            self.prefix.clear();
            self.entries.clear();
            self.selected = None;
            self.preview_seq = self.preview_seq.wrapping_add(1);
            self.set_preview(None, Some(&mut *window), cx);
            self.preview_loading = false;
            self.preview_content_type = None;
            self.preview_expanded = false;
            self.preview_zoom = PreviewZoom::Fit;
            self.reset_preview_scroll();
        }
        self.list_objects(true, window, cx);
        cx.emit(BucketPanelEvent::SessionChanged);
    }

    fn subscribe(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let filter_input = self.filter_input.clone();
        self._subscriptions.push(cx.subscribe_in(
            &filter_input,
            window,
            |_this, _, event: &InputEvent, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            },
        ));

        let connections = self.connections.clone();
        self._subscriptions.push(cx.subscribe_in(
            &connections,
            window,
            |this, _, event: &ConnectionEvent, window, cx| {
                let ConnectionEvent::StateChanged(id) = event else {
                    return;
                };
                if *id != this.profile.id {
                    return;
                }
                match this.connections.read(cx).status(*id) {
                    ConnectionStatus::Ready => this.load_buckets(window, cx),
                    ConnectionStatus::Failed(message) => {
                        this.listing = false;
                        this.set_error(message.clone(), cx);
                    }
                    ConnectionStatus::Idle | ConnectionStatus::Connecting => {}
                }
                cx.notify();
            },
        ));
    }

    fn load_buckets(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(provider) = self.connections.read(cx).objects(self.profile.id) else {
            self.connections.update(cx, |manager, cx| {
                manager.ensure_connected(self.profile.id, cx)
            });
            return;
        };

        self.listing = true;
        let task = runtime::spawn_io(cx, async move { provider.list_buckets().await });
        self.buckets_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(buckets) => {
                    this.buckets = buckets;
                    let previous_bucket = this.bucket.clone();
                    let previous_prefix = this.prefix.clone();
                    if !this.buckets.contains(&this.bucket)
                        && let Some(first) = this.buckets.first().cloned()
                    {
                        this.bucket = first;
                        this.clear_filter(window, cx);
                        this.prefix.clear();
                        this.entries.clear();
                        this.selected = None;
                        this.preview_seq = this.preview_seq.wrapping_add(1);
                        this.set_preview(None, Some(&mut *window), cx);
                        this.preview_loading = false;
                        this.preview_content_type = None;
                        this.preview_expanded = false;
                        this.preview_zoom = PreviewZoom::Fit;
                        this.reset_preview_scroll();
                    }
                    let changed = this.bucket != previous_bucket || this.prefix != previous_prefix;
                    this.list_objects(true, window, cx);
                    if changed {
                        cx.emit(BucketPanelEvent::SessionChanged);
                    }
                }
                Err(err) => {
                    this.listing = false;
                    this.set_error(format!("Could not list buckets: {err}"), cx);
                }
            });
        }));
    }

    /// Lists the current prefix, from the start or from the stored cursor.
    fn list_objects(&mut self, reset: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.missing || self.bucket.is_empty() {
            return;
        }
        if !reset && (self.listing || self.cursor.is_none()) {
            return;
        }
        let Some(provider) = self.connections.read(cx).objects(self.profile.id) else {
            self.connections.update(cx, |manager, cx| {
                manager.ensure_connected(self.profile.id, cx)
            });
            return;
        };

        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let bucket = self.bucket.clone();
        let prefix = self.prefix.clone();
        let cursor = if reset { None } else { self.cursor.clone() };
        if reset {
            self.entries.clear();
            self.cursor = None;
        }
        self.listing = true;
        self.status = None;
        cx.notify();

        let task = runtime::spawn_io(cx, async move {
            provider
                .list_objects(&bucket, Some(&prefix), cursor.as_deref(), LIST_PAGE)
                .await
        });
        self.list_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                if this.generation != generation {
                    return;
                }
                this.listing = false;
                match result {
                    Ok((mut entries, cursor)) => {
                        entries.sort_by(|left, right| {
                            right
                                .is_prefix
                                .cmp(&left.is_prefix)
                                .then_with(|| left.key.cmp(&right.key))
                        });
                        if reset {
                            this.entries = entries;
                        } else {
                            this.entries.extend(entries);
                        }
                        this.cursor = cursor;
                    }
                    Err(err) => this.set_error(format!("Could not list objects: {err}"), cx),
                }
                cx.notify();
            });
        }));
    }

    fn navigate(&mut self, prefix: String, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_filter(window, cx);
        self.prefix = prefix;
        self.selected = None;
        self.preview_seq = self.preview_seq.wrapping_add(1);
        self.set_preview(None, Some(&mut *window), cx);
        self.preview_loading = false;
        self.preview_content_type = None;
        self.preview_zoom = PreviewZoom::Fit;
        self.preview_expanded = false;
        self.reset_preview_scroll();
        self.list_objects(true, window, cx);
        cx.emit(BucketPanelEvent::SessionChanged);
    }

    fn select_object(&mut self, key: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected.as_deref() != Some(key.as_str()) {
            self.preview_zoom = PreviewZoom::Fit;
        }
        self.reset_preview_scroll();
        self.selected = Some(key);
        self.preview_seq = self.preview_seq.wrapping_add(1);
        self.set_preview(None, Some(&mut *window), cx);
        self.preview_loading = false;
        self.preview_content_type = None;
        self.load_preview(window, cx);
        cx.emit(BucketPanelEvent::SessionChanged);
    }

    fn load_preview(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.selected.clone() else {
            return;
        };
        let Some(provider) = self.connections.read(cx).objects(self.profile.id) else {
            return;
        };
        let bucket = self.bucket.clone();
        let preview_seq = self.preview_seq;
        let preview_limit =
            if pdf_preview::is_pdf(&key, None, &[]) || image_format_for(&key, None).is_some() {
                MAX_MEDIA_PREVIEW_BYTES
            } else {
                PREVIEW_LIMIT
            };
        let task_key = key.clone();
        self.preview_loading = true;
        cx.notify();

        let task = runtime::spawn_io(cx, async move {
            provider
                .get_object(&bucket, &key, Some(preview_limit))
                .await
        });
        self.preview_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.preview_seq != preview_seq
                    || this.selected.as_deref() != Some(task_key.as_str())
                {
                    return;
                }
                this.preview_loading = false;
                match result {
                    Ok(data) => this.apply_preview(&task_key, data, window, cx),
                    Err(err) => {
                        this.set_preview(
                            Some(Preview::Error(err.to_string())),
                            Some(&mut *window),
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        }));
    }

    fn apply_preview(
        &mut self,
        key: &str,
        data: ObjectData,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_pdf = pdf_preview::is_pdf(key, data.content_type.as_deref(), &data.bytes);
        self.preview_content_type = data.content_type.clone();
        if is_pdf {
            if data.truncated {
                self.set_preview(Some(Preview::PdfTooLarge), Some(&mut *window), cx);
            } else {
                self.set_preview(
                    Some(Preview::Pdf {
                        bytes: Arc::new(data.bytes),
                        page_index: 0,
                        requested_page: 0,
                        page_count: None,
                        image: None,
                        width: 0,
                        height: 0,
                        rendering: true,
                        error: None,
                    }),
                    Some(&mut *window),
                    cx,
                );
                self.render_pdf_page(0, window, cx);
            }
            return;
        }
        if let Some(format) = image_format_for(key, data.content_type.as_deref()) {
            if data.truncated {
                self.set_preview(Some(Preview::ImageTooLarge), Some(&mut *window), cx);
            } else {
                let format_label = format.extension().to_ascii_uppercase();
                let byte_len = data.bytes.len();
                self.set_preview(
                    Some(Preview::Image {
                        image: Arc::new(gpui_kit::Image::from_bytes(format, data.bytes)),
                        format_label,
                        byte_len,
                    }),
                    Some(&mut *window),
                    cx,
                );
            }
            return;
        }
        self.set_preview(
            Some(preview_from_parts(Some(key), data)),
            Some(&mut *window),
            cx,
        );
    }

    /// Starts rasterizing one page of the selected PDF on a blocking worker thread.
    fn render_pdf_page(&mut self, page_index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Preview::Pdf { bytes, .. }) = self.preview.as_ref() else {
            return;
        };
        let bytes = bytes.clone();
        let page_changed = matches!(
            self.preview.as_ref(),
            Some(Preview::Pdf { requested_page, .. }) if *requested_page != page_index
        );
        if page_changed {
            self.reset_preview_scroll();
        }
        let preview_seq = self.preview_seq;
        let selected = self.selected.clone();
        let scale = self.preview_zoom.pdf_render_scale();
        self.pdf_render_seq = self.pdf_render_seq.wrapping_add(1);
        let render_seq = self.pdf_render_seq;
        if let Some(Preview::Pdf {
            requested_page,
            rendering,
            error,
            ..
        }) = self.preview.as_mut()
        {
            *requested_page = page_index;
            *rendering = true;
            *error = None;
        }
        cx.notify();

        let task = runtime::spawn_blocking_io(cx, move || {
            Ok(pdf_preview::render_pdf_page_scaled(
                bytes, page_index, scale,
            ))
        });
        self.preview_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if this.preview_seq != preview_seq
                    || this.selected != selected
                    || this.pdf_render_seq != render_seq
                {
                    return;
                }
                let mut replaced_image = None;
                {
                    let Some(Preview::Pdf {
                        page_index: current_page,
                        requested_page: current_requested,
                        page_count,
                        image,
                        width,
                        height,
                        rendering,
                        error,
                        ..
                    }) = this.preview.as_mut()
                    else {
                        return;
                    };
                    *rendering = false;
                    match result {
                        Ok(Ok(rendered)) => {
                            *current_page = rendered.page_index;
                            *current_requested = rendered.page_index;
                            *page_count = Some(rendered.page_count);
                            *width = rendered.width;
                            *height = rendered.height;
                            replaced_image = image.replace(Arc::new(gpui_kit::Image::from_bytes(
                                gpui_kit::ImageFormat::Png,
                                rendered.png_bytes,
                            )));
                            *error = None;
                        }
                        Ok(Err(message)) => {
                            *error = Some(message);
                        }
                        Err(err) => {
                            *error = Some(err.to_string());
                        }
                    }
                }
                if let Some(old_image) = replaced_image {
                    Self::evict_image(&old_image, Some(&mut *window), cx);
                }
                cx.notify();
            });
        }));
    }

    /// Uploads the files picked by the user under the current prefix.
    fn upload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only || self.transferring {
            return;
        }
        let Some(provider) = self.connections.read(cx).objects(self.profile.id) else {
            return;
        };
        let bucket = self.bucket.clone();
        let prefix = self.prefix.clone();
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some(SharedString::from("Upload")),
        });

        self.transferring = true;
        cx.notify();
        self.transfer_task = Some(cx.spawn_in(window, async move |this, cx| {
            let paths = match receiver.await {
                Ok(Ok(Some(paths))) => paths,
                Ok(Ok(None)) | Err(_) => {
                    let _ = this.update_in(cx, |this, _window, cx| {
                        this.transferring = false;
                        cx.notify();
                    });
                    return;
                }
                Ok(Err(err)) => {
                    let _ = this.update_in(cx, |this, _window, cx| {
                        this.transferring = false;
                        this.set_error(format!("Could not open the file picker: {err}"), cx);
                    });
                    return;
                }
            };

            let mut uploaded = 0usize;
            let mut failure: Option<String> = None;
            for path in paths {
                let Some(name) = path
                    .file_name()
                    .map(|name| name.to_string_lossy().to_string())
                else {
                    continue;
                };
                let key = format!("{prefix}{name}");
                let Ok(read) = this.update_in(cx, |_, _, cx| {
                    let path = path.clone();
                    runtime::spawn_blocking_io(cx, move || -> CoreResult<Vec<u8>> {
                        let size = std::fs::metadata(&path)?.len();
                        if size > MAX_UPLOAD_BYTES {
                            return Err(CoreError::Provider(format!(
                                "`{}` is {}; uploads larger than 64 MiB are not supported",
                                path.display(),
                                human_bytes(size)
                            )));
                        }
                        Ok(std::fs::read(&path)?)
                    })
                }) else {
                    return;
                };
                let bytes = match read.await {
                    Ok(bytes) => bytes,
                    Err(err) => {
                        failure = Some(err.to_string());
                        break;
                    }
                };
                let Ok(put) = this.update_in(cx, |_, _, cx| {
                    let provider = provider.clone();
                    let bucket = bucket.clone();
                    let key = key.clone();
                    runtime::spawn_io(cx, async move {
                        provider.put_object(&bucket, &key, bytes, None).await
                    })
                }) else {
                    return;
                };
                match put.await {
                    Ok(()) => uploaded += 1,
                    Err(err) => {
                        failure = Some(err.to_string());
                        break;
                    }
                }
            }

            let _ = this.update_in(cx, |this, window, cx| {
                this.transferring = false;
                match failure {
                    Some(error) => this.set_error(format!("Upload failed: {error}"), cx),
                    None => this.report(
                        StatusMessage::success(format!("Uploaded {uploaded} object(s)")),
                        cx,
                    ),
                }
                this.list_objects(true, window, cx);
            });
        }));
    }

    /// Saves the selected object to a path chosen by the user.
    fn download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.transferring {
            return;
        }
        let Some(key) = self.selected.clone() else {
            return;
        };
        if let Some(entry) = self
            .entries
            .iter()
            .find(|entry| !entry.is_prefix && entry.key == key)
            && entry.size > MAX_DOWNLOAD_BYTES
        {
            self.set_error(
                format!(
                    "Cannot download `{}`: object is larger than the {} in-memory download limit",
                    short_key(&key),
                    human_bytes(MAX_DOWNLOAD_BYTES)
                ),
                cx,
            );
            return;
        }
        let Some(provider) = self.connections.read(cx).objects(self.profile.id) else {
            return;
        };
        let bucket = self.bucket.clone();
        let file_name = key.rsplit('/').next().unwrap_or("object").to_string();
        let directory = default_download_dir();
        let receiver = cx.prompt_for_new_path(&directory, Some(&file_name));

        self.transferring = true;
        cx.notify();
        self.transfer_task = Some(cx.spawn_in(window, async move |this, cx| {
            let path = match receiver.await {
                Ok(Ok(Some(path))) => path,
                Ok(Ok(None)) | Err(_) => {
                    let _ = this.update_in(cx, |this, _window, cx| {
                        this.transferring = false;
                        cx.notify();
                    });
                    return;
                }
                Ok(Err(err)) => {
                    let _ = this.update_in(cx, |this, _window, cx| {
                        this.transferring = false;
                        this.set_error(format!("Could not open the file picker: {err}"), cx);
                    });
                    return;
                }
            };

            let Ok(download) = this.update_in(cx, |_, _, cx| {
                let provider = provider.clone();
                let bucket = bucket.clone();
                let key = key.clone();
                runtime::spawn_io(cx, async move {
                    provider
                        .get_object(&bucket, &key, Some(MAX_DOWNLOAD_BYTES))
                        .await
                })
            }) else {
                return;
            };
            let data = match download.await {
                Ok(data) => data,
                Err(err) => {
                    let _ = this.update_in(cx, |this, _window, cx| {
                        this.transferring = false;
                        this.set_error(format!("Download failed: {err}"), cx);
                    });
                    return;
                }
            };
            if data.truncated || data.bytes.len() as u64 > MAX_DOWNLOAD_BYTES {
                let _ = this.update_in(cx, |this, _window, cx| {
                    this.transferring = false;
                    this.set_error(
                        format!(
                            "Cannot download `{}`: object is larger than the {} in-memory \
                             download limit",
                            short_key(&key),
                            human_bytes(MAX_DOWNLOAD_BYTES)
                        ),
                        cx,
                    );
                });
                return;
            }

            let Ok(write) = this.update_in(cx, move |_, _, cx| {
                let path = path.clone();
                let bytes = data.bytes;
                runtime::spawn_blocking_io(cx, move || -> CoreResult<()> {
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::write(&path, bytes)?;
                    Ok(())
                })
            }) else {
                return;
            };

            let outcome = write.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                this.transferring = false;
                match outcome {
                    Ok(()) => this.report(StatusMessage::success(format!("Saved {file_name}")), cx),
                    Err(err) => this.set_error(format!("Could not write the file: {err}"), cx),
                }
            });
        }));
    }

    /// Asks for confirmation before deleting the selected object.
    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.read_only || self.transferring {
            return;
        }
        let Some(key) = self.selected.clone() else {
            return;
        };
        let entity = cx.entity();
        let label = short_key(&key).to_string();
        let bucket = self.bucket.clone();
        window.open_alert_dialog(cx, move |alert, _window, _cx| {
            let entity = entity.clone();
            let key = key.clone();
            let label = label.clone();
            let bucket = bucket.clone();
            alert
                .confirm()
                .title("Delete object")
                .description(format!(
                    "Permanently delete `{label}`? This cannot be undone."
                ))
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .on_ok(move |_, window, cx| {
                    let key = key.clone();
                    let label = label.clone();
                    let bucket = bucket.clone();
                    entity.update(cx, |this, cx| {
                        this.delete_confirmed(bucket, key, label, window, cx);
                    });
                    true
                })
        });
    }

    /// Deletes one object after the confirmation dialog was accepted.
    fn delete_confirmed(
        &mut self,
        bucket: String,
        key: String,
        label: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only || self.transferring {
            return;
        }
        let Some(provider) = self.connections.read(cx).objects(self.profile.id) else {
            return;
        };
        let generation = self.generation;
        let delete_key = key.clone();

        self.transferring = true;
        cx.notify();
        let task = runtime::spawn_io(cx, async move {
            provider.delete_object(&bucket, &delete_key).await
        });
        self.transfer_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.transferring = false;
                if this.generation != generation {
                    cx.notify();
                    return;
                }
                match result {
                    Ok(()) => {
                        this.report(StatusMessage::success(format!("Deleted {label}")), cx);
                        if this.selected.as_deref() == Some(key.as_str()) {
                            this.selected = None;
                            this.preview_seq = this.preview_seq.wrapping_add(1);
                            this.set_preview(None, Some(&mut *window), cx);
                            this.preview_loading = false;
                            this.preview_content_type = None;
                            this.preview_expanded = false;
                            this.preview_zoom = PreviewZoom::Fit;
                            this.reset_preview_scroll();
                        }
                        this.list_objects(true, window, cx);
                    }
                    Err(err) => this.set_error(format!("Could not delete the object: {err}"), cx),
                }
            });
        }));
    }

    fn report(&mut self, message: StatusMessage, cx: &mut Context<Self>) {
        self.profiles.update(cx, |model, cx| {
            model.set_status(message.clone(), cx);
        });
        self.status = Some(message);
        cx.notify();
    }

    fn set_error(&mut self, message: String, cx: &mut Context<Self>) {
        self.report(StatusMessage::error(message), cx);
    }

    fn stop_tasks(&mut self) {
        self.buckets_task = None;
        self.list_task = None;
        self.preview_task = None;
        self.transfer_task = None;
        self.listing = false;
        self.preview_loading = false;
        self.transferring = false;
        self.generation = self.generation.wrapping_add(1);
    }

    fn session_status(&self, cx: &App) -> ConnectionStatus {
        self.connections.read(cx).status(self.profile.id)
    }

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let connected = self.session_status(cx) == ConnectionStatus::Ready;
        let has_selection = self.selected.is_some();

        let crumbs = split_prefix_breadcrumbs(&self.prefix);
        let at_root = self.prefix.is_empty();
        let mut breadcrumbs = h_flex()
            .id("bucket-breadcrumbs")
            .debug_selector(|| "bucket-breadcrumbs".to_string())
            .h_full()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .gap_1()
            .items_center()
            .text_color(theme.muted_foreground);
        let root = short_key(&self.bucket).to_string();
        breadcrumbs = breadcrumbs.child(
            div()
                .id("bucket-crumb-root")
                .debug_selector(|| "bucket-crumb-root".to_string())
                .flex()
                .h_full()
                .items_center()
                .flex_shrink_0()
                .max_w(px(140.))
                .truncate()
                .text_xs()
                .text_color(if at_root {
                    theme.foreground
                } else {
                    theme.muted_foreground
                })
                .when(at_root, |this| this.font_medium())
                .cursor_pointer()
                .hover(|this| this.text_color(theme.foreground))
                .child(root)
                .on_click(cx.listener(|this, _, window, cx| {
                    this.navigate(String::new(), window, cx);
                })),
        );
        let total = crumbs.len();
        for (index, (label, full)) in crumbs.into_iter().enumerate() {
            let is_last = index + 1 == total;
            let selector = format!("bucket-crumb-{index}");
            let mut crumb = div()
                .id(("bucket-crumb", index))
                .debug_selector(move || selector.clone())
                .flex()
                .h_full()
                .items_center()
                .flex_shrink_0()
                .max_w(px(120.))
                .truncate()
                .text_xs()
                .text_color(if is_last {
                    theme.foreground
                } else {
                    theme.muted_foreground
                })
                .child(label);
            if is_last {
                crumb = crumb.font_medium();
            } else {
                crumb = crumb
                    .cursor_pointer()
                    .hover(|this| this.text_color(theme.foreground))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.navigate(full.clone(), window, cx);
                    }));
            }
            breadcrumbs = breadcrumbs
                .child(
                    div()
                        .flex()
                        .h_full()
                        .items_center()
                        .flex_shrink_0()
                        .text_xs()
                        .text_color(theme.muted_foreground.opacity(0.6))
                        .child("/"),
                )
                .child(crumb);
        }

        let toolbar_bg = self
            .profile
            .color
            .map(|color| connection_color::toolbar_tint(color, theme.is_dark()))
            .unwrap_or_else(|| theme.secondary.opacity(0.5));

        h_flex()
            .id("bucket-toolbar")
            .debug_selector(|| "bucket-toolbar".to_string())
            .h(TOOLBAR_HEIGHT)
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .overflow_hidden()
            .px_2()
            .gap_2()
            .items_center()
            .bg(toolbar_bg)
            .border_b_1()
            .border_color(theme.border)
            .child(
                Button::new("bucket-up")
                    .ghost()
                    .small()
                    .icon(Lucide::ArrowUp)
                    .debug_selector(|| "bucket-up".to_string())
                    .accessibility_label("Parent folder")
                    .tooltip("Parent folder (Backspace)")
                    .disabled(self.prefix.is_empty() || !connected)
                    .on_click(cx.listener(|this, _, window, cx| {
                        let parent = parent_prefix(&this.prefix);
                        this.navigate(parent, window, cx);
                    })),
            )
            .child(div().w(px(1.)).h(px(18.)).bg(theme.border).flex_shrink_0())
            .child(breadcrumbs)
            .child(
                Button::new("bucket-refresh")
                    .ghost()
                    .small()
                    .icon(IconName::RefreshCw)
                    .accessibility_label("Refresh")
                    .tooltip("Reload the current prefix")
                    .loading(self.listing)
                    .disabled(!connected)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.list_objects(true, window, cx)),
                    ),
            )
            .child(
                Button::new("bucket-upload")
                    .ghost()
                    .small()
                    .icon(Lucide::Upload)
                    .label("Upload")
                    .disabled(self.read_only || !connected || self.transferring)
                    .tooltip("Upload files into the current prefix")
                    .on_click(cx.listener(|this, _, window, cx| this.upload(window, cx))),
            )
            .child(
                Button::new("bucket-download")
                    .ghost()
                    .small()
                    .icon(Lucide::Download)
                    .label("Download")
                    .disabled(!has_selection || self.transferring)
                    .tooltip("Save the selected object to disk")
                    .on_click(cx.listener(|this, _, window, cx| this.download(window, cx))),
            )
            .child(
                Button::new("bucket-delete")
                    .ghost()
                    .small()
                    .icon(Lucide::Trash)
                    .label("Delete")
                    .disabled(self.read_only || !has_selection || self.transferring)
                    .tooltip("Delete the selected object")
                    .on_click(cx.listener(|this, _, window, cx| this.delete(window, cx))),
            )
            .when(self.read_only, |this| {
                this.child(Tag::danger().small().child("READ-ONLY"))
            })
            .into_any_element()
    }

    /// Clears the filter input and notifies the panel.
    fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.filter_input.read(cx).value().is_empty() {
            return;
        }
        self.filter_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    /// Trimmed text currently entered in the filter input.
    fn filter_query(&self, cx: &App) -> String {
        self.filter_input.read(cx).value().trim().to_string()
    }

    /// Entries that match `query`, preserving the listing order.
    fn visible_entries(&self, query: &str) -> Vec<ObjectEntry> {
        if query.trim().is_empty() {
            return self.entries.clone();
        }
        self.entries
            .iter()
            .filter(|entry| matches_bucket_filter(short_key(&entry.key), &entry.key, query))
            .cloned()
            .collect()
    }

    fn render_filter(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let query = self.filter_query(cx);
        let filter_active = !query.is_empty();
        let match_count = if filter_active {
            self.entries
                .iter()
                .filter(|entry| matches_bucket_filter(short_key(&entry.key), &entry.key, &query))
                .count()
        } else {
            0
        };
        let total = self.entries.len();

        let mut bar = v_flex()
            .id("bucket-filter-bar")
            .debug_selector(|| "bucket-filter-bar".to_string())
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .gap_1()
            .px_2()
            .py_1p5()
            .border_b_1()
            .border_color(theme.border)
            .child(
                Input::new(&self.filter_input)
                    .small()
                    .h(px(28.))
                    .w_full()
                    .cleanable(true)
                    .aria_label("Filter folders and files")
                    .prefix(
                        Icon::from(Lucide::Search)
                            .xsmall()
                            .text_color(theme.muted_foreground),
                    ),
            );
        if filter_active {
            bar = bar.child(
                h_flex()
                    .id("bucket-filter-meta")
                    .debug_selector(|| "bucket-filter-meta".to_string())
                    .w_full()
                    .min_w_0()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .id("bucket-filter-count")
                            .debug_selector(|| "bucket-filter-count".to_string())
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{match_count} / {total}")),
                    ),
            );
        }
        bar.into_any_element()
    }

    fn render_entries(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let has_parent = !self.prefix.is_empty();
        let query = self.filter_query(cx);
        let filter_active = !query.is_empty();
        let visible_entries = self.visible_entries(&query);

        if self.entries.is_empty() && !has_parent && (self.listing || !filter_active) {
            return v_flex()
                .id("bucket-empty")
                .debug_selector(|| "bucket-empty".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .when(self.listing, |this| this.child(Spinner::new().small()))
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(if self.listing {
                            "Listing objects…".to_string()
                        } else {
                            "This prefix is empty.".to_string()
                        }),
                )
                .into_any_element();
        }

        if filter_active && visible_entries.is_empty() {
            let entity = cx.entity().downgrade();
            let mut container = v_flex()
                .id("bucket-filter-empty-container")
                .size_full()
                .min_h_0()
                .w_full();
            if has_parent {
                container = container.child(render_parent_folder_row(theme.clone(), entity));
            }
            return container
                .child(
                    v_flex()
                        .id("bucket-empty-filter")
                        .debug_selector(|| "bucket-empty-filter".to_string())
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .px_4()
                        .child(
                            Icon::from(Lucide::Search)
                                .small()
                                .text_color(theme.muted_foreground),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .text_center()
                                .child(format!("No folders or files match '{query}'")),
                        )
                        .child(
                            Button::new("bucket-clear-filter")
                                .ghost()
                                .xsmall()
                                .label("Clear filter")
                                .debug_selector(|| "bucket-clear-filter".to_string())
                                .accessibility_label("Clear filter")
                                .tooltip("Clear filter")
                                .on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.clear_filter(window, cx)
                                    }),
                                ),
                        ),
                )
                .into_any_element();
        }

        let entries = Rc::new(visible_entries);
        let selected = self.selected.clone();
        let entity = cx.entity().downgrade();
        let item_count = entries.len() + usize::from(has_parent);
        uniform_list("bucket-rows", item_count, move |range, _window, cx| {
            range
                .map(|index| {
                    let theme = cx.theme().clone();
                    if has_parent && index == 0 {
                        return render_parent_folder_row(theme, entity.clone());
                    }

                    let entry_index = index - usize::from(has_parent);
                    let entry = entries[entry_index].clone();
                    let is_selected = selected.as_deref() == Some(entry.key.as_str());
                    let label = if entry.is_prefix {
                        format!("{}/", short_key(&entry.key))
                    } else {
                        short_key(&entry.key).to_string()
                    };
                    let icon = if entry.is_prefix {
                        Lucide::Folder
                    } else {
                        Lucide::File
                    };
                    let row_selector = format!("bucket-row-{index}");
                    let mut row = h_flex()
                        .id(("bucket-row", index))
                        .debug_selector(move || row_selector.clone())
                        .role(Role::ListItem)
                        .aria_label(label.clone())
                        .h(ROW_HEIGHT)
                        .w_full()
                        .min_w_0()
                        .px_2()
                        .gap_2()
                        .items_center()
                        .text_xs()
                        .cursor_pointer()
                        .when(is_selected, |this| this.bg(theme.list_active))
                        .when(!is_selected, |this| {
                            this.hover(|this| this.bg(theme.list_hover))
                        })
                        .child(Icon::from(icon).xsmall().text_color(if entry.is_prefix {
                            theme.warning
                        } else {
                            theme.muted_foreground
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .whitespace_nowrap()
                                .child(label),
                        )
                        .when(!entry.is_prefix, |this| {
                            this.child(
                                div()
                                    .flex_shrink_0()
                                    .text_color(theme.muted_foreground)
                                    .child(human_bytes(entry.size)),
                            )
                            .when_some(
                                entry.modified.clone(),
                                |this, modified| {
                                    this.child(
                                        div()
                                            .flex_shrink_0()
                                            .max_w(px(140.))
                                            .truncate()
                                            .text_color(theme.muted_foreground)
                                            .child(modified),
                                    )
                                },
                            )
                        });

                    let key = entry.key.clone();
                    let is_prefix = entry.is_prefix;
                    let entity = entity.clone();
                    row = row.on_click(move |_, window, cx| {
                        let key = key.clone();
                        let _ = entity.update(cx, |this, cx| {
                            if is_prefix {
                                this.navigate(key, window, cx);
                            } else {
                                this.select_object(key, window, cx);
                            }
                        });
                    });
                    row.into_any_element()
                })
                .collect::<Vec<_>>()
        })
        .track_scroll(&self.scroll)
        .size_full()
        .into_any_element()
    }

    /// Renders a scrollable image or PDF preview viewport with both scrollbars and drag panning.
    #[allow(clippy::too_many_arguments)]
    fn render_media_viewport(
        &self,
        viewport_id: &'static str,
        viewport_selector: &'static str,
        body_id: &'static str,
        body_selector: &'static str,
        zoomed: bool,
        content: AnyElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let scroll = self.preview_scroll.clone();
        let panning = self.preview_pan.is_some();
        let entity = cx.entity().downgrade();
        let pan_canvas = canvas(
            |_, _, _| {},
            move |_, _, window, _cx| {
                let move_entity = entity.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if !phase.capture() {
                        return;
                    }
                    let pressed = event.pressed_button == Some(MouseButton::Left);
                    let mut consumed = false;
                    let _ = move_entity.update(cx, |this, cx| {
                        let Some(drag) = this.preview_pan.as_mut() else {
                            return;
                        };
                        consumed = true;
                        if !pressed {
                            this.preview_pan = None;
                            cx.notify();
                            return;
                        }
                        let delta = event.position - drag.last_position;
                        drag.last_position = event.position;
                        let current = this.preview_scroll.offset();
                        let max = this.preview_scroll.max_offset();
                        let next = point(
                            (current.x + delta.x).clamp(-max.x, px(0.)),
                            (current.y + delta.y).clamp(-max.y, px(0.)),
                        );
                        if next != current {
                            this.preview_scroll.set_offset(next);
                            cx.notify();
                        }
                    });
                    if consumed {
                        cx.stop_propagation();
                    }
                });
                let up_entity = entity;
                window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                    if !phase.capture() || event.button != MouseButton::Left {
                        return;
                    }
                    let mut consumed = false;
                    let _ = up_entity.update(cx, |this, cx| {
                        if this.preview_pan.take().is_some() {
                            consumed = true;
                            cx.notify();
                        }
                    });
                    if consumed {
                        cx.stop_propagation();
                    }
                });
            },
        );
        let mut scroll_area = div()
            .id(body_id)
            .test_support()
            .debug_selector(move || body_selector.to_string())
            .size_full()
            .min_h_0()
            .min_w_0()
            .track_scroll(&scroll);
        if zoomed {
            scroll_area = scroll_area
                .flex()
                .flex_row()
                .items_start()
                .overflow_scroll()
                .p_3()
                .cursor_grab()
                .when(panning, |this| this.cursor_grabbing())
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, event: &MouseDownEvent, _window, cx| {
                        let bounds = this.preview_scroll.bounds();
                        let has_bounds = bounds.size.width > px(0.) && bounds.size.height > px(0.);
                        let max = this.preview_scroll.max_offset();
                        let on_vertical_track = has_bounds
                            && max.y > px(0.)
                            && bounds.right() - event.position.x <= px(16.);
                        let on_horizontal_track = has_bounds
                            && max.x > px(0.)
                            && bounds.bottom() - event.position.y <= px(16.);
                        if on_vertical_track || on_horizontal_track {
                            return;
                        }
                        this.preview_pan = Some(PreviewPanDrag {
                            last_position: event.position,
                        });
                        cx.notify();
                    }),
                )
                .child(content);
        } else {
            scroll_area = scroll_area
                .flex()
                .flex_col()
                .items_center()
                .overflow_y_scroll()
                .overflow_x_hidden()
                .p_3()
                .child(content);
        }
        div()
            .id(viewport_id)
            .debug_selector(move || viewport_selector.to_string())
            .relative()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .overflow_hidden()
            .child(pan_canvas.absolute().inset_0())
            .child(scroll_area)
            .child(
                Scrollbar::new(&scroll)
                    .id(viewport_id)
                    .axis(ScrollbarAxis::Both)
                    .mode(ScrollbarMode::Always)
                    .viewport_from_layout(),
            )
            .into_any_element()
    }

    fn render_preview(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let Some(key) = self.selected.clone() else {
            return v_flex()
                .id("bucket-preview-empty")
                .debug_selector(|| "bucket-preview-empty".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child("Select an object to preview it"),
                )
                .into_any_element();
        };

        let mut header = h_flex()
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .gap_2()
            .items_center()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .whitespace_nowrap()
                    .text_sm()
                    .font_semibold()
                    .child(key.clone()),
            );
        if let Some(content_type) = &self.preview_content_type {
            header = header.child(Tag::secondary().small().child(content_type.clone()));
        }
        if self.preview_loading {
            header = header.child(Spinner::new().xsmall());
        }

        let body: AnyElement = match &self.preview {
            None => v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .child(Spinner::new().small())
                .into_any_element(),
            Some(Preview::Text {
                text,
                language,
                table,
                raw_view,
            }) => {
                let language = *language;
                let expanded = self.preview_expanded;
                if let Some(table) = table {
                    Self::render_delimited_preview(
                        text, language, table, *raw_view, expanded, &theme, cx,
                    )
                } else {
                    let badge = language
                        .map(|lang| {
                            preview_language_badge(lang, &key, self.preview_content_type.as_deref())
                        })
                        .unwrap_or_else(|| "TEXT".to_string());
                    let bar = h_flex()
                        .id("bucket-preview-text-bar")
                        .debug_selector(|| "bucket-preview-text-bar".to_string())
                        .flex_shrink_0()
                        .w_full()
                        .min_w_0()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .px_3()
                        .py_1p5()
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            h_flex()
                                .flex_1()
                                .min_w_0()
                                .items_center()
                                .gap_2()
                                .child(Tag::secondary().small().child(badge)),
                        )
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .items_center()
                                .gap_1()
                                .child(
                                    Button::new("bucket-preview-copy")
                                        .ghost()
                                        .xsmall()
                                        .icon(Lucide::Copy)
                                        .label("Copy")
                                        .debug_selector(|| "bucket-preview-copy".to_string())
                                        .accessibility_label("Copy preview")
                                        .tooltip("Copy preview")
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.copy_preview(cx)),
                                        ),
                                )
                                .child(Self::render_expand_button(expanded, cx)),
                        );
                    let body = Self::render_text_body(text, language, &theme);
                    v_flex()
                        .id("bucket-preview-text-pane")
                        .debug_selector(|| "bucket-preview-text-pane".to_string())
                        .size_full()
                        .min_h_0()
                        .min_w_0()
                        .child(bar)
                        .child(body)
                        .into_any_element()
                }
            }
            Some(Preview::Binary { size, truncated }) => {
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(format!("Binary object ({} bytes)", size)),
                    )
                    .when(*truncated, |this| {
                        this.child(div().text_xs().text_color(theme.muted_foreground).child(
                            format!(
                                "Preview limited to the first {}",
                                human_bytes(PREVIEW_LIMIT)
                            ),
                        ))
                    })
                    .into_any_element()
            }
            Some(Preview::PdfTooLarge) => v_flex()
                .id("bucket-preview-pdf-too-large")
                .debug_selector(|| "bucket-preview-pdf-too-large".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .p_3()
                .child(IconName::TriangleAlert)
                .child(
                    div()
                        .w_full()
                        .max_w(px(420.))
                        .min_w_0()
                        .text_center()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("PDF is larger than 16 MiB — use Download to view it."),
                )
                .into_any_element(),
            Some(Preview::ImageTooLarge) => v_flex()
                .id("bucket-preview-image-too-large")
                .debug_selector(|| "bucket-preview-image-too-large".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .p_3()
                .child(IconName::TriangleAlert)
                .child(
                    div()
                        .w_full()
                        .max_w(px(420.))
                        .min_w_0()
                        .text_center()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Image is larger than 16 MiB — use Download to view it."),
                )
                .into_any_element(),
            Some(Preview::Image {
                image,
                format_label,
                byte_len,
            }) => {
                let image = image.clone();
                let format_label = format_label.clone();
                let byte_len = *byte_len;
                let zoom = self.preview_zoom;
                let expanded = self.preview_expanded;
                let zoom_width = zoom.width_px();
                let controls = Self::render_preview_controls(zoom, expanded, &theme, cx);

                let bar = h_flex()
                    .id("bucket-preview-image-bar")
                    .debug_selector(|| "bucket-preview-image-bar".to_string())
                    .flex_shrink_0()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_1p5()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("{format_label} · {}", human_bytes(byte_len as u64))),
                    )
                    .child(controls);

                let fallback_theme = theme.clone();
                let img = gpui_kit::img(image)
                    .id("bucket-preview-image-element")
                    .debug_selector(|| "bucket-preview-image-element".to_string())
                    .rounded(theme.radius)
                    .with_fallback(move || {
                        v_flex()
                            .id("bucket-preview-image-fallback")
                            .debug_selector(|| "bucket-preview-image-fallback".to_string())
                            .size_full()
                            .min_h(px(160.))
                            .items_center()
                            .justify_center()
                            .px_4()
                            .py_6()
                            .child(
                                div()
                                    .max_w(px(320.))
                                    .text_center()
                                    .text_xs()
                                    .text_color(fallback_theme.muted_foreground)
                                    .child("Could not decode image — use Download."),
                            )
                            .into_any_element()
                    });
                let img = match zoom_width {
                    Some(width) => img.w(width),
                    None => img.w_full(),
                };
                let frame = div()
                    .id("bucket-preview-image-frame")
                    .debug_selector(|| "bucket-preview-image-frame".to_string())
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.secondary.opacity(0.35))
                    .overflow_hidden()
                    .when(zoom_width.is_none(), |this| this.w_full())
                    .when(zoom_width.is_some(), |this| this.flex_none())
                    .child(img);
                let body = self.render_media_viewport(
                    "bucket-preview-image-viewport",
                    "bucket-preview-image-viewport",
                    "bucket-preview-image-body",
                    "bucket-preview-image-body",
                    zoom_width.is_some(),
                    frame.into_any_element(),
                    cx,
                );

                v_flex()
                    .id("bucket-preview-image")
                    .debug_selector(|| "bucket-preview-image".to_string())
                    .size_full()
                    .min_h_0()
                    .min_w_0()
                    .child(bar)
                    .child(body)
                    .into_any_element()
            }
            Some(Preview::Pdf {
                page_index,
                page_count,
                image,
                width,
                height,
                rendering,
                error,
                ..
            }) => {
                let page_index = *page_index;
                let page_count = *page_count;
                let image = image.clone();
                let width = *width;
                let height = *height;
                let rendering = *rendering;
                let error = error.clone();
                let zoom = self.preview_zoom;
                let expanded = self.preview_expanded;
                let zoom_width = zoom.width_px();
                let known_count = page_count.filter(|count| *count > 0);
                let can_go_back = known_count.is_some_and(|_| !rendering && page_index > 0);
                let can_go_forward =
                    known_count.is_some_and(|count| !rendering && page_index + 1 < count);
                let page_label = match known_count {
                    Some(count) => format!("Page {} / {}", page_index + 1, count),
                    None => format!("Page {}", page_index + 1),
                };
                let mut nav_left = h_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        Button::new("bucket-preview-pdf-prev")
                            .ghost()
                            .xsmall()
                            .icon(Lucide::ChevronLeft)
                            .debug_selector(|| "bucket-preview-pdf-prev".to_string())
                            .accessibility_label("Previous page")
                            .tooltip("Previous page")
                            .disabled(!can_go_back)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.render_pdf_page(page_index.saturating_sub(1), window, cx);
                            })),
                    )
                    .child(
                        div()
                            .id("bucket-preview-pdf-page")
                            .debug_selector(|| "bucket-preview-pdf-page".to_string())
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(page_label),
                    )
                    .child(
                        Button::new("bucket-preview-pdf-next")
                            .ghost()
                            .xsmall()
                            .icon(Lucide::ChevronRight)
                            .debug_selector(|| "bucket-preview-pdf-next".to_string())
                            .accessibility_label("Next page")
                            .tooltip("Next page")
                            .disabled(!can_go_forward)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.render_pdf_page(page_index + 1, window, cx);
                            })),
                    );
                if rendering {
                    nav_left = nav_left.child(Spinner::new().xsmall());
                }
                let controls = Self::render_preview_controls(zoom, expanded, &theme, cx);
                let nav = h_flex()
                    .id("bucket-preview-pdf-nav")
                    .debug_selector(|| "bucket-preview-pdf-nav".to_string())
                    .flex_shrink_0()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .py_1p5()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(nav_left)
                    .child(controls);
                let pane = v_flex()
                    .id("bucket-preview-pdf")
                    .debug_selector(|| "bucket-preview-pdf".to_string())
                    .size_full()
                    .min_h_0()
                    .min_w_0()
                    .child(nav);

                let content: AnyElement = if let Some(message) = error {
                    v_flex()
                        .size_full()
                        .min_w_0()
                        .items_center()
                        .justify_center()
                        .child(
                            div()
                                .id("bucket-preview-pdf-error")
                                .debug_selector(|| "bucket-preview-pdf-error".to_string())
                                .w_full()
                                .min_w_0()
                                .text_center()
                                .text_xs()
                                .text_color(theme.danger)
                                .child(message),
                        )
                        .into_any_element()
                } else if let Some(image) = image {
                    let aspect_ratio = if width > 0 && height > 0 {
                        width as f32 / height as f32
                    } else {
                        1.0
                    };
                    div()
                        .id("bucket-preview-pdf-frame")
                        .debug_selector(|| "bucket-preview-pdf-frame".to_string())
                        .when(zoom_width.is_none(), |this| this.w_full())
                        .when(zoom_width.is_some(), |this| this.flex_none())
                        .when_some(zoom_width, |this, width| this.w(width))
                        .when(width > 0 && height > 0, |this| {
                            this.aspect_ratio(aspect_ratio)
                        })
                        .rounded(theme.radius)
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.secondary.opacity(0.25))
                        .overflow_hidden()
                        .child(
                            gpui_kit::img(image)
                                .id("bucket-preview-pdf-image")
                                .debug_selector(|| "bucket-preview-pdf-image".to_string())
                                .size_full(),
                        )
                        .into_any_element()
                } else if rendering {
                    v_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .child(Spinner::new().small())
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Rendering PDF…"),
                        )
                        .into_any_element()
                } else {
                    div().size_full().into_any_element()
                };
                let pdf_body = self.render_media_viewport(
                    "bucket-preview-pdf-viewport",
                    "bucket-preview-pdf-viewport",
                    "bucket-preview-pdf-body",
                    "bucket-preview-pdf-body",
                    zoom_width.is_some(),
                    content,
                    cx,
                );
                pane.child(pdf_body).into_any_element()
            }
            Some(Preview::Error(message)) => v_flex()
                .id("bucket-preview-error")
                .debug_selector(|| "bucket-preview-error".to_string())
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(IconName::TriangleAlert)
                .child(
                    div()
                        .w_full()
                        .max_w(px(420.))
                        .min_w_0()
                        .px_3()
                        .text_center()
                        .text_xs()
                        .text_color(theme.danger)
                        .child(message.clone()),
                )
                .into_any_element(),
        };

        v_flex()
            .id("bucket-preview")
            .debug_selector(|| "bucket-preview".to_string())
            .size_full()
            .min_h_0()
            .min_w_0()
            .overflow_x_hidden()
            .when(!self.preview_expanded, |this| {
                this.border_l_1().border_color(theme.border)
            })
            .child(header)
            .child(div().flex_1().min_h_0().w_full().min_w_0().child(body))
            .into_any_element()
    }

    /// Builds the shared zoom and expand/restore controls for PDF and image previews.
    fn render_preview_controls(
        zoom: PreviewZoom,
        expanded: bool,
        theme: &gpui_kit::component::Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let zoom_out = zoom.zoom_out();
        let zoom_in = zoom.zoom_in();
        h_flex()
            .flex_shrink_0()
            .gap_1()
            .items_center()
            .child(
                Button::new("bucket-preview-zoom-out")
                    .ghost()
                    .xsmall()
                    .icon(Lucide::ZoomOut)
                    .debug_selector(|| "bucket-preview-zoom-out".to_string())
                    .accessibility_label("Zoom out")
                    .tooltip("Zoom out")
                    .disabled(zoom_out == zoom)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_preview_zoom(zoom_out, window, cx);
                    })),
            )
            .child(
                Button::new("bucket-preview-zoom-reset")
                    .ghost()
                    .xsmall()
                    .label(zoom.label())
                    .debug_selector(|| "bucket-preview-zoom-reset".to_string())
                    .accessibility_label("Reset zoom to fit")
                    .tooltip("Reset zoom to fit")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.set_preview_zoom(PreviewZoom::Fit, window, cx);
                    })),
            )
            .child(
                Button::new("bucket-preview-zoom-in")
                    .ghost()
                    .xsmall()
                    .icon(Lucide::ZoomIn)
                    .debug_selector(|| "bucket-preview-zoom-in".to_string())
                    .accessibility_label("Zoom in")
                    .tooltip("Zoom in")
                    .disabled(zoom_in == zoom)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.set_preview_zoom(zoom_in, window, cx);
                    })),
            )
            .child(div().w(px(1.)).h(px(16.)).bg(theme.border).flex_shrink_0())
            .child(Self::render_expand_button(expanded, cx))
    }

    /// Shared expand/restore full-width toggle for every preview type.
    fn render_expand_button(expanded: bool, cx: &mut Context<Self>) -> Button {
        Button::new("bucket-preview-expand")
            .ghost()
            .xsmall()
            .icon(if expanded {
                Lucide::Minimize2
            } else {
                Lucide::Maximize2
            })
            .debug_selector(|| "bucket-preview-expand".to_string())
            .accessibility_label(if expanded {
                "Restore split"
            } else {
                "Expand preview"
            })
            .tooltip(if expanded {
                "Restore split"
            } else {
                "Expand preview"
            })
            .on_click(cx.listener(|this, _, _, cx| this.toggle_preview_expanded(cx)))
    }

    /// Renders the scrollable raw text body shared by plain text and CSV/TSV raw mode.
    fn render_text_body(
        text: &str,
        language: Option<&'static str>,
        theme: &gpui_kit::component::Theme,
    ) -> AnyElement {
        let body = div()
            .id("bucket-preview-text")
            .debug_selector(|| "bucket-preview-text".to_string())
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .overflow_scroll()
            .p_3()
            .font_family(theme.mono_font_family.clone())
            .text_xs();
        match language {
            Some(language) => body
                .child(highlight_text(text, language, theme))
                .into_any_element(),
            None => body.child(text.to_string()).into_any_element(),
        }
    }

    /// Renders the CSV / TSV sub-toolbar and either the parsed table or the raw text body.
    fn render_delimited_preview(
        text: &str,
        language: Option<&'static str>,
        table: &DelimitedTable,
        raw_view: bool,
        expanded: bool,
        theme: &gpui_kit::component::Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let table_active = !raw_view;
        let table_toggle = h_flex()
            .id("bucket-preview-csv-table")
            .debug_selector(|| "bucket-preview-csv-table".to_string())
            .h(px(20.))
            .px(px(6.))
            .items_center()
            .rounded(theme.radius)
            .cursor_pointer()
            .text_xs()
            .when(table_active, |this| {
                this.bg(theme.popover)
                    .text_color(theme.foreground)
                    .font_medium()
            })
            .when(!table_active, |this| {
                this.text_color(theme.muted_foreground)
                    .hover(|this| this.text_color(theme.foreground))
            })
            .on_click(cx.listener(|this, _, _, cx| this.set_delimited_raw_view(false, cx)))
            .child("Table");
        let raw_toggle = h_flex()
            .id("bucket-preview-csv-raw")
            .debug_selector(|| "bucket-preview-csv-raw".to_string())
            .h(px(20.))
            .px(px(6.))
            .items_center()
            .rounded(theme.radius)
            .cursor_pointer()
            .text_xs()
            .when(raw_view, |this| {
                this.bg(theme.popover)
                    .text_color(theme.foreground)
                    .font_medium()
            })
            .when(!raw_view, |this| {
                this.text_color(theme.muted_foreground)
                    .hover(|this| this.text_color(theme.foreground))
            })
            .on_click(cx.listener(|this, _, _, cx| this.set_delimited_raw_view(true, cx)))
            .child("Raw");
        let toggle = h_flex()
            .flex_shrink_0()
            .h(px(22.))
            .p(px(1.))
            .items_center()
            .gap(px(1.))
            .rounded(theme.radius)
            .bg(theme.secondary.opacity(0.6))
            .border_1()
            .border_color(theme.border)
            .child(table_toggle)
            .child(raw_toggle);

        let bar = h_flex()
            .id("bucket-preview-csv-bar")
            .debug_selector(|| "bucket-preview-csv-bar".to_string())
            .flex_shrink_0()
            .w_full()
            .min_w_0()
            .gap_2()
            .items_center()
            .justify_between()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(Tag::secondary().small().child(table.badge()))
                    .child(toggle)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .whitespace_nowrap()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(table.summary_label()),
                    ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .child(
                        Button::new("bucket-preview-copy")
                            .ghost()
                            .xsmall()
                            .icon(Lucide::Copy)
                            .label("Copy")
                            .debug_selector(|| "bucket-preview-copy".to_string())
                            .accessibility_label("Copy preview")
                            .tooltip("Copy preview")
                            .on_click(cx.listener(|this, _, _, cx| this.copy_preview(cx))),
                    )
                    .child(Self::render_expand_button(expanded, cx)),
            );

        let body = if raw_view {
            Self::render_text_body(text, language, theme)
        } else {
            Self::render_delimited_table_body(table, theme)
        };

        v_flex()
            .id("bucket-preview-csv")
            .debug_selector(|| "bucket-preview-csv".to_string())
            .size_full()
            .min_h_0()
            .min_w_0()
            .child(bar)
            .child(body)
            .into_any_element()
    }

    /// Renders the horizontally and vertically scrollable parsed CSV / TSV table grid.
    fn render_delimited_table_body(
        table: &DelimitedTable,
        theme: &gpui_kit::component::Theme,
    ) -> AnyElement {
        let widths = table.column_widths();
        let total_width = px(widths.iter().sum::<f32>().max(1.0));

        let mut header = h_flex()
            .flex_none()
            .w(total_width)
            .h(px(26.))
            .items_center()
            .bg(theme.secondary.opacity(0.55))
            .border_b_1()
            .border_color(theme.border);
        for (cell, width) in table.header.iter().zip(widths.iter()) {
            header = header.child(
                div()
                    .flex_none()
                    .w(px(*width))
                    .h_full()
                    .px_2()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .truncate()
                    .whitespace_nowrap()
                    .text_xs()
                    .font_semibold()
                    .text_color(theme.muted_foreground)
                    .child(display_cell(cell)),
            );
        }

        let mut rows = v_flex().flex_none().w(total_width);
        for (index, row) in table.rows.iter().enumerate() {
            let mut row_el = h_flex()
                .id(("bucket-preview-csv-row", index))
                .debug_selector(move || format!("bucket-preview-csv-row-{index}"))
                .flex_none()
                .w(total_width)
                .h(CSV_PREVIEW_ROW_HEIGHT)
                .items_center()
                .border_b_1()
                .border_color(theme.border.opacity(0.6))
                .when(index % 2 == 1, |this| {
                    this.bg(theme.secondary.opacity(0.16))
                })
                .hover(|this| this.bg(theme.list_hover));
            for (cell, width) in row.iter().zip(widths.iter()) {
                row_el = row_el.child(
                    div()
                        .flex_none()
                        .w(px(*width))
                        .h_full()
                        .px_2()
                        .flex()
                        .items_center()
                        .min_w_0()
                        .truncate()
                        .whitespace_nowrap()
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(display_cell(cell)),
                );
            }
            rows = rows.child(row_el);
        }

        div()
            .id("bucket-preview-csv-table-body")
            .debug_selector(|| "bucket-preview-csv-table-body".to_string())
            .flex_1()
            .min_h_0()
            .min_w_0()
            .w_full()
            .overflow_scroll()
            .font_family(theme.mono_font_family.clone())
            .text_xs()
            .child(
                v_flex()
                    .flex_none()
                    .w(total_width)
                    .child(header)
                    .child(rows),
            )
            .into_any_element()
    }

    fn set_preview_zoom(&mut self, zoom: PreviewZoom, window: &mut Window, cx: &mut Context<Self>) {
        if zoom == PreviewZoom::Fit {
            self.reset_preview_scroll();
        }
        if self.preview_zoom == zoom {
            cx.notify();
            return;
        }
        self.preview_zoom = zoom;
        let page_index = match self.preview.as_ref() {
            Some(Preview::Pdf { requested_page, .. }) => Some(*requested_page),
            _ => None,
        };
        if let Some(page_index) = page_index {
            self.render_pdf_page(page_index, window, cx);
        }
        cx.notify();
    }

    fn toggle_preview_expanded(&mut self, cx: &mut Context<Self>) {
        self.preview_expanded = !self.preview_expanded;
        cx.notify();
    }

    /// Switches a delimited preview between the parsed table and raw text view.
    fn set_delimited_raw_view(&mut self, raw_view: bool, cx: &mut Context<Self>) {
        let Some(Preview::Text {
            table: Some(_),
            raw_view: current,
            ..
        }) = self.preview.as_mut()
        else {
            return;
        };
        if *current == raw_view {
            return;
        }
        *current = raw_view;
        cx.notify();
    }

    /// Copies the visible text preview body to the clipboard.
    fn copy_preview(&mut self, cx: &mut Context<Self>) {
        let Some(Preview::Text { text, .. }) = self.preview.as_ref() else {
            return;
        };
        let text = text.clone();
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.report(StatusMessage::success("Copied preview to clipboard"), cx);
    }

    fn render_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme().clone();
        let preview = self.render_preview(cx);
        if self.preview_expanded && self.selected.is_some() {
            return v_flex()
                .id("bucket-expanded-preview")
                .debug_selector(|| "bucket-expanded-preview".to_string())
                .size_full()
                .min_h_0()
                .min_w_0()
                .bg(theme.background)
                .child(preview)
                .into_any_element();
        }
        let entries = self.render_entries(cx);
        let filter_bar = self.render_filter(cx);
        let filter_active = !self.filter_query(cx).is_empty();
        let has_more = self.cursor.is_some();

        let mut list = v_flex()
            .id("bucket-list-pane")
            .debug_selector(|| "bucket-list-pane".to_string())
            .size_full()
            .min_h_0()
            .bg(theme.background)
            .child(filter_bar)
            .child(entries);
        if has_more {
            let mut footer = h_flex()
                .flex_shrink_0()
                .w_full()
                .min_w_0()
                .p_2()
                .gap_2()
                .items_center()
                .justify_center()
                .border_t_1()
                .border_color(theme.border);
            if filter_active {
                footer = footer.child(
                    div()
                        .id("bucket-filter-load-more-hint")
                        .debug_selector(|| "bucket-filter-load-more-hint".to_string())
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Filtered loaded items (load more to search further)"),
                );
            }
            list = list.child(
                footer.child(
                    Button::new("bucket-load-more")
                        .ghost()
                        .xsmall()
                        .label("Load more")
                        .loading(self.listing)
                        .disabled(self.listing)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.list_objects(false, window, cx)),
                        ),
                ),
            );
        }

        h_resizable("bucket-split")
            .child(
                resizable_panel()
                    .size_range(px(60.)..Pixels::MAX)
                    .child(list),
            )
            .child(
                resizable_panel()
                    .size(px(420.))
                    .size_range(px(60.)..px(640.))
                    .child(preview),
            )
            .into_any_element()
    }
}

/// Renders the clickable `..` row that navigates to the parent prefix.
fn render_parent_folder_row(
    theme: gpui_kit::component::Theme,
    entity: WeakEntity<BucketPanel>,
) -> AnyElement {
    let hover = theme.list_hover;
    let muted = theme.muted_foreground;
    let foreground = theme.foreground;
    h_flex()
        .id("bucket-row-parent")
        .debug_selector(|| "bucket-row-parent".to_string())
        .role(Role::ListItem)
        .aria_label("..")
        .h(ROW_HEIGHT)
        .w_full()
        .min_w_0()
        .px_2()
        .gap_2()
        .items_center()
        .text_xs()
        .cursor_pointer()
        .hover(move |this| this.bg(hover))
        .child(Icon::from(Lucide::ArrowUp).xsmall().text_color(muted))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .whitespace_nowrap()
                .text_color(foreground)
                .child(".."),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_color(muted)
                .child("Parent folder"),
        )
        .on_click(move |_, window, cx| {
            let _ = entity.update(cx, |this, cx| {
                let parent = parent_prefix(&this.prefix);
                this.navigate(parent, window, cx);
            });
        })
        .into_any_element()
}

/// Directory the download picker starts in.
fn default_download_dir() -> PathBuf {
    let Some(dirs) = directories::UserDirs::new() else {
        return PathBuf::from(".");
    };
    dirs.download_dir()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| dirs.home_dir().to_path_buf())
}

/// Returns whether an entry matches every whitespace-separated term in `query`.
///
/// Matching is case-insensitive and substring based: each term may appear anywhere in the
/// display name or the full object key. An empty or whitespace-only query matches every entry.
pub fn matches_bucket_filter(display_name: &str, full_key: &str, query: &str) -> bool {
    let mut terms = query.split_whitespace();
    let Some(first) = terms.next() else {
        return true;
    };
    let display_name = display_name.to_lowercase();
    let full_key = full_key.to_lowercase();
    std::iter::once(first).chain(terms).all(|term| {
        let needle = term.to_lowercase();
        display_name.contains(&needle) || full_key.contains(&needle)
    })
}

/// Last path segment of an object key or bucket name.
fn short_key(key: &str) -> &str {
    key.trim_end_matches('/').rsplit('/').next().unwrap_or(key)
}

/// Prefix of the folder one level above `prefix`.
///
/// Accepts prefixes with or without a trailing `/` and returns either `""` or a prefix ending in
/// `/`. Leading and repeated slashes are ignored, matching [`split_prefix_breadcrumbs`].
fn parent_prefix(prefix: &str) -> String {
    let segments: Vec<&str> = prefix
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.len() <= 1 {
        return String::new();
    }
    format!("{}/", segments[..segments.len() - 1].join("/"))
}

/// Detects the image format of an object from its key extension or server content type.
///
/// Extensions are matched case-insensitively for the raster formats GPUI can decode plus SVG,
/// and `image/*` content types are mapped to the matching [`gpui_kit::ImageFormat`].
fn image_format_for(key: &str, content_type: Option<&str>) -> Option<gpui_kit::ImageFormat> {
    let extension = key.rsplit_once('.').map_or("", |(_, extension)| extension);
    let from_extension = if extension.eq_ignore_ascii_case("png") {
        Some(gpui_kit::ImageFormat::Png)
    } else if extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg") {
        Some(gpui_kit::ImageFormat::Jpeg)
    } else if extension.eq_ignore_ascii_case("webp") {
        Some(gpui_kit::ImageFormat::Webp)
    } else if extension.eq_ignore_ascii_case("gif") {
        Some(gpui_kit::ImageFormat::Gif)
    } else if extension.eq_ignore_ascii_case("bmp") {
        Some(gpui_kit::ImageFormat::Bmp)
    } else if extension.eq_ignore_ascii_case("ico") {
        Some(gpui_kit::ImageFormat::Ico)
    } else if extension.eq_ignore_ascii_case("svg") {
        Some(gpui_kit::ImageFormat::Svg)
    } else {
        None
    };
    if from_extension.is_some() {
        return from_extension;
    }

    let content_type = content_type?
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !content_type.starts_with("image/") {
        return None;
    }
    match content_type.as_str() {
        "image/png" => Some(gpui_kit::ImageFormat::Png),
        "image/jpeg" | "image/jpg" => Some(gpui_kit::ImageFormat::Jpeg),
        "image/webp" => Some(gpui_kit::ImageFormat::Webp),
        "image/gif" => Some(gpui_kit::ImageFormat::Gif),
        "image/bmp" | "image/x-ms-bmp" => Some(gpui_kit::ImageFormat::Bmp),
        "image/ico" | "image/x-icon" | "image/vnd.microsoft.icon" => {
            Some(gpui_kit::ImageFormat::Ico)
        }
        "image/svg+xml" | "image/svg" => Some(gpui_kit::ImageFormat::Svg),
        _ => None,
    }
}

/// Badge label for the detected preview language.
fn preview_language_badge(lang: &str, key: &str, content_type: Option<&str>) -> String {
    match lang {
        "json" => "JSON".to_string(),
        "yaml" => "YAML".to_string(),
        "html" => {
            let extension = key
                .rsplit('.')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            let is_xml = matches!(extension.as_str(), "xml" | "svg" | "csproj" | "xslt")
                || content_type.is_some_and(|mime| mime.to_ascii_lowercase().contains("xml"));
            if is_xml {
                "XML".to_string()
            } else {
                "HTML".to_string()
            }
        }
        "sql" => "SQL".to_string(),
        "toml" => "TOML".to_string(),
        "markdown" => "Markdown".to_string(),
        "bash" => "Bash".to_string(),
        "python" => "Python".to_string(),
        "javascript" => "JavaScript".to_string(),
        "typescript" => "TypeScript".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

/// Returns the delimited kind identified by an object key extension or MIME type.
fn delimited_kind_for(key: Option<&str>, content_type: Option<&str>) -> Option<DelimitedKind> {
    if let Some(key) = key {
        let file_name = key.rsplit('/').next().unwrap_or(key);
        if let Some((_, extension)) = file_name.rsplit_once('.') {
            if extension.eq_ignore_ascii_case("tsv") {
                return Some(DelimitedKind::Tsv);
            }
            if extension.eq_ignore_ascii_case("csv") {
                return Some(DelimitedKind::Csv);
            }
        }
    }

    let mime = content_type?
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        "text/tab-separated-values" => Some(DelimitedKind::Tsv),
        "text/csv" | "application/csv" => Some(DelimitedKind::Csv),
        _ => None,
    }
}

/// Picks `;` only when it clearly dominates outside quoted fields on the first non-empty line.
fn detect_csv_delimiter(text: &str) -> char {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let line = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let mut commas = 0usize;
    let mut semicolons = 0usize;
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => {
                if in_quotes && chars.peek() == Some(&'"') {
                    chars.next();
                } else {
                    in_quotes = !in_quotes;
                }
            }
            ',' if !in_quotes => commas += 1,
            ';' if !in_quotes => semicolons += 1,
            _ => {}
        }
    }
    if semicolons > commas { ';' } else { ',' }
}

/// Parses a CSV / TSV body into a bounded preview table.
fn parse_delimited_table(text: &str, delimiter: char) -> Option<DelimitedTable> {
    let (mut records, truncated) = parse_delimited_records(
        text,
        delimiter,
        MAX_CSV_PREVIEW_ROWS + 1,
        MAX_CSV_PREVIEW_COLS,
    );
    if records.is_empty() {
        return None;
    }

    let column_count = records
        .iter()
        .map(Vec::len)
        .max()
        .unwrap_or(0)
        .min(MAX_CSV_PREVIEW_COLS);
    if column_count < 2 {
        return None;
    }

    let mut header = records.remove(0);
    header.resize(column_count, String::new());
    let mut rows = records;
    for row in &mut rows {
        row.resize(column_count, String::new());
    }

    Some(DelimitedTable {
        delimiter,
        header,
        rows,
        truncated,
    })
}

/// Parses up to `max_records` non-empty RFC 4180 records with at most `max_columns` fields each.
fn parse_delimited_records(
    text: &str,
    delimiter: char,
    max_records: usize,
    max_columns: usize,
) -> (Vec<Vec<String>>, bool) {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let max_records = max_records.max(1);
    let max_columns = max_columns.max(1);
    let mut records: Vec<Vec<String>> = Vec::new();
    let mut record: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();

    while let Some(ch) = chars.next() {
        if in_quotes {
            match ch {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                '"' => in_quotes = false,
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    field.push('\n');
                }
                ch => field.push(ch),
            }
            continue;
        }

        if ch == '"' && field.is_empty() {
            in_quotes = true;
            continue;
        }

        if ch == delimiter {
            push_delimited_field(&mut record, &mut field, max_columns);
        } else if ch == '\r' || ch == '\n' {
            if ch == '\r' && chars.peek() == Some(&'\n') {
                chars.next();
            }
            push_delimited_field(&mut record, &mut field, max_columns);
            if finish_delimited_record(&mut records, &mut record, max_records) {
                return (records, true);
            }
        } else {
            field.push(ch);
        }
    }

    push_delimited_field(&mut record, &mut field, max_columns);
    let truncated = finish_delimited_record(&mut records, &mut record, max_records);
    (records, truncated)
}

fn push_delimited_field(record: &mut Vec<String>, field: &mut String, max_columns: usize) {
    if record.len() < max_columns {
        record.push(std::mem::take(field));
    } else {
        field.clear();
    }
}

/// Flushes a parsed record, skipping blank lines and returning `true` when the row cap is exceeded.
fn finish_delimited_record(
    records: &mut Vec<Vec<String>>,
    record: &mut Vec<String>,
    max_records: usize,
) -> bool {
    if record.is_empty() || (record.len() == 1 && record[0].is_empty()) {
        record.clear();
        return false;
    }
    if records.len() < max_records {
        records.push(std::mem::take(record));
        false
    } else {
        record.clear();
        true
    }
}

/// Builds a table preview for `.csv` / `.tsv` keys and CSV / TSV MIME types.
fn delimited_table_for(
    key: Option<&str>,
    content_type: Option<&str>,
    text: &str,
) -> Option<DelimitedTable> {
    let kind = delimited_kind_for(key, content_type)?;
    let delimiter = match kind {
        DelimitedKind::Tsv => '\t',
        DelimitedKind::Csv => detect_csv_delimiter(text),
    };
    parse_delimited_table(text, delimiter)
}

/// Converts a downloaded object into the preview representation.
///
/// A truncated preview can cut a multi-byte UTF-8 sequence at the slice end. When the only
/// invalid bytes are that incomplete trailing character, the valid prefix is still shown as text
/// instead of misclassifying the entire object as binary.
#[cfg(test)]
fn preview_from_object(data: ObjectData) -> Preview {
    preview_from_parts(None, data)
}

fn preview_from_parts(key: Option<&str>, data: ObjectData) -> Preview {
    let ObjectData {
        bytes,
        size,
        truncated,
        content_type,
    } = data;
    match String::from_utf8(bytes) {
        Ok(text) => text_preview(key, content_type.as_deref(), text),
        Err(err) => {
            let valid_up_to = err.utf8_error().valid_up_to();
            let incomplete_tail = err.utf8_error().error_len().is_none();
            if truncated && incomplete_tail {
                let bytes = err.into_bytes();
                let text = String::from_utf8_lossy(&bytes[..valid_up_to]).into_owned();
                text_preview(key, content_type.as_deref(), text)
            } else {
                Preview::Binary { size, truncated }
            }
        }
    }
}

fn text_preview(key: Option<&str>, content_type: Option<&str>, text: String) -> Preview {
    let language = detect_language(key, content_type, &text);
    let table = delimited_table_for(key, content_type, &text);
    let text = format_preview_body(language, &text);
    Preview::Text {
        text,
        language,
        table,
        raw_view: false,
    }
}

impl Focusable for BucketPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<BucketPanelEvent> for BucketPanel {}
impl EventEmitter<PanelEvent> for BucketPanel {}

impl BasePanel for BucketPanel {
    fn panel_name(&self) -> &'static str {
        "BucketPanel"
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        if active && self.needs_connect {
            self.needs_connect = false;
            self.connect(window, cx);
        }
    }

    fn on_removed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stop_tasks();
        self.preview_seq = self.preview_seq.wrapping_add(1);
        self.set_preview(None, Some(window), cx);
        let id = self.profile.id;
        self.connections
            .update(cx, |manager, _| manager.release_lease(id));
        cx.emit(BucketPanelEvent::Closed(id));
    }
}

impl DockPanel for BucketPanel {
    fn tab_name(&self, _: &App) -> Option<SharedString> {
        Some(SharedString::from(self.profile.name.clone()))
    }

    fn title(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_dark = cx.theme().is_dark();
        h_flex()
            .gap_2()
            .items_center()
            .child(service_brand_icon(self.profile.kind, px(16.)))
            .when_some(self.profile.color, |this, color| {
                this.child(connection_color::swatch(color, is_dark))
            })
            .child(self.profile.name.clone())
    }
}

impl Render for BucketPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let toolbar = self.render_toolbar(cx);
        let body = self.render_body(cx);
        let banner = self.render_banner(cx);
        let status = self.render_status(cx);

        v_flex()
            .id("bucket-panel")
            .debug_selector(|| "bucket-panel".to_string())
            .key_context("BucketPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if !this.focus_handle.is_focused(window) {
                    return;
                }
                if this
                    .filter_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window)
                {
                    return;
                }
                if event.keystroke.key.as_str() == "backspace" && !this.prefix.is_empty() {
                    cx.stop_propagation();
                    let parent = parent_prefix(&this.prefix);
                    this.navigate(parent, window, cx);
                }
            }))
            .when_some(
                connection_color::accent_bar(self.profile.color, theme.is_dark()),
                |this, bar| this.child(bar),
            )
            .child(toolbar)
            .when_some(banner, |this, banner| this.child(banner))
            .child(
                div()
                    .id("bucket-body")
                    .debug_selector(|| "bucket-body".to_string())
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .child(body),
            )
            .child(status)
    }
}

impl BucketPanel {
    fn render_banner(&self, cx: &App) -> Option<AnyElement> {
        let theme = cx.theme().clone();
        if self.missing {
            return Some(
                h_flex()
                    .gap_2()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_2()
                    .flex_shrink_0()
                    .bg(theme.danger.opacity(0.1))
                    .text_sm()
                    .text_color(theme.danger)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child("This connection profile was deleted."),
                    )
                    .into_any_element(),
            );
        }
        match self.session_status(cx) {
            ConnectionStatus::Failed(message) => Some(
                h_flex()
                    .gap_2()
                    .items_start()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_2()
                    .flex_shrink_0()
                    .bg(theme.danger.opacity(0.1))
                    .border_b_1()
                    .border_color(theme.danger)
                    .child(IconName::TriangleAlert)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .text_color(theme.danger)
                            .child(message),
                    )
                    .into_any_element(),
            ),
            ConnectionStatus::Connecting => Some(
                h_flex()
                    .gap_2()
                    .items_center()
                    .w_full()
                    .min_w_0()
                    .px_3()
                    .py_1p5()
                    .flex_shrink_0()
                    .bg(theme.secondary.opacity(0.4))
                    .border_b_1()
                    .border_color(theme.border)
                    .child(Spinner::new().xsmall())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("Connecting to {}…", self.profile.name)),
                    )
                    .into_any_element(),
            ),
            ConnectionStatus::Idle | ConnectionStatus::Ready => None,
        }
    }

    fn render_status(&self, cx: &App) -> AnyElement {
        let theme = cx.theme().clone();
        let mut strip = h_flex()
            .id("bucket-status")
            .debug_selector(|| "bucket-status".to_string())
            .gap_2()
            .items_center()
            .px_2()
            .h(px(26.))
            .w_full()
            .flex_shrink_0()
            .overflow_hidden()
            .bg(theme.secondary.opacity(0.5))
            .border_t_1()
            .border_color(theme.border)
            .text_xs();

        if let Some(status) = &self.status {
            let color = if status.is_error {
                theme.danger
            } else {
                theme.muted_foreground
            };
            strip = strip.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(color)
                    .child(status.text.clone()),
            );
        } else {
            let text = match self.session_status(cx) {
                ConnectionStatus::Ready => format!("{} objects", self.entries.len()),
                ConnectionStatus::Connecting => "Connecting…".to_string(),
                ConnectionStatus::Idle | ConnectionStatus::Failed(_) => "Not connected".to_string(),
            };
            strip = strip.child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.muted_foreground)
                    .child(text),
            );
        }

        strip
            .child(
                div()
                    .flex_shrink_0()
                    .text_color(theme.muted_foreground)
                    .child(format!("/{}", self.prefix)),
            )
            .into_any_element()
    }
}

/// Service kinds served by [`BucketPanel`].
pub fn is_bucket_kind(kind: ServiceKind) -> bool {
    kind == ServiceKind::Minio
}

#[cfg(test)]
mod tests {
    use super::{
        DelimitedKind, MAX_CSV_PREVIEW_COLS, MAX_CSV_PREVIEW_ROWS, Preview, PreviewZoom,
        delimited_kind_for, delimited_table_for, detect_csv_delimiter, image_format_for,
        is_bucket_kind, matches_bucket_filter, parent_prefix, parse_delimited_table,
        preview_from_object, short_key,
    };
    use gpui_kit::{ImageFormat, px};
    use kestrel_core::{ObjectData, ServiceKind};

    #[test]
    fn image_formats_are_detected_from_extension_and_content_type() {
        assert_eq!(
            image_format_for("photos/cat.PNG", None),
            Some(ImageFormat::Png)
        );
        assert_eq!(
            image_format_for("photos/cat.jpg", None),
            Some(ImageFormat::Jpeg)
        );
        assert_eq!(
            image_format_for("photos/cat.JPEG", Some("application/octet-stream")),
            Some(ImageFormat::Jpeg)
        );
        assert_eq!(
            image_format_for("banner.webp", None),
            Some(ImageFormat::Webp)
        );
        assert_eq!(image_format_for("anim.gif", None), Some(ImageFormat::Gif));
        assert_eq!(image_format_for("icon.bmp", None), Some(ImageFormat::Bmp));
        assert_eq!(image_format_for("icon.ico", None), Some(ImageFormat::Ico));
        assert_eq!(image_format_for("logo.SVG", None), Some(ImageFormat::Svg));
        assert_eq!(
            image_format_for("object", Some("image/png")),
            Some(ImageFormat::Png)
        );
        assert_eq!(
            image_format_for("object", Some("IMAGE/WEBP; charset=binary")),
            Some(ImageFormat::Webp)
        );
        assert_eq!(
            image_format_for("object", Some("image/svg+xml")),
            Some(ImageFormat::Svg)
        );
        assert_eq!(image_format_for("notes.txt", Some("text/plain")), None);
        assert_eq!(image_format_for("archive.png.txt", None), None);
        assert_eq!(image_format_for("object", Some("application/json")), None);
        assert_eq!(image_format_for("object", None), None);
    }

    #[test]
    fn preview_zoom_steps_through_presets_and_returns_to_fit() {
        assert_eq!(PreviewZoom::Fit.label(), "Fit");
        assert_eq!(PreviewZoom::Fit.zoom_in(), PreviewZoom::Percent(100));
        assert_eq!(PreviewZoom::Fit.zoom_out(), PreviewZoom::Fit);
        assert_eq!(PreviewZoom::Percent(100).label(), "100%");
        assert_eq!(
            PreviewZoom::Percent(100).zoom_in(),
            PreviewZoom::Percent(125)
        );
        assert_eq!(
            PreviewZoom::Percent(200).zoom_in(),
            PreviewZoom::Percent(250)
        );
        assert_eq!(
            PreviewZoom::Percent(250).zoom_in(),
            PreviewZoom::Percent(250)
        );
        assert_eq!(
            PreviewZoom::Percent(250).zoom_out(),
            PreviewZoom::Percent(200)
        );
        assert_eq!(
            PreviewZoom::Percent(100).zoom_out(),
            PreviewZoom::Percent(75)
        );
        assert_eq!(
            PreviewZoom::Percent(75).zoom_out(),
            PreviewZoom::Percent(50)
        );
        assert_eq!(PreviewZoom::Percent(50).zoom_out(), PreviewZoom::Fit);
        assert_eq!(PreviewZoom::Fit.width_px(), None);
        assert_eq!(PreviewZoom::Percent(200).width_px(), Some(px(1240.)));
        assert!(PreviewZoom::Percent(200).pdf_render_scale() > PreviewZoom::Fit.pdf_render_scale());
    }

    #[test]
    fn only_minio_uses_the_bucket_panel() {
        assert!(is_bucket_kind(ServiceKind::Minio));
        for kind in ServiceKind::ALL {
            if kind != ServiceKind::Minio {
                assert!(
                    !is_bucket_kind(kind),
                    "{kind:?} must not use the bucket panel"
                );
            }
        }
    }

    #[test]
    fn short_key_strips_directories_and_trailing_slashes() {
        assert_eq!(short_key("photos/2024/cat.png"), "cat.png");
        assert_eq!(short_key("photos/2024/"), "2024");
        assert_eq!(short_key("bucket"), "bucket");
        assert_eq!(short_key("a/b/"), "b");
    }

    #[test]
    fn bucket_filter_matches_case_insensitive_substrings_and_multi_terms() {
        assert!(matches_bucket_filter("data.json", "data.json", ""));
        assert!(matches_bucket_filter("data.json", "data.json", "   "));

        // Substring matches at the start, middle and end of the display name.
        assert!(matches_bucket_filter(
            "invoice.pdf",
            "folder/invoice.pdf",
            "INV"
        ));
        assert!(matches_bucket_filter(
            "invoice.pdf",
            "folder/invoice.pdf",
            "OI"
        ));
        assert!(matches_bucket_filter(
            "invoice.pdf",
            "folder/invoice.pdf",
            "PDF"
        ));

        // Case-insensitive GUID suffix inside a long object name.
        assert!(matches_bucket_filter(
            "aaaaaaaa-bbbbbbb-x2klsxi324sad1.pdf",
            "reports/aaaaaaaa-bbbbbbb-x2klsxi324sad1.pdf",
            "X2KLSXI324SAD1"
        ));
        // The full key is searched too, not only the display name.
        assert!(matches_bucket_filter(
            "invoice.pdf",
            "reports/2026/invoice.pdf",
            "REPORTS"
        ));

        // Multiple whitespace-separated terms are ANDed together.
        assert!(matches_bucket_filter(
            "Invoice-2026-01.pdf",
            "invoices/Invoice-2026-01.pdf",
            "invoice 2026"
        ));
        assert!(matches_bucket_filter(
            "Invoice-2026-01.pdf",
            "invoices/Invoice-2026-01.pdf",
            "2026 PDF"
        ));

        assert!(!matches_bucket_filter("data.json", "data.json", "report"));
        assert!(!matches_bucket_filter(
            "Invoice-2025.pdf",
            "invoices/Invoice-2025.pdf",
            "invoice 2026"
        ));
    }

    #[test]
    fn parent_prefix_walks_up_one_folder() {
        assert_eq!(parent_prefix(""), "");
        assert_eq!(parent_prefix("Teha/"), "");
        assert_eq!(parent_prefix("Teha"), "");
        assert_eq!(parent_prefix("Teha/TEST_EDespatch/"), "Teha/");
        assert_eq!(
            parent_prefix("Teha/TEST_EDespatch/12/"),
            "Teha/TEST_EDespatch/"
        );
        assert_eq!(
            parent_prefix("Teha/TEST_EDespatch/12"),
            "Teha/TEST_EDespatch/"
        );
        assert_eq!(parent_prefix("/Teha//12/"), "Teha/");
    }

    #[test]
    fn truncated_preview_decodes_an_incomplete_trailing_utf8_character() {
        let full = "hello é".as_bytes().to_vec();
        let mut bytes = full.clone();
        bytes.pop();

        let preview = preview_from_object(ObjectData {
            bytes,
            content_type: None,
            size: full.len() as u64,
            truncated: true,
        });
        assert_eq!(
            preview,
            Preview::Text {
                text: "hello ".to_string(),
                language: None,
                table: None,
                raw_view: false,
            }
        );

        let binary = preview_from_object(ObjectData {
            bytes: vec![0xff, 0xfe],
            content_type: None,
            size: 2,
            truncated: true,
        });
        assert_eq!(
            binary,
            Preview::Binary {
                size: 2,
                truncated: true
            }
        );
    }

    #[test]
    fn incomplete_utf8_without_truncation_stays_binary() {
        let preview = preview_from_object(ObjectData {
            bytes: vec![b'a', 0xc3],
            content_type: None,
            size: 2,
            truncated: false,
        });
        assert_eq!(
            preview,
            Preview::Binary {
                size: 2,
                truncated: false
            }
        );
    }

    #[test]
    fn csv_parser_handles_quoted_commas_escaped_quotes_and_crlf() {
        let table = parse_delimited_table(
            "name,note,amount\r\n\"Doe, Jane\",\"She said \"\"hi\"\"\",42\r\n",
            ',',
        )
        .expect("a valid CSV table");
        assert_eq!(table.header, ["name", "note", "amount"]);
        assert_eq!(
            table.rows,
            [vec![
                "Doe, Jane".to_string(),
                "She said \"hi\"".to_string(),
                "42".to_string(),
            ]]
        );
        assert!(!table.truncated);
        assert_eq!(table.summary_label(), "1 row · 3 cols");

        let multiline = parse_delimited_table("a,b\r\n\"line1\r\nline2\",x\r\n", ',')
            .expect("quoted newlines are part of one field");
        assert_eq!(
            multiline.rows,
            [vec!["line1\nline2".to_string(), "x".to_string()]]
        );
    }

    #[test]
    fn csv_delimiter_detection_prefers_commas_unless_semicolons_dominate_outside_quotes() {
        assert_eq!(detect_csv_delimiter("name,age\nAda,36\n"), ',');
        assert_eq!(
            detect_csv_delimiter("\u{feff}name;age;city\nAda;36;London\n"),
            ';'
        );
        assert_eq!(detect_csv_delimiter("\"a;b\",c,d\n"), ',');
        assert_eq!(detect_csv_delimiter("\"a;b\";c;d\n"), ';');
        assert_eq!(detect_csv_delimiter("plain text\n"), ',');

        let table = delimited_table_for(Some("exports/users.csv"), None, "name;age\nAda;36\n")
            .expect("semicolon CSV table");
        assert_eq!(table.delimiter, ';');
        assert_eq!(table.header, ["name", "age"]);
        assert_eq!(table.rows, [vec!["Ada".to_string(), "36".to_string()]]);
        assert_eq!(table.badge(), "CSV");
    }

    #[test]
    fn tsv_parser_uses_tabs_for_tsv_extensions_and_mime_types() {
        let table = delimited_table_for(
            Some("reports/export.TSV"),
            None,
            "id\tlabel\n1\t\"hello\tworld\"\n",
        )
        .expect("a valid TSV table");
        assert_eq!(table.delimiter, '\t');
        assert_eq!(table.badge(), "TSV");
        assert_eq!(table.header, ["id", "label"]);
        assert_eq!(
            table.rows,
            [vec!["1".to_string(), "hello\tworld".to_string()]]
        );

        let by_mime = delimited_table_for(
            None,
            Some("text/tab-separated-values; charset=utf-8"),
            "a\tb\n1\t2\n",
        )
        .expect("detected from the MIME type");
        assert_eq!(by_mime.badge(), "TSV");
    }

    #[test]
    fn delimited_detection_matches_extensions_and_content_types() {
        assert_eq!(
            delimited_kind_for(Some("folder/data.CSV"), None),
            Some(DelimitedKind::Csv)
        );
        assert_eq!(
            delimited_kind_for(Some("folder/data.tsv"), None),
            Some(DelimitedKind::Tsv)
        );
        assert_eq!(
            delimited_kind_for(None, Some("text/csv; charset=utf-8")),
            Some(DelimitedKind::Csv)
        );
        assert_eq!(
            delimited_kind_for(None, Some("application/csv")),
            Some(DelimitedKind::Csv)
        );
        assert_eq!(
            delimited_kind_for(None, Some("text/tab-separated-values")),
            Some(DelimitedKind::Tsv)
        );
        assert_eq!(
            delimited_kind_for(Some("notes.txt"), Some("text/plain")),
            None
        );
        assert_eq!(delimited_kind_for(Some("archive.csv.gz"), None), None);
    }

    #[test]
    fn csv_parser_strips_utf8_bom_and_skips_blank_lines() {
        let table = delimited_table_for(
            Some("bom.csv"),
            Some("text/csv"),
            "\u{feff}name,city\n\nAda,Paris\n",
        )
        .expect("a table with a BOM");
        assert_eq!(table.header, ["name", "city"]);
        assert_eq!(table.rows, [vec!["Ada".to_string(), "Paris".to_string()]]);
    }

    #[test]
    fn csv_parser_caps_rows_and_columns_and_tracks_truncation() {
        let mut csv = String::from("id,value\n");
        for index in 0..(MAX_CSV_PREVIEW_ROWS + 7) {
            csv.push_str(&format!("{index},v{index}\n"));
        }
        let table = parse_delimited_table(&csv, ',').expect("a capped table");
        assert_eq!(table.rows.len(), MAX_CSV_PREVIEW_ROWS);
        assert!(table.truncated);
        assert_eq!(
            table.summary_label(),
            format!("{MAX_CSV_PREVIEW_ROWS}+ rows · 2 cols")
        );
        let expected_last = (MAX_CSV_PREVIEW_ROWS - 1).to_string();
        assert_eq!(
            table
                .rows
                .last()
                .and_then(|row| row.first())
                .map(String::as_str),
            Some(expected_last.as_str())
        );

        let header: Vec<String> = (0..MAX_CSV_PREVIEW_COLS + 5)
            .map(|index| format!("column_{index}"))
            .collect();
        let row: Vec<String> = (0..MAX_CSV_PREVIEW_COLS + 5)
            .map(|index| format!("{index}"))
            .collect();
        let wide = format!("{}\n{}\n", header.join(","), row.join(","));
        let table = parse_delimited_table(&wide, ',').expect("a capped table");
        assert_eq!(table.column_count(), MAX_CSV_PREVIEW_COLS);
        assert_eq!(table.rows[0].len(), MAX_CSV_PREVIEW_COLS);
    }

    #[test]
    fn csv_parser_falls_back_for_empty_or_single_column_input() {
        assert!(parse_delimited_table("", ',').is_none());
        assert!(parse_delimited_table("\n\n", ',').is_none());
        assert!(parse_delimited_table("only one column\nstill one\n", ',').is_none());
        assert!(delimited_table_for(Some("plain.csv"), None, "just text\n").is_none());

        let preview = preview_from_object(ObjectData {
            bytes: b"plain,single".to_vec(),
            content_type: None,
            size: 12,
            truncated: false,
        });
        assert!(matches!(
            preview,
            Preview::Text {
                table: None,
                raw_view: false,
                ..
            }
        ));
        let csv_preview = super::preview_from_parts(
            Some("users.csv"),
            ObjectData {
                bytes: b"name,age\nAda,36\n".to_vec(),
                content_type: Some("text/csv".to_string()),
                size: 17,
                truncated: false,
            },
        );
        assert!(matches!(
            csv_preview,
            Preview::Text {
                table: Some(table),
                raw_view: false,
                ..
            } if table.rows.len() == 1 && table.column_count() == 2
        ));
    }
}

#[cfg(test)]
mod panel_tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use gpui_kit::component::Root;
    use gpui_kit::component::dock::BasePanel as _;
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{
        AppContext as _, Entity, ScrollDelta, TestAppContext, VisualTestContext, point, px,
    };
    use kestrel_core::{
        AuthMethod, ConnectionProfile, ConnectionProvider, CoreResult, Environment, ObjectData,
        ObjectEntry, ObjectStorageProvider, ProviderFactory, SecretKey, SecretStore, ServiceKind,
    };
    use uuid::Uuid;

    use super::{BucketPanel, MAX_MEDIA_PREVIEW_BYTES, Preview, PreviewZoom};
    use crate::connections::{ConnectionManager, ConnectionStatus};
    use crate::panels::test_support;
    use crate::session::SavedTab;
    use crate::state::ProfilesModel;

    type GetLimits = Arc<Mutex<Vec<(String, Option<u64>)>>>;

    /// A valid 1×1 transparent PNG, so GPUI can decode previewed image objects in tests.
    fn minimal_png() -> Vec<u8> {
        const PNG: &[u8] = &[
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 4, 0, 0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 100, 248, 15,
            0, 1, 5, 1, 1, 39, 24, 227, 102, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
        ];
        PNG.to_vec()
    }

    /// Builds a small valid two-page PDF with a painted rectangle on each page.
    fn minimal_pdf() -> Vec<u8> {
        let content = b"0.1 0.2 0.8 rg 0 0 200 200 re f\n";
        let content_object = |id: usize| {
            [
                format!("{id} 0 obj\n<< /Length {} >>\nstream\n", content.len()).into_bytes(),
                content.to_vec(),
                b"endstream\nendobj\n".to_vec(),
            ]
            .concat()
        };
        let objects: [Vec<u8>; 6] = [
            b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n".to_vec(),
            b"2 0 obj\n<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>\nendobj\n".to_vec(),
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << >> /Contents 5 0 R >>\nendobj\n"
                .to_vec(),
            b"4 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] /Resources << >> /Contents 6 0 R >>\nendobj\n"
                .to_vec(),
            content_object(5),
            content_object(6),
        ];

        let mut pdf = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::with_capacity(objects.len());
        for object in &objects {
            offsets.push(pdf.len());
            pdf.extend_from_slice(object);
        }
        let xref_offset = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n", objects.len() + 1).as_bytes());
        pdf.extend_from_slice(b"0000000000 65535 f \n");
        for offset in offsets {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{}\n%%EOF\n",
                objects.len() + 1,
                xref_offset
            )
            .as_bytes(),
        );
        pdf
    }

    /// Sample CSV used by table preview tests.
    const CSV_SAMPLE: &str = "name,role,notes\nAda Lovelace,Engineer,\"Pioneer, mathematician\"\nGrace Hopper,Admiral,\"COBOL \"\"grandmother\"\"\"\n";

    /// S3 stand-in with one prefix and one JSON object, optionally adding a PDF.
    struct FakeStore {
        profile: ConnectionProfile,
        uploads: Arc<AtomicUsize>,
        with_pdf: bool,
        with_csv: bool,
        guid_object: bool,
        nested_prefix: bool,
        get_limits: GetLimits,
    }

    #[async_trait]
    impl ConnectionProvider for FakeStore {
        fn id(&self) -> Uuid {
            self.profile.id
        }

        fn kind(&self) -> ServiceKind {
            ServiceKind::Minio
        }

        fn read_only(&self) -> bool {
            self.profile.read_only
        }

        async fn test_connection(&self) -> CoreResult<()> {
            Ok(())
        }

        async fn disconnect(&self) -> CoreResult<()> {
            Ok(())
        }

        fn as_object(self: Arc<Self>) -> Option<Arc<dyn ObjectStorageProvider>> {
            Some(self)
        }
    }

    #[async_trait]
    impl ObjectStorageProvider for FakeStore {
        async fn list_buckets(&self) -> CoreResult<Vec<String>> {
            Ok(vec!["archive".to_string(), "photos".to_string()])
        }

        async fn list_objects(
            &self,
            _bucket: &str,
            prefix: Option<&str>,
            _cursor: Option<&str>,
            _limit: usize,
        ) -> CoreResult<(Vec<ObjectEntry>, Option<String>)> {
            if let Some(prefix) = prefix
                && !prefix.is_empty()
            {
                if self.nested_prefix && prefix == "2024/" {
                    return Ok((
                        vec![
                            ObjectEntry {
                                key: "2024/invoice-2026-01.pdf".to_string(),
                                size: minimal_pdf().len() as u64,
                                modified: None,
                                is_prefix: false,
                            },
                            ObjectEntry {
                                key: "2024/notes.txt".to_string(),
                                size: 17,
                                modified: None,
                                is_prefix: false,
                            },
                            ObjectEntry {
                                key: "2024/sub/".to_string(),
                                size: 0,
                                modified: None,
                                is_prefix: true,
                            },
                        ],
                        None,
                    ));
                }
                return Ok((Vec::new(), None));
            }
            let mut entries = vec![
                ObjectEntry {
                    key: "2024/".to_string(),
                    size: 0,
                    modified: None,
                    is_prefix: true,
                },
                ObjectEntry {
                    key: "cat.png".to_string(),
                    size: minimal_png().len() as u64,
                    modified: Some("2026-12-01T10:00:00Z".to_string()),
                    is_prefix: false,
                },
                ObjectEntry {
                    key: "data.json".to_string(),
                    size: 18,
                    modified: None,
                    is_prefix: false,
                },
            ];
            if self.with_pdf {
                entries.push(ObjectEntry {
                    key: "report.pdf".to_string(),
                    size: minimal_pdf().len() as u64,
                    modified: None,
                    is_prefix: false,
                });
            }
            if self.with_csv {
                entries.push(ObjectEntry {
                    key: "users.csv".to_string(),
                    size: CSV_SAMPLE.len() as u64,
                    modified: None,
                    is_prefix: false,
                });
            }
            if self.guid_object {
                entries.push(ObjectEntry {
                    key: "aaaaaaaa-bbbbbbb-x2klsxi324sad1.pdf".to_string(),
                    size: minimal_pdf().len() as u64,
                    modified: None,
                    is_prefix: false,
                });
            }
            Ok((entries, None))
        }

        async fn get_object(
            &self,
            _bucket: &str,
            key: &str,
            max_bytes: Option<u64>,
        ) -> CoreResult<ObjectData> {
            self.get_limits
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((key.to_string(), max_bytes));
            if key.ends_with(".pdf") {
                let bytes = minimal_pdf();
                return Ok(ObjectData {
                    size: bytes.len() as u64,
                    bytes,
                    content_type: Some("application/pdf".to_string()),
                    truncated: false,
                });
            }
            if key.ends_with(".png") {
                let bytes = minimal_png();
                return Ok(ObjectData {
                    size: bytes.len() as u64,
                    bytes,
                    content_type: Some("image/png".to_string()),
                    truncated: false,
                });
            }
            if key.ends_with(".csv") {
                let bytes = CSV_SAMPLE.as_bytes().to_vec();
                return Ok(ObjectData {
                    size: bytes.len() as u64,
                    bytes,
                    content_type: Some("text/csv".to_string()),
                    truncated: false,
                });
            }
            let bytes = br#"{"animal":"cat"}"#.to_vec();
            Ok(ObjectData {
                size: bytes.len() as u64,
                bytes,
                content_type: Some("application/json".to_string()),
                truncated: false,
            })
        }

        async fn put_object(
            &self,
            _bucket: &str,
            _key: &str,
            _bytes: Vec<u8>,
            _content_type: Option<&str>,
        ) -> CoreResult<()> {
            self.uploads.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn delete_object(&self, _bucket: &str, _key: &str) -> CoreResult<()> {
            Ok(())
        }
    }

    struct FakeStoreFactory {
        uploads: Arc<AtomicUsize>,
        with_pdf: bool,
        with_csv: bool,
        guid_object: bool,
        nested_prefix: bool,
        get_limits: GetLimits,
    }

    #[async_trait]
    impl ProviderFactory for FakeStoreFactory {
        fn kind(&self) -> ServiceKind {
            ServiceKind::Minio
        }

        async fn connect(
            &self,
            profile: &ConnectionProfile,
            _secrets: Arc<dyn SecretStore>,
        ) -> CoreResult<Arc<dyn ConnectionProvider>> {
            Ok(Arc::new(FakeStore {
                profile: profile.clone(),
                uploads: self.uploads.clone(),
                with_pdf: self.with_pdf,
                with_csv: self.with_csv,
                guid_object: self.guid_object,
                nested_prefix: self.nested_prefix,
                get_limits: self.get_limits.clone(),
            }))
        }
    }

    fn profile() -> ConnectionProfile {
        ConnectionProfile::new(
            "objects",
            ServiceKind::Minio,
            Environment::Dev,
            "127.0.0.1",
            AuthMethod::Credentials {
                username: "minio".to_string(),
                secret_key: SecretKey::for_profile(Uuid::new_v4()),
            },
        )
    }

    fn build_panel_with_options(
        cx: &mut TestAppContext,
        with_pdf: bool,
        guid_object: bool,
        nested_prefix: bool,
    ) -> (Entity<BucketPanel>, &mut VisualTestContext, GetLimits) {
        build_panel_with_options_and_csv(cx, with_pdf, false, guid_object, nested_prefix)
    }

    fn build_panel_with_csv(
        cx: &mut TestAppContext,
    ) -> (Entity<BucketPanel>, &mut VisualTestContext, GetLimits) {
        build_panel_with_options_and_csv(cx, false, true, false, false)
    }

    fn build_panel_with_options_and_csv(
        cx: &mut TestAppContext,
        with_pdf: bool,
        with_csv: bool,
        guid_object: bool,
        nested_prefix: bool,
    ) -> (Entity<BucketPanel>, &mut VisualTestContext, GetLimits) {
        let uploads = Arc::new(AtomicUsize::new(0));
        let get_limits = Arc::new(Mutex::new(Vec::new()));
        cx.executor().allow_parking();
        cx.update(|cx| {
            test_support::install_services(
                cx,
                Arc::new(FakeStoreFactory {
                    uploads,
                    with_pdf,
                    with_csv,
                    guid_object,
                    nested_prefix,
                    get_limits: get_limits.clone(),
                }),
            );
        });

        let captured: Rc<RefCell<Option<Entity<BucketPanel>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profile = profile();
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel = cx.new(|cx| BucketPanel::new(profile, profiles, connections, window, cx));
            capture.borrow_mut().replace(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the bucket panel");
        (panel, vcx, get_limits)
    }

    fn build_panel_with_pdf(
        cx: &mut TestAppContext,
        with_pdf: bool,
    ) -> (Entity<BucketPanel>, &mut VisualTestContext, GetLimits) {
        build_panel_with_options(cx, with_pdf, false, false)
    }

    fn build_panel(cx: &mut TestAppContext) -> (Entity<BucketPanel>, &mut VisualTestContext) {
        let (panel, vcx, _) = build_panel_with_pdf(cx, false);
        (panel, vcx)
    }

    fn settle(cx: &mut VisualTestContext, mut ready: impl FnMut(&mut VisualTestContext) -> bool) {
        for _ in 0..600 {
            cx.run_until_parked();
            if ready(cx) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cx.run_until_parked();
        assert!(ready(cx), "the bucket panel did not settle");
    }

    #[gpui_kit::test]
    fn panel_lists_prefixes_previews_json_and_keeps_a_single_toolbar_row(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.entries.len() == 3)
        });

        vcx.update(|window, cx| window.render_frame(cx));
        let toolbar = vcx
            .debug_bounds("bucket-toolbar")
            .expect("the toolbar records its bounds");
        assert!(
            toolbar.size.height <= px(44.),
            "the bucket toolbar must stay a single 40px row, got {:?}",
            toolbar.size.height
        );
        assert!(
            vcx.debug_bounds("bucket-body").is_some(),
            "the body renders below the toolbar"
        );
        let root_crumb = vcx
            .debug_bounds("bucket-crumb-root")
            .expect("the bucket root breadcrumb is painted");
        assert!(
            (root_crumb.center().y - toolbar.center().y).as_f32().abs() <= 1.0,
            "the breadcrumb must be vertically centered in the toolbar"
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_object("data.json".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.preview.is_some())
        });
        assert!(
            panel.read_with(vcx, |panel, _| matches!(
                panel.preview,
                Some(Preview::Text {
                    language: Some("json"),
                    ..
                })
            )),
            "a JSON object is previewed as formatted JSON"
        );

        vcx.update(|window, cx| window.render_frame(cx));
        assert!(
            vcx.debug_bounds("bucket-preview").is_some(),
            "selecting an object renders the preview pane"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.selected.clone()),
            Some("data.json".to_string())
        );
    }

    fn root_ready(panel: &Entity<BucketPanel>, cx: &mut VisualTestContext) -> bool {
        panel.read_with(cx, |panel, _| {
            panel.prefix.is_empty() && !panel.listing && panel.entries.len() == 3
        })
    }

    fn render(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        for _ in 0..3 {
            cx.update(|window, cx| window.render_frame(cx));
            cx.run_until_parked();
        }
    }

    /// Clicks the center of a painted debug selector through the native pointer pipeline.
    fn click_selector(cx: &mut VisualTestContext, selector: &'static str) {
        render(cx);
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("`{selector}` is not painted in the current frame"));
        cx.simulate_click(bounds.center(), gpui_kit::Modifiers::default());
        cx.run_until_parked();
    }

    fn focus_filter_and_type(panel: &Entity<BucketPanel>, cx: &mut VisualTestContext, text: &str) {
        let filter = panel.read_with(cx, |panel, _| panel.filter_input.clone());
        cx.update(|window, cx| {
            window.activate_window();
            filter.update(cx, |state, cx| state.focus(window, cx));
            let _ = window.draw(cx);
        });
        cx.run_until_parked();
        cx.update(|window, cx| window.input(text, cx));
        cx.run_until_parked();
    }

    fn filter_value(panel: &Entity<BucketPanel>, cx: &mut VisualTestContext) -> String {
        panel.read_with(cx, |panel, cx| {
            panel.filter_input.read(cx).value().to_string()
        })
    }

    #[gpui_kit::test]
    fn navigates_into_a_folder_and_back_up_with_the_up_button_parent_row_and_backspace(
        cx: &mut TestAppContext,
    ) {
        let (panel, vcx) = build_panel(cx);
        settle(vcx, |vcx| root_ready(&panel, vcx));
        render(vcx);

        // Clicking a folder row navigates into its prefix.
        click_selector(vcx, "bucket-row-0");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.prefix == "2024/" && !panel.listing && panel.entries.is_empty()
            })
        });
        render(vcx);
        assert!(
            vcx.debug_bounds("bucket-row-parent").is_some(),
            "an empty folder still shows its .. parent row"
        );
        let toolbar = vcx
            .debug_bounds("bucket-toolbar")
            .expect("the toolbar records its bounds");
        for selector in ["bucket-crumb-root", "bucket-crumb-0"] {
            let crumb = vcx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("breadcrumb `{selector}` must be visible"));
            assert!(
                crumb.center().y >= toolbar.top() && crumb.center().y <= toolbar.bottom(),
                "breadcrumb `{selector}` must stay inside the toolbar, got {crumb:?} vs {toolbar:?}"
            );
            assert!(
                (crumb.center().y - toolbar.center().y).as_f32().abs() <= 1.0,
                "breadcrumb `{selector}` must be vertically centered in the toolbar"
            );
        }

        // The toolbar Up button climbs back out.
        vcx.update(|window, cx| window.click("bucket-up", cx));
        settle(vcx, |vcx| root_ready(&panel, vcx));
        render(vcx);

        // The .. parent row climbs back out.
        click_selector(vcx, "bucket-row-0");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.prefix == "2024/" && !panel.listing)
        });
        click_selector(vcx, "bucket-row-parent");
        settle(vcx, |vcx| root_ready(&panel, vcx));
        render(vcx);

        // Backspace climbs back out while the panel has focus.
        click_selector(vcx, "bucket-row-0");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.prefix == "2024/" && !panel.listing)
        });
        let focus_handle = panel.read_with(vcx, |panel, _| panel.focus_handle.clone());
        vcx.update(|window, cx| {
            focus_handle.focus(window, cx);
            window.press("backspace", cx);
        });
        settle(vcx, |vcx| root_ready(&panel, vcx));
    }

    #[gpui_kit::test]
    fn selecting_a_pdf_object_renders_the_first_page_and_shows_the_page_count(
        cx: &mut TestAppContext,
    ) {
        let (panel, vcx, get_limits) = build_panel_with_pdf(cx, true);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.prefix.is_empty() && !panel.listing && panel.entries.len() == 4
            })
        });

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_object("report.pdf".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(
                    &panel.preview,
                    Some(Preview::Pdf {
                        page_index: 0,
                        page_count: Some(2),
                        image: Some(_),
                        width,
                        height,
                        rendering: false,
                        error: None,
                        ..
                    }) if *width > 0 && *height > 0
                )
            })
        });

        let requested_limit = get_limits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .find(|(key, _)| key == "report.pdf")
            .and_then(|(_, limit)| *limit);
        assert_eq!(requested_limit, Some(MAX_MEDIA_PREVIEW_BYTES));

        render(vcx);
        assert!(
            vcx.debug_bounds("bucket-preview-pdf-nav").is_some(),
            "the PDF page navigation bar is painted"
        );
        assert!(
            vcx.debug_bounds("bucket-preview-pdf-page").is_some(),
            "the PDF page indicator is painted"
        );
        assert!(
            vcx.debug_bounds("bucket-preview-pdf-image").is_some(),
            "the rendered PDF page image is painted"
        );
        assert!(
            vcx.debug_bounds("bucket-preview-zoom-in").is_some(),
            "the PDF preview exposes zoom controls"
        );

        // Zooming in re-renders the page at a higher raster scale.
        let initial_width = panel.read_with(vcx, |panel, _| match &panel.preview {
            Some(Preview::Pdf { width, .. }) => *width,
            _ => 0,
        });
        let initial_image = panel.read_with(vcx, |panel, _| match &panel.preview {
            Some(Preview::Pdf {
                image: Some(image), ..
            }) => image.clone(),
            _ => panic!("the rendered PDF page holds an image"),
        });
        click_selector(vcx, "bucket-preview-zoom-in");
        click_selector(vcx, "bucket-preview-zoom-in");
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.preview_zoom),
            PreviewZoom::Percent(125)
        );
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(
                    &panel.preview,
                    Some(Preview::Pdf {
                        rendering: false,
                        image: Some(_),
                        width,
                        ..
                    }) if *width > initial_width
                )
            })
        });
        assert!(
            panel.read_with(vcx, |_, cx| !initial_image.is_asset_cached(cx)),
            "re-rendering a zoomed PDF page evicts the previous page image"
        );
    }

    #[gpui_kit::test]
    fn zoomed_image_preview_scrolls_pans_and_resets_on_object_switch(cx: &mut TestAppContext) {
        let (panel, vcx, _) = build_panel_with_pdf(cx, false);
        settle(vcx, |vcx| root_ready(&panel, vcx));

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_object("cat.png".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(panel.preview, Some(Preview::Image { .. }))
            })
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_preview_zoom(PreviewZoom::Percent(200), window, cx);
            });
        });
        render(vcx);

        let max = panel.read_with(vcx, |panel, _| panel.preview_scroll.max_offset());
        assert!(
            max.x > px(0.) && max.y > px(0.),
            "a zoomed image must overflow the viewport on both axes, got {max:?}"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.preview_scroll.offset()),
            point(px(0.), px(0.)),
            "a freshly zoomed image starts at the origin"
        );

        // Wheel and shift-wheel (separate axis deltas) scroll both axes.
        vcx.update(|window, cx| {
            window.scroll(
                "bucket-preview-image-body",
                ScrollDelta::Pixels(point(px(-48.), px(0.))),
                cx,
            );
        });
        render(vcx);
        vcx.update(|window, cx| {
            window.scroll(
                "bucket-preview-image-body",
                ScrollDelta::Pixels(point(px(0.), px(-36.))),
                cx,
            );
        });
        render(vcx);
        let wheel_offset = panel.read_with(vcx, |panel, _| panel.preview_scroll.offset());
        assert!(
            wheel_offset.x < px(0.) && wheel_offset.y < px(0.),
            "wheel and shift-wheel must scroll horizontally and vertically, got {wheel_offset:?}"
        );

        // Resetting to Fit returns the viewport to the top-left corner.
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_preview_zoom(PreviewZoom::Fit, window, cx);
            });
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.preview_scroll.offset()),
            point(px(0.), px(0.)),
            "resetting zoom to Fit resets the preview scroll offset"
        );

        // Zoom back in and pan the viewport with a click-drag.
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_preview_zoom(PreviewZoom::Percent(200), window, cx);
            });
        });
        render(vcx);
        let body = vcx
            .debug_bounds("bucket-preview-image-body")
            .expect("the zoomed image viewport is painted");
        let from = body.center();
        let to = point(from.x - px(90.), from.y - px(70.));
        vcx.update(|window, cx| window.drag(from, to, cx));
        render(vcx);
        let panned = panel.read_with(vcx, |panel, _| panel.preview_scroll.offset());
        assert!(
            panned.x < px(0.) && panned.y < px(0.),
            "dragging the zoomed viewport must pan both axes, got {panned:?}"
        );
        assert!(
            panned.x >= -max.x && panned.y >= -max.y,
            "panning must clamp to the scroll bounds: offset {panned:?}, max {max:?}"
        );

        // Switching objects resets the viewport offset.
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_object("data.json".to_string(), window, cx);
            });
        });
        render(vcx);
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.preview_scroll.offset()),
            point(px(0.), px(0.)),
            "switching objects resets the preview scroll offset"
        );
    }

    #[gpui_kit::test]
    fn zoomed_pdf_preview_pans_and_resets_scroll_on_page_switch(cx: &mut TestAppContext) {
        let (panel, vcx, _) = build_panel_with_pdf(cx, true);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.prefix.is_empty() && !panel.listing && panel.entries.len() == 4
            })
        });

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_object("report.pdf".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(
                    &panel.preview,
                    Some(Preview::Pdf {
                        page_index: 0,
                        page_count: Some(2),
                        image: Some(_),
                        rendering: false,
                        ..
                    })
                )
            })
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.set_preview_zoom(PreviewZoom::Percent(200), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(
                    &panel.preview,
                    Some(Preview::Pdf {
                        rendering: false,
                        image: Some(_),
                        ..
                    })
                )
            })
        });
        render(vcx);
        let max = panel.read_with(vcx, |panel, _| panel.preview_scroll.max_offset());
        assert!(
            max.x > px(0.) && max.y > px(0.),
            "a zoomed PDF page must overflow the viewport on both axes, got {max:?}"
        );

        let body = vcx
            .debug_bounds("bucket-preview-pdf-body")
            .expect("the zoomed PDF viewport is painted");
        let from = body.center();
        let to = point(from.x - px(80.), from.y - px(60.));
        vcx.update(|window, cx| window.drag(from, to, cx));
        render(vcx);
        let panned = panel.read_with(vcx, |panel, _| panel.preview_scroll.offset());
        assert!(
            panned.x < px(0.) && panned.y < px(0.),
            "dragging the zoomed PDF viewport must pan both axes, got {panned:?}"
        );

        click_selector(vcx, "bucket-preview-pdf-next");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(
                    &panel.preview,
                    Some(Preview::Pdf {
                        page_index: 1,
                        rendering: false,
                        image: Some(_),
                        ..
                    })
                )
            })
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.preview_scroll.offset()),
            point(px(0.), px(0.)),
            "switching PDF pages resets the preview scroll offset"
        );
    }

    #[gpui_kit::test]
    fn selecting_a_png_previews_the_image_with_zoom_and_expanded_preview(cx: &mut TestAppContext) {
        let (panel, vcx, get_limits) = build_panel_with_pdf(cx, false);
        settle(vcx, |vcx| root_ready(&panel, vcx));

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_object("cat.png".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(panel.preview, Some(Preview::Image { .. }))
            })
        });
        assert!(
            panel.read_with(vcx, |panel, _| matches!(
                &panel.preview,
                Some(Preview::Image {
                    format_label,
                    byte_len,
                    ..
                }) if format_label == "PNG" && *byte_len == minimal_png().len()
            )),
            "a .png object is decoded into an image preview, not binary"
        );
        let requested_limit = get_limits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .find(|(key, _)| key == "cat.png")
            .and_then(|(_, limit)| *limit);
        assert_eq!(requested_limit, Some(MAX_MEDIA_PREVIEW_BYTES));

        render(vcx);
        assert!(
            vcx.debug_bounds("bucket-preview-image").is_some(),
            "the image preview pane is painted"
        );
        assert!(
            vcx.debug_bounds("bucket-preview-image-bar").is_some(),
            "the image bar exposes zoom and expand controls"
        );
        assert!(
            vcx.debug_bounds("bucket-preview-image-frame").is_some(),
            "the image renders inside its bordered frame"
        );
        let collapsed = vcx
            .debug_bounds("bucket-preview")
            .expect("the preview is painted");
        let body = vcx
            .debug_bounds("bucket-body")
            .expect("the body is painted");
        assert!(
            collapsed.size.width < body.size.width,
            "the split preview takes only its pane width"
        );

        click_selector(vcx, "bucket-preview-zoom-in");
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.preview_zoom),
            PreviewZoom::Percent(100)
        );
        click_selector(vcx, "bucket-preview-zoom-in");
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.preview_zoom),
            PreviewZoom::Percent(125)
        );
        click_selector(vcx, "bucket-preview-zoom-reset");
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.preview_zoom),
            PreviewZoom::Fit
        );

        click_selector(vcx, "bucket-preview-expand");
        assert!(panel.read_with(vcx, |panel, _| panel.preview_expanded));
        render(vcx);
        let expanded = vcx
            .debug_bounds("bucket-preview")
            .expect("the expanded preview is painted");
        let body = vcx
            .debug_bounds("bucket-body")
            .expect("the body is painted");
        assert!(
            (expanded.size.width.as_f32() - body.size.width.as_f32()).abs() <= 1.0,
            "the expanded preview fills the panel width: preview {expanded:?}, body {body:?}"
        );
        assert!(
            vcx.debug_bounds("bucket-list-pane").is_none(),
            "the object list is hidden while the preview is expanded"
        );

        // Selecting another object resets zoom but keeps the expanded layout.
        click_selector(vcx, "bucket-preview-zoom-in");
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_object("data.json".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(
                    panel.preview,
                    Some(Preview::Text {
                        language: Some("json"),
                        ..
                    })
                )
            })
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.preview_zoom),
            PreviewZoom::Fit
        );
        assert!(panel.read_with(vcx, |panel, _| panel.preview_expanded));

        // Navigating to a folder clears the selection and restores the split.
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.navigate("2024/".to_string(), window, cx);
            });
        });
        assert!(!panel.read_with(vcx, |panel, _| panel.preview_expanded));
    }

    #[gpui_kit::test]
    fn switching_and_marking_missing_evict_preview_image_assets(cx: &mut TestAppContext) {
        let (panel, vcx, _) = build_panel_with_pdf(cx, true);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.prefix.is_empty() && !panel.listing && panel.entries.len() == 4
            })
        });

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_object("cat.png".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(panel.preview, Some(Preview::Image { .. }))
            })
        });
        render(vcx);
        let image = panel.read_with(vcx, |panel, _| match &panel.preview {
            Some(Preview::Image { image, .. }) => image.clone(),
            _ => panic!("a PNG preview holds an image"),
        });
        assert!(
            panel.read_with(vcx, |_, cx| image.is_asset_cached(cx)),
            "painting the image preview caches its decoded image"
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_object("data.json".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(
                    panel.preview,
                    Some(Preview::Text {
                        language: Some("json"),
                        ..
                    })
                )
            })
        });
        assert!(
            panel.read_with(vcx, |_, cx| !image.is_asset_cached(cx)),
            "switching objects evicts the previous decoded image from the asset cache"
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_object("report.pdf".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(
                    &panel.preview,
                    Some(Preview::Pdf {
                        image: Some(_),
                        rendering: false,
                        ..
                    })
                )
            })
        });
        render(vcx);
        let pdf_image = panel.read_with(vcx, |panel, _| match &panel.preview {
            Some(Preview::Pdf {
                image: Some(image), ..
            }) => image.clone(),
            _ => panic!("a rendered PDF preview holds a page image"),
        });
        assert!(
            panel.read_with(vcx, |_, cx| pdf_image.is_asset_cached(cx)),
            "painting the PDF page caches its decoded page image"
        );

        panel.update(vcx, |panel, cx| panel.mark_missing(cx));
        assert!(
            panel.read_with(vcx, |panel, _| panel.preview.is_none()),
            "marking the panel missing clears its preview"
        );
        assert!(
            panel.read_with(vcx, |_, cx| !pdf_image.is_asset_cached(cx)),
            "clearing the preview evicts the last decoded PDF page image"
        );
    }

    #[gpui_kit::test]
    fn oversized_images_show_a_friendly_download_hint(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        settle(vcx, |vcx| root_ready(&panel, vcx));

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_object("cat.png".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(panel.preview, Some(Preview::Image { .. }))
            })
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.apply_preview(
                    "cat.png",
                    ObjectData {
                        size: 17 * 1024 * 1024,
                        bytes: minimal_png(),
                        content_type: Some("image/png".to_string()),
                        truncated: true,
                    },
                    window,
                    cx,
                );
            });
        });
        assert!(panel.read_with(vcx, |panel, _| matches!(
            panel.preview,
            Some(Preview::ImageTooLarge)
        )));
        render(vcx);
        assert!(
            vcx.debug_bounds("bucket-preview-image-too-large").is_some(),
            "an oversized image shows the size-limit message"
        );
    }

    #[gpui_kit::test]
    fn filter_narrows_folders_and_objects_with_guid_suffix_and_keeps_parent_row(
        cx: &mut TestAppContext,
    ) {
        let (panel, vcx, _) = build_panel_with_options(cx, false, true, true);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.prefix.is_empty() && !panel.listing && panel.entries.len() == 4
            })
        });

        // Case-insensitive substring match on the GUID suffix of an object key.
        focus_filter_and_type(&panel, vcx, "X2KLSXI324SAD1");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                let query = panel.filter_query(cx);
                let visible = panel.visible_entries(&query);
                visible.len() == 1 && visible[0].key == "aaaaaaaa-bbbbbbb-x2klsxi324sad1.pdf"
            })
        });
        render(vcx);
        assert!(vcx.debug_bounds("bucket-filter-bar").is_some());
        assert!(vcx.debug_bounds("bucket-filter-count").is_some());
        assert!(vcx.debug_bounds("bucket-row-0").is_some());
        assert!(
            vcx.debug_bounds("bucket-row-1").is_none(),
            "only the matching GUID object is listed"
        );

        // Escape clears the focused filter input.
        vcx.update(|window, cx| window.press("escape", cx));
        settle(vcx, |vcx| filter_value(&panel, vcx).is_empty());

        // Folders match by substring too; entering one with a filter clears the filter.
        focus_filter_and_type(&panel, vcx, "2024");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                let query = panel.filter_query(cx);
                let visible = panel.visible_entries(&query);
                visible.len() == 1 && visible[0].key == "2024/" && visible[0].is_prefix
            })
        });
        click_selector(vcx, "bucket-row-0");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.prefix == "2024/" && !panel.listing && panel.entries.len() == 3
            })
        });
        assert_eq!(
            filter_value(&panel, vcx),
            "",
            "navigating into a folder clears the filter"
        );

        // Inside a prefix, filtered entries keep the `..` parent row at index 0.
        focus_filter_and_type(&panel, vcx, "notes");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                let query = panel.filter_query(cx);
                let visible = panel.visible_entries(&query);
                visible.len() == 1 && visible[0].key == "2024/notes.txt"
            })
        });
        render(vcx);
        assert!(
            vcx.debug_bounds("bucket-row-parent").is_some(),
            "the .. parent row stays visible at index 0 inside a prefix"
        );
        assert!(
            vcx.debug_bounds("bucket-row-1").is_some(),
            "the filtered object renders after the .. parent row"
        );
        assert!(
            vcx.debug_bounds("bucket-row-2").is_none(),
            "filtered-out entries are not rendered"
        );
    }

    #[gpui_kit::test]
    fn clicking_a_filtered_object_selects_the_exact_entry(cx: &mut TestAppContext) {
        let (panel, vcx, _) = build_panel_with_options(cx, false, false, true);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.prefix.is_empty() && !panel.listing && panel.entries.len() == 3
            })
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.navigate("2024/".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.prefix == "2024/" && !panel.listing && panel.entries.len() == 3
            })
        });

        // `2024/notes.txt` is raw entry index 2, filtered index 0 and row index 1 after `..`.
        focus_filter_and_type(&panel, vcx, "notes");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                let query = panel.filter_query(cx);
                panel.visible_entries(&query).len() == 1
            })
        });
        render(vcx);
        assert!(vcx.debug_bounds("bucket-row-parent").is_some());
        click_selector(vcx, "bucket-row-1");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.selected.as_deref() == Some("2024/notes.txt") && panel.preview.is_some()
            })
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.prefix.clone()),
            "2024/",
            "clicking a filtered object must not navigate into another entry"
        );
        assert_eq!(
            filter_value(&panel, vcx),
            "notes",
            "selecting an object keeps the active filter"
        );
    }

    #[gpui_kit::test]
    fn navigating_up_clears_the_filter(cx: &mut TestAppContext) {
        let (panel, vcx, _) = build_panel_with_options(cx, false, false, true);
        settle(vcx, |vcx| root_ready(&panel, vcx));

        // Enter the folder, filter, then click the `..` parent row.
        click_selector(vcx, "bucket-row-0");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.prefix == "2024/" && !panel.listing && panel.entries.len() == 3
            })
        });
        focus_filter_and_type(&panel, vcx, "notes");
        render(vcx);
        click_selector(vcx, "bucket-row-parent");
        settle(vcx, |vcx| root_ready(&panel, vcx));
        assert_eq!(
            filter_value(&panel, vcx),
            "",
            "clicking the .. parent row clears the filter"
        );

        // Enter again, filter, then use the toolbar Up button.
        click_selector(vcx, "bucket-row-0");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.prefix == "2024/" && !panel.listing && panel.entries.len() == 3
            })
        });
        focus_filter_and_type(&panel, vcx, "notes");
        render(vcx);
        vcx.update(|window, cx| window.click("bucket-up", cx));
        settle(vcx, |vcx| root_ready(&panel, vcx));
        assert_eq!(
            filter_value(&panel, vcx),
            "",
            "the toolbar Up button clears the filter"
        );

        // Enter again, filter, then navigate up with Backspace while the panel has focus.
        click_selector(vcx, "bucket-row-0");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.prefix == "2024/" && !panel.listing && panel.entries.len() == 3
            })
        });
        focus_filter_and_type(&panel, vcx, "notes");
        let focus_handle = panel.read_with(vcx, |panel, _| panel.focus_handle.clone());
        vcx.update(|window, cx| {
            focus_handle.focus(window, cx);
            window.press("backspace", cx);
        });
        settle(vcx, |vcx| root_ready(&panel, vcx));
        assert_eq!(
            filter_value(&panel, vcx),
            "",
            "Backspace navigation clears the filter"
        );
    }

    #[gpui_kit::test]
    fn backspace_in_the_focused_filter_edits_text_instead_of_navigating_up(
        cx: &mut TestAppContext,
    ) {
        let (panel, vcx, _) = build_panel_with_options(cx, false, false, true);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.prefix.is_empty() && !panel.listing && panel.entries.len() == 3
            })
        });
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.navigate("2024/".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.prefix == "2024/" && !panel.listing && panel.entries.len() == 3
            })
        });

        focus_filter_and_type(&panel, vcx, "notes");
        assert_eq!(filter_value(&panel, vcx), "notes");

        vcx.update(|window, cx| window.press("backspace", cx));
        settle(vcx, |vcx| filter_value(&panel, vcx) == "note");
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.prefix.clone()),
            "2024/",
            "Backspace while the filter is focused must edit its text, not navigate up"
        );

        vcx.update(|window, cx| {
            for _ in 0..8 {
                window.press("backspace", cx);
            }
        });
        settle(vcx, |vcx| filter_value(&panel, vcx).is_empty());
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.prefix.clone()),
            "2024/",
            "deleting the whole filter keeps the current prefix"
        );
    }

    #[gpui_kit::test]
    fn empty_filter_state_offers_clear_filter(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        settle(vcx, |vcx| root_ready(&panel, vcx));

        focus_filter_and_type(&panel, vcx, "zzz-no-match");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                let query = panel.filter_query(cx);
                panel.visible_entries(&query).is_empty()
            })
        });
        render(vcx);
        assert!(
            vcx.debug_bounds("bucket-empty-filter").is_some(),
            "a zero-match filter shows the dedicated empty-filter state"
        );
        assert!(
            vcx.debug_bounds("bucket-empty").is_none(),
            "the empty-filter state replaces the empty-prefix message"
        );
        click_selector(vcx, "bucket-clear-filter");
        settle(vcx, |vcx| filter_value(&panel, vcx).is_empty());
        render(vcx);
        assert!(
            vcx.debug_bounds("bucket-row-0").is_some(),
            "clearing the filter restores the object list"
        );
    }

    #[gpui_kit::test]
    fn filtering_keeps_the_previewed_object_selected(cx: &mut TestAppContext) {
        let (panel, vcx) = build_panel(cx);
        settle(vcx, |vcx| root_ready(&panel, vcx));
        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_object("data.json".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| panel.preview.is_some())
        });

        focus_filter_and_type(&panel, vcx, "cat");
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, cx| {
                let query = panel.filter_query(cx);
                panel.visible_entries(&query).len() == 1
            })
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.selected.clone()),
            Some("data.json".to_string()),
            "filtering out the previewed object does not drop its selection"
        );
        assert!(panel.read_with(vcx, |panel, _| matches!(
            panel.preview,
            Some(Preview::Text {
                language: Some("json"),
                ..
            })
        )));
    }

    #[gpui_kit::test]
    fn restored_panel_preserves_bucket_and_prefix_across_the_first_connect(
        cx: &mut TestAppContext,
    ) {
        let uploads = Arc::new(AtomicUsize::new(0));
        let get_limits = Arc::new(Mutex::new(Vec::new()));
        cx.executor().allow_parking();
        cx.update(|cx| {
            test_support::install_services(
                cx,
                Arc::new(FakeStoreFactory {
                    uploads,
                    with_pdf: false,
                    with_csv: false,
                    guid_object: false,
                    nested_prefix: false,
                    get_limits,
                }),
            )
        });

        let captured: Rc<RefCell<Option<Entity<BucketPanel>>>> = Rc::default();
        let capture = captured.clone();
        let (_, vcx) = cx.add_window_view(move |window, cx| {
            let profile = profile();
            let profiles = cx.new(|_| ProfilesModel::new(vec![profile.clone()], None));
            let connections = cx.new(|_| ConnectionManager::new(profiles.clone()));
            let panel = cx.new(|cx| {
                BucketPanel::restored(
                    profile,
                    profiles,
                    connections,
                    "photos".to_string(),
                    "2024/".to_string(),
                    window,
                    cx,
                )
            });
            capture.borrow_mut().replace(panel.clone());
            Root::new(panel, window, cx)
        });
        let panel = captured
            .borrow_mut()
            .take()
            .expect("the window builds the bucket panel");
        let id = panel.read_with(vcx, |panel, _| panel.profile.id);
        let connections = panel.read_with(vcx, |panel, _| panel.connections.clone());

        vcx.run_until_parked();
        assert_eq!(
            connections.read_with(vcx, |manager, _| manager.status(id)),
            ConnectionStatus::Idle,
            "building a restored panel must not connect"
        );
        assert_eq!(
            connections.read_with(vcx, |manager, _| manager.lease_count(id)),
            1
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.bucket.clone()),
            "photos"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.prefix.clone()),
            "2024/"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.saved_tab(cx)),
            SavedTab::Bucket {
                connection_id: id,
                bucket: "photos".to_string(),
                prefix: "2024/".to_string()
            }
        );

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| panel.set_active(true, window, cx));
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.bucket == "photos"
                    && panel.prefix == "2024/"
                    && panel.buckets.len() == 2
                    && !panel.listing
            })
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.bucket.clone()),
            "photos",
            "the saved bucket must be kept when the server lists it"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, _| panel.prefix.clone()),
            "2024/",
            "the first connect must preserve the restored prefix instead of resetting it"
        );
        assert_eq!(
            panel.read_with(vcx, |panel, cx| panel.saved_tab(cx)),
            SavedTab::Bucket {
                connection_id: id,
                bucket: "photos".to_string(),
                prefix: "2024/".to_string()
            }
        );
    }

    #[gpui_kit::test]
    fn csv_preview_defaults_to_table_mode_and_toggles_to_raw(cx: &mut TestAppContext) {
        let (panel, vcx, _) = build_panel_with_csv(cx);
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                panel.prefix.is_empty() && !panel.listing && panel.entries.len() == 4
            })
        });

        vcx.update(|window, cx| {
            panel.update(cx, |panel, cx| {
                panel.select_object("users.csv".to_string(), window, cx);
            });
        });
        settle(vcx, |vcx| {
            panel.read_with(vcx, |panel, _| {
                matches!(
                    &panel.preview,
                    Some(Preview::Text {
                        table: Some(table),
                        raw_view: false,
                        ..
                    }) if table.rows.len() == 2 && table.column_count() == 3
                )
            })
        });
        assert_eq!(
            panel.read_with(vcx, |panel, _| match &panel.preview {
                Some(Preview::Text { text, .. }) => text.clone(),
                _ => String::new(),
            }),
            CSV_SAMPLE,
            "the raw CSV text stays available for copy and raw mode"
        );

        render(vcx);
        assert!(
            vcx.debug_bounds("bucket-preview-csv").is_some(),
            "the CSV preview pane is painted"
        );
        assert!(
            vcx.debug_bounds("bucket-preview-csv-table").is_some(),
            "the Table toggle is painted"
        );
        assert!(
            vcx.debug_bounds("bucket-preview-csv-raw").is_some(),
            "the Raw toggle is painted"
        );
        assert!(
            vcx.debug_bounds("bucket-preview-csv-table-body").is_some(),
            "table mode renders the parsed CSV grid by default"
        );
        assert!(
            vcx.debug_bounds("bucket-preview-text").is_none(),
            "table mode does not render the raw text body"
        );

        click_selector(vcx, "bucket-preview-copy");
        let clipboard = vcx
            .update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()))
            .expect("clipboard text");
        assert_eq!(clipboard, CSV_SAMPLE, "Copy copies the raw CSV text");

        click_selector(vcx, "bucket-preview-csv-raw");
        assert!(panel.read_with(vcx, |panel, _| matches!(
            panel.preview,
            Some(Preview::Text { raw_view: true, .. })
        )));
        render(vcx);
        assert!(
            vcx.debug_bounds("bucket-preview-csv-table-body").is_none(),
            "raw mode hides the parsed table"
        );
        assert!(
            vcx.debug_bounds("bucket-preview-text").is_some(),
            "raw mode renders the raw CSV text body"
        );

        click_selector(vcx, "bucket-preview-csv-table");
        assert!(panel.read_with(vcx, |panel, _| matches!(
            panel.preview,
            Some(Preview::Text {
                raw_view: false,
                ..
            })
        )));
        render(vcx);
        assert!(
            vcx.debug_bounds("bucket-preview-csv-table-body").is_some(),
            "switching back to Table restores the parsed grid"
        );
        assert!(
            vcx.debug_bounds("bucket-preview-text").is_none(),
            "switching back to Table hides the raw text body"
        );
    }
}
