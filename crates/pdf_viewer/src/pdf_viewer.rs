mod page_content;
mod page_layout;
mod pdf_document;

use std::{
    ops::Range,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow};
use collections::HashMap;
use editor::{
    Editor, EditorEvent, EditorSettings, EditorSettingsScrollbarProxy, RevealInFileManager,
    actions::{Copy, SelectAll},
    items::entry_git_aware_label_color,
};
use file_icons::FileIcons;
use fs::MTime;
use gpui::{
    AnyElement, App, AvailableSpace, Bounds, ClickEvent, ClipboardItem, Context, DispatchPhase,
    Element, ElementId, Entity, EventEmitter, FocusHandle, Focusable, Font, GlobalElementId, Hsla,
    InspectorElementId, IntoElement, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ObjectFit, PinchEvent, Pixels, Point, Render, RenderImage, ScrollDelta,
    ScrollEvent, ScrollHandle, Size, Style, Subscription, Task, WeakEntity, Window, actions, div,
    img, point, px, size,
};
use page_content::LinkTarget;
use page_layout::{DetailRegion, DocumentPosition, PAGE_MARGIN, PageLayout, Zoom};
use pdf_document::{ParsedPdf, PdfDocument};
use persistence::PdfViewerDb;
use project::{
    Project, ProjectEntryId, ProjectPath, Worktree, git_store::GitStoreEvent, search::SearchQuery,
};
use settings::{SeedQuerySetting, Settings};
use theme_settings::ThemeSettings;
use ui::{ScrollAxes, Scrollbars, Tooltip, WithScrollbar as _, prelude::*};
use util::{ResultExt as _, paths::PathExt as _};
use workspace::{
    ItemId, ItemSettings, Pane, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView, Workspace,
    WorkspaceId, delete_unloaded_items,
    invalid_item_view::InvalidItemView,
    item::{
        HighlightedText, Item, ItemBufferKind, ItemEvent, ItemHandle, ProjectItem,
        SerializableItem, TabContentParams,
    },
    searchable::{
        Direction, SearchEvent, SearchOptions, SearchToken, SearchableItem, SearchableItemHandle,
    },
};

actions!(
    pdf_viewer,
    [
        /// Zooms in the document.
        ZoomIn,
        /// Zooms out the document.
        ZoomOut,
        /// Resets the zoom to 100%.
        ResetZoom,
        /// Fits the pages to the width of the view.
        FitToWidth,
        /// Goes to the next page.
        NextPage,
        /// Goes to the previous page.
        PreviousPage,
        /// Scrolls up by one line.
        ScrollUp,
        /// Scrolls down by one line.
        ScrollDown,
        /// Scrolls up by one screen.
        ScrollPageUp,
        /// Scrolls down by one screen.
        ScrollPageDown,
        /// Scrolls to the start of the document.
        ScrollToTop,
        /// Scrolls to the end of the document.
        ScrollToBottom,
    ]
);

const ZOOM_STEP: f32 = 1.1;
const SCROLL_LINE_HEIGHT: Pixels = px(48.0);
/// Pages that are only passed by while scrolling or zooming aren't worth rendering.
const RENDER_DEBOUNCE: Duration = Duration::from_millis(50);
/// How much of the surroundings of the viewport is rendered along with it for
/// pages that are too large to be rendered at once, relative to its size.
const DETAIL_OVERSCAN: f32 = 0.25;
const AUTOSCROLL_INTERVAL: Duration = Duration::from_millis(16);

pub fn init(cx: &mut App) {
    workspace::register_project_item::<PdfView>(cx);
    workspace::register_serializable_item::<PdfView>(cx);
}

pub enum PdfItemEvent {
    FileChanged,
    Reloaded,
}

/// A PDF file that is opened in a project.
pub struct PdfItem {
    project: WeakEntity<Project>,
    project_path: ProjectPath,
    entry_id: Option<ProjectEntryId>,
    mtime: Option<MTime>,
    is_deleted: bool,
    /// `None` until the password was entered if the document is protected.
    document: Option<Arc<PdfDocument>>,
    document_version: usize,
    /// Only kept in memory, to reload the document when the file changes.
    password: Option<String>,
    reload_task: Option<Task<()>>,
    _worktree_subscription: Subscription,
}

impl EventEmitter<PdfItemEvent> for PdfItem {}

impl PdfItem {
    fn open(
        project: &Entity<Project>,
        project_path: ProjectPath,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let Some(worktree) = project
            .read(cx)
            .worktree_for_id(project_path.worktree_id, cx)
        else {
            return Task::ready(Err(anyhow!("no such worktree")));
        };

        // Read the modification time before the contents, so that a write that
        // happens in between causes a reload rather than being missed.
        let mtime = worktree
            .read(cx)
            .entry_for_path(&project_path.path)
            .and_then(|entry| entry.mtime);
        let load_document = Self::load_document(project, &project_path, None, cx);
        let project = project.downgrade();
        cx.spawn(async move |cx| {
            let document = load_document.await?;
            Ok(cx.new(|cx| {
                let entry = worktree.read(cx).entry_for_path(&project_path.path);
                let mut this = Self {
                    project,
                    entry_id: entry.map(|entry| entry.id),
                    mtime: mtime.or_else(|| entry?.mtime),
                    project_path,
                    is_deleted: false,
                    document,
                    document_version: 0,
                    password: None,
                    reload_task: None,
                    _worktree_subscription: cx.subscribe(
                        &worktree,
                        |this: &mut Self, worktree, event, cx| {
                            if let worktree::Event::UpdatedEntries(_) = event {
                                this.sync_with_worktree(&worktree, cx);
                            }
                        },
                    ),
                };
                if this.entry_id.is_some() {
                    this.sync_with_worktree(&worktree, cx);
                }
                this
            }))
        })
    }

    fn load_document(
        project: &Entity<Project>,
        project_path: &ProjectPath,
        password: Option<String>,
        cx: &mut App,
    ) -> Task<Result<Option<Arc<PdfDocument>>>> {
        let load_file =
            project.update(cx, |project, cx| project.load_binary_file(project_path, cx));
        cx.background_spawn(async move {
            Ok(
                match PdfDocument::parse(load_file.await?, password.as_deref())? {
                    ParsedPdf::Document(document) => Some(Arc::new(document)),
                    ParsedPdf::PasswordRequired => None,
                },
            )
        })
    }

    fn set_document(&mut self, document: Arc<PdfDocument>, cx: &mut Context<Self>) {
        self.document = Some(document);
        self.document_version += 1;
        cx.emit(PdfItemEvent::Reloaded);
    }

    /// Returns whether the password was correct.
    fn unlock(&mut self, password: String, cx: &mut Context<Self>) -> Task<Result<bool>> {
        let Some(project) = self.project.upgrade() else {
            return Task::ready(Err(anyhow!("the project was closed")));
        };
        let load_document =
            Self::load_document(&project, &self.project_path, Some(password.clone()), cx);
        cx.spawn(async move |this, cx| {
            let Some(document) = load_document.await? else {
                return Ok(false);
            };
            this.update(cx, |this, cx| {
                this.password = Some(password);
                this.set_document(document, cx);
            })?;
            Ok(true)
        })
    }

    fn sync_with_worktree(&mut self, worktree: &Entity<Worktree>, cx: &mut Context<Self>) {
        let worktree = worktree.read(cx);
        let entry = self
            .entry_id
            .and_then(|entry_id| worktree.entry_for_id(entry_id))
            .or_else(|| worktree.entry_for_path(&self.project_path.path));

        let Some(entry) = entry else {
            if self.entry_id.is_some() && !self.is_deleted {
                self.is_deleted = true;
                cx.emit(PdfItemEvent::FileChanged);
            }
            return;
        };

        let needs_reload = entry.mtime != self.mtime || self.is_deleted;
        let file_changed =
            needs_reload || self.entry_id != Some(entry.id) || self.project_path.path != entry.path;
        self.entry_id = Some(entry.id);
        self.mtime = entry.mtime;
        self.project_path.path = entry.path.clone();
        self.is_deleted = false;

        if file_changed {
            cx.emit(PdfItemEvent::FileChanged);
        }
        if needs_reload {
            self.reload(cx);
        }
    }

    fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(project) = self.project.upgrade() else {
            return;
        };
        let load_document =
            Self::load_document(&project, &self.project_path, self.password.clone(), cx);
        self.reload_task = Some(cx.spawn(async move |this, cx| {
            // Tools that generate PDFs may write them in several steps, so it's
            // expected that this fails until the last one. The previous document
            // stays visible in the meantime.
            let Some(document) = load_document.await.context("reloading PDF").log_err() else {
                return;
            };
            let Some(document) = document else {
                log::warn!("not reloading PDF, because its password changed");
                return;
            };
            this.update(cx, |this, cx| this.set_document(document, cx))
                .log_err();
        }));
    }

    fn file_name(&self, cx: &App) -> SharedString {
        if let Some(file_name) = self.project_path.path.file_name() {
            return file_name.to_string().into();
        }
        // The root of a single-file worktree has an empty path.
        self.project
            .upgrade()
            .and_then(|project| {
                let worktree = project
                    .read(cx)
                    .worktree_for_id(self.project_path.worktree_id, cx)?;
                Some(worktree.read(cx).root_name_str().to_string())
            })
            .unwrap_or_default()
            .into()
    }

    fn abs_path(&self, cx: &App) -> Option<PathBuf> {
        self.project
            .upgrade()?
            .read(cx)
            .absolute_path(&self.project_path, cx)
    }
}

fn is_pdf_file(project: &Entity<Project>, path: &ProjectPath, cx: &App) -> bool {
    let Some(worktree) = project.read(cx).worktree_for_id(path.worktree_id, cx) else {
        return false;
    };
    let worktree_abs_path = worktree.read(cx).abs_path();
    path.path
        .extension()
        .or_else(|| {
            // The root of a single-file worktree has an empty path.
            path.path
                .is_empty()
                .then(|| worktree_abs_path.extension()?.to_str())?
        })
        .is_some_and(|extension| extension.eq_ignore_ascii_case("pdf"))
}

impl project::ProjectItem for PdfItem {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<Result<Entity<Self>>>> {
        is_pdf_file(project, path, cx).then(|| Self::open(project, path.clone(), cx))
    }

    fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
        self.entry_id
    }

    fn project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.project_path.clone())
    }

    fn is_dirty(&self) -> bool {
        false
    }
}

/// Identifies what a bitmap was, or is being, rendered from.
#[derive(Clone, Copy, PartialEq)]
struct RenderKey {
    document_version: usize,
    region: DetailRegion,
}

struct PageRender {
    key: RenderKey,
    /// The most recent bitmap and the region that it covers, which are outdated
    /// while the task is running.
    image: Option<(DetailRegion, Arc<RenderImage>)>,
    has_failed: bool,
    _task: Task<()>,
}

#[derive(Clone, Copy, PartialEq)]
enum RenderLayer {
    Page,
    /// The visible part of a page whose bitmap has a reduced resolution.
    Detail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct TextPosition {
    page_index: usize,
    offset: usize,
}

struct TextSelection {
    /// What was initially selected, which can be an entire word or line.
    anchor: Range<TextPosition>,
    head: TextPosition,
}

impl TextSelection {
    fn range(&self) -> Range<TextPosition> {
        self.anchor.start.min(self.head)..self.anchor.end.max(self.head)
    }
}

struct PasswordPrompt {
    editor: Entity<Editor>,
    error: Option<SharedString>,
    unlock_task: Option<Task<()>>,
}

/// What is restored when Zed is reopened.
#[derive(Clone, Copy, PartialEq)]
struct ViewState {
    position: DocumentPosition,
    zoom: Zoom,
}

pub struct PdfView {
    pdf_item: Entity<PdfItem>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    zoom: Zoom,
    /// The location in the viewport that stays in place when the layout changes.
    zoom_anchor: Option<Point<Pixels>>,
    layout: Option<PageLayout>,
    page_renders: HashMap<usize, PageRender>,
    detail_renders: HashMap<usize, PageRender>,
    password_prompt: Option<PasswordPrompt>,
    /// Where to scroll to once the document is available.
    pending_position: Option<DocumentPosition>,
    last_state: Option<ViewState>,
    selection: Option<TextSelection>,
    is_selecting: bool,
    mouse_position: Point<Pixels>,
    autoscroll_task: Option<Task<()>>,
    search_matches: Vec<Range<TextPosition>>,
    active_match: Option<Range<TextPosition>>,
    _subscriptions: [Subscription; 2],
}

pub enum PdfViewEvent {
    TitleChanged,
    StateChanged,
}

impl EventEmitter<PdfViewEvent> for PdfView {}
impl EventEmitter<SearchEvent> for PdfView {}

impl PdfView {
    fn new(
        pdf_item: Entity<PdfItem>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let git_store = project.read(cx).git_store().clone();
        let subscriptions = [
            cx.subscribe_in(
                &pdf_item,
                window,
                |this, _, event, window, cx| match event {
                    PdfItemEvent::FileChanged => cx.emit(PdfViewEvent::TitleChanged),
                    PdfItemEvent::Reloaded => this.handle_reload(window, cx),
                },
            ),
            cx.subscribe(&git_store, |_, _, event, cx| {
                if matches!(event, GitStoreEvent::DiffBaseChanged(_)) {
                    cx.emit(PdfViewEvent::TitleChanged);
                }
            }),
        ];
        let password_prompt = pdf_item
            .read(cx)
            .document
            .is_none()
            .then(|| PasswordPrompt {
                editor: cx.new(|cx| {
                    let mut editor = Editor::single_line(window, cx);
                    editor.set_masked(true, cx);
                    editor.set_placeholder_text("Password", window, cx);
                    editor
                }),
                error: None,
                unlock_task: None,
            });

        Self {
            pdf_item,
            project,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            zoom: Zoom::Automatic,
            zoom_anchor: None,
            layout: None,
            page_renders: HashMap::default(),
            detail_renders: HashMap::default(),
            password_prompt,
            pending_position: None,
            last_state: None,
            selection: None,
            is_selecting: false,
            mouse_position: Point::default(),
            autoscroll_task: None,
            search_matches: Vec::new(),
            active_match: None,
            _subscriptions: subscriptions,
        }
    }

    fn handle_reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(password_prompt) = self.password_prompt.take()
            && password_prompt
                .editor
                .focus_handle(cx)
                .contains_focused(window, cx)
        {
            self.focus_handle.focus(window, cx);
        }
        // These refer to the text of the previous document.
        self.selection = None;
        self.is_selecting = false;
        self.search_matches.clear();
        self.active_match = None;
        cx.emit(SearchEvent::MatchesInvalidated);
        cx.notify();
    }

    fn submit_password(&mut self, cx: &mut Context<Self>) {
        let Some(password_prompt) = &mut self.password_prompt else {
            return;
        };
        let password = password_prompt.editor.read(cx).text(cx);
        let unlock = self
            .pdf_item
            .update(cx, |pdf_item, cx| pdf_item.unlock(password, cx));
        password_prompt.error = None;
        password_prompt.unlock_task = Some(cx.spawn(async move |this, cx| {
            let error = match unlock.await {
                Ok(true) => return,
                Ok(false) => "Incorrect password".into(),
                Err(error) => format!("{error:#}").into(),
            };
            this.update(cx, |this, cx| {
                if let Some(password_prompt) = &mut this.password_prompt {
                    password_prompt.error = Some(error);
                    password_prompt.unlock_task = None;
                    cx.notify();
                }
            })
            .log_err();
        }));
        cx.notify();
    }

    fn document(&self, cx: &App) -> Option<Arc<PdfDocument>> {
        self.pdf_item.read(cx).document.clone()
    }

    fn page_count(&self, cx: &App) -> usize {
        self.document(cx)
            .map_or(0, |document| document.page_sizes().len())
    }

    fn current_page(&self) -> usize {
        let top = -self.scroll_handle.offset().y;
        let viewport_height = self.scroll_handle.bounds().size.height;
        self.layout.as_ref().map_or(0, |layout| {
            layout.most_visible_page(top, top + viewport_height)
        })
    }

    fn zoom_level(&self) -> f32 {
        self.layout.as_ref().map_or(1.0, |layout| layout.zoom_level)
    }

    fn set_zoom(&mut self, zoom: Zoom, anchor: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        let viewport = self.scroll_handle.bounds();
        self.zoom = zoom;
        self.zoom_anchor = Some(anchor.unwrap_or(viewport.center()) - viewport.origin);
        cx.notify();
    }

    fn zoom_by(&mut self, factor: f32, anchor: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        // Several events can arrive before the layout reflects the first one.
        let zoom_level = match self.zoom {
            Zoom::Level(level) => level,
            Zoom::Automatic | Zoom::FitToWidth => self.zoom_level(),
        };
        let zoom_level = (zoom_level * factor).clamp(page_layout::MIN_ZOOM, page_layout::MAX_ZOOM);
        self.set_zoom(Zoom::Level(zoom_level), anchor, cx);
    }

    fn zoom_in(&mut self, _: &ZoomIn, _: &mut Window, cx: &mut Context<Self>) {
        self.zoom_by(ZOOM_STEP, None, cx);
    }

    fn zoom_out(&mut self, _: &ZoomOut, _: &mut Window, cx: &mut Context<Self>) {
        self.zoom_by(1.0 / ZOOM_STEP, None, cx);
    }

    fn reset_zoom(&mut self, _: &ResetZoom, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(Zoom::Level(1.0), None, cx);
    }

    fn fit_to_width(&mut self, _: &FitToWidth, _: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(Zoom::FitToWidth, None, cx);
    }

    fn go_to_page(&mut self, page_index: usize, cx: &mut Context<Self>) {
        let Some(page) = self
            .layout
            .as_ref()
            .and_then(|layout| layout.pages.get(page_index))
        else {
            return;
        };
        let offset = point(self.scroll_handle.offset().x, PAGE_MARGIN - page.top());
        self.scroll_handle.set_offset(offset);
        cx.notify();
    }

    fn next_page(&mut self, _: &NextPage, _: &mut Window, cx: &mut Context<Self>) {
        self.go_to_page(self.current_page() + 1, cx);
    }

    fn previous_page(&mut self, _: &PreviousPage, _: &mut Window, cx: &mut Context<Self>) {
        self.go_to_page(self.current_page().saturating_sub(1), cx);
    }

    fn scroll_by(&mut self, distance: Pixels, cx: &mut Context<Self>) {
        let offset = self.scroll_handle.offset();
        self.scroll_handle
            .set_offset(point(offset.x, offset.y - distance));
        cx.notify();
    }

    fn scroll_up(&mut self, _: &ScrollUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(-SCROLL_LINE_HEIGHT, cx);
    }

    fn scroll_down(&mut self, _: &ScrollDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(SCROLL_LINE_HEIGHT, cx);
    }

    fn scroll_page_up(&mut self, _: &ScrollPageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(-self.scroll_handle.bounds().size.height, cx);
    }

    fn scroll_page_down(&mut self, _: &ScrollPageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_by(self.scroll_handle.bounds().size.height, cx);
    }

    fn scroll_to_top(&mut self, _: &ScrollToTop, _: &mut Window, cx: &mut Context<Self>) {
        let offset = self.scroll_handle.offset();
        self.scroll_handle.set_offset(point(offset.x, px(0.0)));
        cx.notify();
    }

    fn scroll_to_bottom(&mut self, _: &ScrollToBottom, _: &mut Window, cx: &mut Context<Self>) {
        let Some(layout) = &self.layout else {
            return;
        };
        let viewport_height = self.scroll_handle.bounds().size.height;
        let offset = self.scroll_handle.offset();
        self.scroll_handle
            .set_offset(point(offset.x, viewport_height - layout.size.height));
        cx.notify();
    }

    fn reveal_in_file_manager(
        &mut self,
        _: &RevealInFileManager,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.project.read(cx).is_local()
            && let Some(path) = self.pdf_item.read(cx).abs_path(cx)
        {
            self.project
                .update(cx, |project, cx| project.reveal_path(&path, cx));
        }
    }

    fn viewport(&self) -> Bounds<Pixels> {
        Bounds::new(
            -self.scroll_handle.offset(),
            self.scroll_handle.bounds().size,
        )
    }

    /// The bounds of a page and the factor by which its points are scaled.
    fn page_placement(&self, page_index: usize, cx: &App) -> Option<(Bounds<Pixels>, f32)> {
        let page = *self.layout.as_ref()?.pages.get(page_index)?;
        let page_size = *self.document(cx)?.page_sizes().get(page_index)?;
        Some((page, f32::from(page.size.width) / page_size.width))
    }

    /// Finds the page closest to a location in the window, and the corresponding
    /// location within that page.
    fn page_location_at(&self, location: Point<Pixels>, cx: &App) -> Option<(usize, Point<f32>)> {
        let location = location - self.scroll_handle.bounds().origin - self.scroll_handle.offset();
        let page_index = self.layout.as_ref()?.position_at(location)?.page_index;
        let (page, scale) = self.page_placement(page_index, cx)?;
        let location = location - page.origin;
        Some((
            page_index,
            point(f32::from(location.x) / scale, f32::from(location.y) / scale),
        ))
    }

    fn text_position_at(&self, location: Point<Pixels>, cx: &App) -> Option<TextPosition> {
        let (page_index, location) = self.page_location_at(location, cx)?;
        let offset = self
            .document(cx)?
            .loaded_page_content(page_index)
            .and_then(|content| content.offset_at(location))
            .unwrap_or(0);
        Some(TextPosition { page_index, offset })
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.focus_handle.focus(window, cx);
        cx.notify();
        let Some(head) = self.text_position_at(event.position, cx) else {
            self.selection = None;
            return;
        };
        self.is_selecting = true;
        self.mouse_position = event.position;
        if event.modifiers.shift
            && let Some(selection) = &mut self.selection
        {
            selection.head = head;
            return;
        }

        let selected_offsets = self
            .page_location_at(event.position, cx)
            .zip(self.document(cx))
            .and_then(|((page_index, location), document)| {
                let content = document.loaded_page_content(page_index)?;
                match event.click_count {
                    0 | 1 => None,
                    2 => content.word_at(location),
                    _ => content.line_at(location),
                }
            })
            .unwrap_or(head.offset..head.offset);
        let position = |offset| TextPosition { offset, ..head };
        self.selection = Some(TextSelection {
            anchor: position(selected_offsets.start)..position(selected_offsets.end),
            head: position(selected_offsets.end),
        });
    }

    fn handle_selection_drag(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.pressed_button != Some(MouseButton::Left) {
            self.finish_selection(cx);
            return;
        }
        self.mouse_position = event.position;
        self.extend_selection(cx);

        let bounds = self.scroll_handle.bounds();
        if bounds.contains(&event.position) {
            self.autoscroll_task = None;
        } else if self.autoscroll_task.is_none() {
            self.autoscroll_task = Some(cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(AUTOSCROLL_INTERVAL).await;
                    if this.update(cx, |this, cx| this.autoscroll(cx)).is_err() {
                        break;
                    }
                }
            }));
        }
    }

    fn extend_selection(&mut self, cx: &mut Context<Self>) {
        if let Some(head) = self.text_position_at(self.mouse_position, cx)
            && let Some(selection) = &mut self.selection
        {
            selection.head = head;
            cx.notify();
        }
    }

    /// Scrolls towards the mouse while it is outside of the view.
    fn autoscroll(&mut self, cx: &mut Context<Self>) {
        const MAX_DISTANCE: Pixels = px(60.0);

        let bounds = self.scroll_handle.bounds();
        let distance_outside = |position: Pixels, start: Pixels, end: Pixels| {
            let distance = (position - end).max(px(0.0)) - (start - position).max(px(0.0));
            (distance / 3.0).clamp(-MAX_DISTANCE, MAX_DISTANCE)
        };
        let distance = point(
            distance_outside(self.mouse_position.x, bounds.left(), bounds.right()),
            distance_outside(self.mouse_position.y, bounds.top(), bounds.bottom()),
        );
        self.scroll_to(self.viewport().origin + distance, cx);
        self.extend_selection(cx);
    }

    fn finish_selection(&mut self, cx: &mut Context<Self>) {
        self.is_selecting = false;
        self.autoscroll_task = None;
        cx.notify();
    }

    fn selected_range(&self) -> Option<Range<TextPosition>> {
        let range = self.selection.as_ref()?.range();
        (range.start < range.end).then_some(range)
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        let Some(last_page) = self.page_count(cx).checked_sub(1) else {
            return;
        };
        let start = TextPosition {
            page_index: 0,
            offset: 0,
        };
        self.selection = Some(TextSelection {
            anchor: start..start,
            head: TextPosition {
                page_index: last_page,
                offset: usize::MAX,
            },
        });
        cx.notify();
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let (Some(range), Some(document)) = (self.selected_range(), self.document(cx)) else {
            return;
        };
        let text = cx.background_spawn(async move {
            (range.start.page_index..=range.end.page_index)
                .filter_map(|page_index| {
                    let offsets = offsets_in_page(&range, page_index)?;
                    let content = document.page_content(page_index);
                    Some(content.text_in_range(offsets).to_string())
                })
                .collect::<Vec<_>>()
                .join("\n")
        });
        cx.spawn(async move |_, cx| {
            let text = text.await;
            if !text.is_empty() {
                cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(text)));
            }
        })
        .detach();
    }

    /// Scrolls such that the location is in the top left corner, if possible.
    fn scroll_to(&mut self, location: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(layout) = &self.layout else {
            return;
        };
        let viewport_size = self.scroll_handle.bounds().size;
        let clamp = |position: Pixels, content: Pixels, viewport: Pixels| {
            position.min(content - viewport).max(px(0.0))
        };
        self.scroll_handle.set_offset(-point(
            clamp(location.x, layout.size.width, viewport_size.width),
            clamp(location.y, layout.size.height, viewport_size.height),
        ));
        cx.notify();
    }

    fn scroll_to_text(&mut self, range: &Range<TextPosition>, cx: &mut Context<Self>) {
        let page_index = range.start.page_index;
        let Some(text_bounds) = self
            .document(cx)
            .zip(offsets_in_page(range, page_index))
            .and_then(|(document, offsets)| {
                let content = document.loaded_page_content(page_index)?.clone();
                content.text_bounds(&offsets).into_iter().next()
            })
        else {
            return;
        };
        let Some((page, scale)) = self.page_placement(page_index, cx) else {
            return;
        };
        let text_bounds = scale_bounds(text_bounds, scale) + page.origin;

        let viewport = self.viewport();
        let mut location = viewport.origin;
        if text_bounds.top() < viewport.top() || text_bounds.bottom() > viewport.bottom() {
            location.y = text_bounds.top() - viewport.size.height / 3.0;
        }
        if text_bounds.left() < viewport.left() || text_bounds.right() > viewport.right() {
            location.x = text_bounds.left() - viewport.size.width / 3.0;
        }
        self.scroll_to(location, cx);
    }

    fn follow_link(&mut self, target: &LinkTarget, cx: &mut Context<Self>) {
        // Releasing the mouse after selecting text isn't a click on the link.
        if self.selected_range().is_some() {
            return;
        }
        match target {
            LinkTarget::Url(url) => {
                if is_safe_url(url) {
                    cx.open_url(url);
                } else {
                    log::warn!("not opening link in PDF with an unsupported scheme: {url}");
                }
            }
            LinkTarget::Page { page_index, top } => {
                if let Some(top) = top
                    && let Some((page, scale)) = self.page_placement(*page_index, cx)
                {
                    let top = px(top * scale).clamp(px(0.0), page.size.height);
                    let left = self.viewport().left();
                    self.scroll_to(point(left, page.top() + top), cx);
                } else {
                    self.go_to_page(*page_index, cx);
                }
            }
        }
    }

    fn handle_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !event.modifiers.control && !event.modifiers.platform {
            return;
        }
        let delta: f32 = match event.delta {
            ScrollDelta::Pixels(delta) => delta.y.into(),
            ScrollDelta::Lines(delta) => delta.y * f32::from(window.line_height()),
        };
        let factor = 1.0 + delta.abs() * 0.01;
        self.zoom_by(
            if delta > 0.0 { factor } else { 1.0 / factor },
            Some(event.position),
            cx,
        );
        cx.stop_propagation();
    }

    fn handle_pinch(&mut self, event: &PinchEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.zoom_by(1.0 + event.delta, Some(event.position), cx);
    }

    fn update_layout(
        &mut self,
        viewport_size: Size<Pixels>,
        scale_factor: f32,
        cx: &mut Context<Self>,
    ) {
        let anchor = self
            .zoom_anchor
            .take()
            .unwrap_or(point(viewport_size.width / 2.0, px(0.0)));
        let Some(document) = self.document(cx) else {
            return;
        };
        let layout = PageLayout::new(
            document.page_sizes(),
            self.zoom,
            viewport_size,
            scale_factor,
        );
        if self.layout.as_ref() == Some(&layout) {
            return;
        }

        if let Some(location) = self
            .pending_position
            .take()
            .and_then(|position| layout.location_of(position))
        {
            let left = (layout.size.width - viewport_size.width) / 2.0;
            self.scroll_handle.set_offset(-point(left, location.y));
        } else if let Some(location) = self
            .layout
            .as_ref()
            .and_then(|previous_layout| {
                previous_layout.position_at(anchor - self.scroll_handle.offset())
            })
            .and_then(|position| layout.location_of(position))
        {
            self.scroll_handle.set_offset(anchor - location);
        }
        self.layout = Some(layout);

        // The toolbar shows the page and zoom level, but was already rendered in
        // this frame. Notifying has no effect while drawing.
        let this = cx.weak_entity();
        cx.defer(move |cx| {
            this.update(cx, |_, cx| cx.notify()).ok();
        });
    }

    fn update_renders(
        &mut self,
        visible_pages: Range<usize>,
        nearby_pages: Range<usize>,
        viewport: Bounds<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.page_renders
            .retain(|page_index, _| nearby_pages.contains(page_index));
        self.detail_renders
            .retain(|page_index, _| visible_pages.contains(page_index));

        let pdf_item = self.pdf_item.read(cx);
        let document_version = pdf_item.document_version;
        let (Some(layout), Some(document)) = (&self.layout, pdf_item.document.clone()) else {
            return;
        };

        let hidden_pages = nearby_pages.filter(|page_index| !visible_pages.contains(page_index));
        for page_index in visible_pages.clone().chain(hidden_pages) {
            let Some(page_size) = layout.bitmap_size(page_index) else {
                continue;
            };
            let key = RenderKey {
                document_version,
                region: DetailRegion {
                    page_size,
                    bounds: Bounds::new(Point::default(), page_size),
                },
            };
            let previous = self.page_renders.get(&page_index);
            if previous.is_none_or(|page_render| page_render.key != key) {
                let image = previous.and_then(|page_render| page_render.image.clone());
                let page_render = Self::render_page(
                    document.clone(),
                    page_index,
                    key,
                    image,
                    RenderLayer::Page,
                    cx,
                );
                self.page_renders.insert(page_index, page_render);
            }
        }

        for page_index in visible_pages {
            let Some((visible_region, region)) = layout
                .detail_region(page_index, viewport, 0.0)
                .zip(layout.detail_region(page_index, viewport, DETAIL_OVERSCAN))
            else {
                self.detail_renders.remove(&page_index);
                continue;
            };
            let previous = self.detail_renders.get(&page_index);
            if previous.is_some_and(|detail_render| {
                detail_render.key.document_version == document_version
                    && detail_render.key.region.contains(&visible_region)
            }) {
                continue;
            }
            let key = RenderKey {
                document_version,
                region,
            };
            let image = previous.and_then(|detail_render| detail_render.image.clone());
            let detail_render = Self::render_page(
                document.clone(),
                page_index,
                key,
                image,
                RenderLayer::Detail,
                cx,
            );
            self.detail_renders.insert(page_index, detail_render);
        }
    }

    fn render_page(
        document: Arc<PdfDocument>,
        page_index: usize,
        key: RenderKey,
        previous_image: Option<(DetailRegion, Arc<RenderImage>)>,
        layer: RenderLayer,
        cx: &mut Context<Self>,
    ) -> PageRender {
        let task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RENDER_DEBOUNCE).await;
            let image = cx
                .background_spawn({
                    let document = document.clone();
                    async move {
                        document.render_page(page_index, key.region.page_size, key.region.bounds)
                    }
                })
                .await
                .with_context(|| format!("rendering page {}", page_index + 1))
                .log_err();
            let is_content_loaded = document.loaded_page_content(page_index).is_some();
            this.update(cx, |this, cx| {
                let renders = match layer {
                    RenderLayer::Page => &mut this.page_renders,
                    RenderLayer::Detail => &mut this.detail_renders,
                };
                if let Some(page_render) = renders.get_mut(&page_index) {
                    page_render.has_failed = image.is_none();
                    page_render.image = image.map(|image| (key.region, Arc::new(image)));
                    cx.notify();
                }
            })
            .log_err();

            if !is_content_loaded {
                cx.background_spawn(async move {
                    document.page_content(page_index);
                })
                .await;
                this.update(cx, |_, cx| cx.notify()).log_err();
            }
        });
        PageRender {
            key,
            image: previous_image,
            has_failed: false,
            _task: task,
        }
    }

    fn update_state(&mut self, cx: &mut Context<Self>) {
        let viewport = self.viewport();
        let top_center = point(viewport.center().x, viewport.top());
        let Some(position) = self
            .layout
            .as_ref()
            .and_then(|layout| layout.position_at(top_center))
        else {
            return;
        };
        let state = ViewState {
            position,
            zoom: self.zoom,
        };
        if self.last_state != Some(state) {
            self.last_state = Some(state);
            cx.emit(PdfViewEvent::StateChanged);
        }
    }

    fn render_pages(
        &mut self,
        viewport_size: Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.update_layout(viewport_size, window.scale_factor(), cx);
        let Some((layout, document)) = self.layout.as_ref().zip(self.document(cx)) else {
            return div().into_any_element();
        };

        // The scroll container only clamps the offset after its content was built.
        let max_top = layout.size.height - viewport_size.height;
        let top = (-self.scroll_handle.offset().y).clamp(px(0.0), max_top.max(px(0.0)));
        let max_left = layout.size.width - viewport_size.width;
        let left = (-self.scroll_handle.offset().x).clamp(px(0.0), max_left.max(px(0.0)));
        let bottom = top + viewport_size.height;
        let visible_pages = layout.pages_between(top, bottom);
        let nearby_pages =
            layout.pages_between(top - viewport_size.height, bottom + viewport_size.height);
        let content_size = layout.size;
        self.update_renders(
            visible_pages,
            nearby_pages.clone(),
            Bounds::new(point(left, top), viewport_size),
            cx,
        );
        self.update_state(cx);

        let pages = nearby_pages
            .filter_map(|page_index| self.render_page_element(&document, page_index, cx))
            .collect::<Vec<_>>();

        div()
            .id("pdf-pages")
            .size_full()
            .overflow_scroll()
            .track_scroll(&self.scroll_handle)
            .child(
                div()
                    .relative()
                    .w(content_size.width)
                    .h(content_size.height)
                    // Handled here rather than on the scroll container, so that it
                    // doesn't scroll when zooming.
                    .on_scroll(cx.listener(Self::handle_scroll))
                    .on_pinch(cx.listener(Self::handle_pinch))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_mouse_down))
                    .children(pages),
            )
            .into_any_element()
    }

    fn render_page_element(
        &self,
        document: &PdfDocument,
        page_index: usize,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let (bounds, scale) = self.page_placement(page_index, cx)?;
        let page_render = self.page_renders.get(&page_index);
        let has_failed = page_render.is_some_and(|page_render| page_render.has_failed);
        let images = [page_render, self.detail_renders.get(&page_index)]
            .into_iter()
            .flatten()
            .filter_map(|page_render| page_render.image.as_ref())
            .map(|(region, image)| {
                let scale = f32::from(bounds.size.width) / region.page_size.width as f32;
                let bounds = scale_bounds(region.bounds.map(|coordinate| coordinate as f32), scale);
                positioned(bounds).child(img(image.clone()).size_full().object_fit(ObjectFit::Fill))
            })
            .collect::<Vec<_>>();

        let content = document.loaded_page_content(page_index);
        let highlights = content.map(|content| {
            let colors = cx.theme().colors();
            let highlight = |range: &Range<TextPosition>, color: Hsla| {
                offsets_in_page(range, page_index)
                    .map(|offsets| content.text_bounds(&offsets))
                    .unwrap_or_default()
                    .into_iter()
                    .map(move |bounds| {
                        // Opaque colors would hide the text, which is part of the image.
                        let color = color.alpha(color.a.min(0.4));
                        positioned(scale_bounds(bounds, scale)).bg(color)
                    })
            };
            let first_match = self
                .search_matches
                .partition_point(|range| range.end.page_index < page_index);
            let mut highlights = self
                .search_matches
                .iter()
                .skip(first_match)
                .take_while(|range| range.start.page_index <= page_index)
                .flat_map(|range| {
                    let color = if self.active_match.as_ref() == Some(range) {
                        colors.search_active_match_background
                    } else {
                        colors.search_match_background
                    };
                    highlight(range, color)
                })
                .collect::<Vec<_>>();
            if let Some(range) = self.selected_range() {
                let color = cx.theme().players().local().selection;
                highlights.extend(highlight(&range, color));
            }
            highlights
        });
        let links = content.map(|content| {
            content
                .links
                .iter()
                .enumerate()
                .map(|(link_index, link)| {
                    let target = link.target.clone();
                    let tooltip = match &target {
                        LinkTarget::Url(url) => url.clone(),
                        LinkTarget::Page { page_index, .. } => {
                            format!("Go to Page {}", page_index + 1)
                        }
                    };
                    positioned(scale_bounds(link.bounds, scale))
                        .id(("pdf-link", link_index))
                        .cursor_pointer()
                        .tooltip(Tooltip::text(tooltip))
                        .on_click(cx.listener(move |this, _, _, cx| this.follow_link(&target, cx)))
                })
                .collect::<Vec<_>>()
        });

        Some(
            positioned(bounds)
                .id(("pdf-page", page_index))
                .bg(gpui::white())
                .when(content.is_some_and(|content| content.has_text()), |this| {
                    this.cursor_text()
                })
                .child(
                    // Drawn around the page, since the image has to cover it exactly.
                    div()
                        .absolute()
                        .inset(px(-1.0))
                        .border_1()
                        .border_color(cx.theme().colors().border),
                )
                .children(images)
                .when(has_failed, |this| {
                    this.child(
                        h_flex().size_full().justify_center().child(
                            Label::new("This page could not be displayed")
                                .color(Color::Custom(gpui::black())),
                        ),
                    )
                })
                .children(highlights.into_iter().flatten())
                .children(links.into_iter().flatten())
                .into_any_element(),
        )
    }

    fn render_password_prompt(
        &self,
        password_prompt: &PasswordPrompt,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let is_unlocking = password_prompt.unlock_task.is_some();
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_2()
            .child(Label::new("This PDF is protected with a password"))
            .child(
                h_flex()
                    .gap_2()
                    .on_action(cx.listener(|this, _: &menu::Confirm, _, cx| {
                        this.submit_password(cx);
                    }))
                    .child(
                        div()
                            .w_64()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(cx.theme().colors().border)
                            .child(password_prompt.editor.clone()),
                    )
                    .child(
                        Button::new("unlock-pdf", "Open")
                            .style(ButtonStyle::Filled)
                            .disabled(is_unlocking)
                            .on_click(cx.listener(|this, _, _, cx| this.submit_password(cx))),
                    ),
            )
            .children(
                password_prompt
                    .error
                    .clone()
                    .map(|error| Label::new(error).size(LabelSize::Small).color(Color::Error)),
            )
    }
}

/// The part of the range that is on the page, as offsets in its text.
fn offsets_in_page(range: &Range<TextPosition>, page_index: usize) -> Option<Range<usize>> {
    if !(range.start.page_index..=range.end.page_index).contains(&page_index) {
        return None;
    }
    let start = if range.start.page_index == page_index {
        range.start.offset
    } else {
        0
    };
    let end = if range.end.page_index == page_index {
        range.end.offset
    } else {
        usize::MAX
    };
    Some(start..end)
}

/// PDFs are often untrusted, so their links must not be able to open local files
/// or to launch other applications.
fn is_safe_url(url: &str) -> bool {
    url.split_once(':').is_some_and(|(scheme, _)| {
        ["http", "https", "mailto"]
            .iter()
            .any(|safe_scheme| scheme.eq_ignore_ascii_case(safe_scheme))
    })
}

fn scale_bounds(bounds: Bounds<f32>, scale: f32) -> Bounds<Pixels> {
    bounds.map(|coordinate| px(coordinate * scale))
}

fn positioned(bounds: Bounds<Pixels>) -> gpui::Div {
    div()
        .absolute()
        .left(bounds.left())
        .top(bounds.top())
        .w(bounds.size.width)
        .h(bounds.size.height)
}

/// Builds the visible pages during prepaint, because the layout depends on the
/// size of the viewport.
struct PdfPagesElement {
    pdf_view: Entity<PdfView>,
}

impl Element for PdfPagesElement {
    type RequestLayoutState = ();
    type PrepaintState = AnyElement;

    fn id(&self) -> Option<ElementId> {
        Some("pdf-pages-element".into())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let style = Style {
            size: size(relative(1.).into(), relative(1.).into()),
            ..Default::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let mut pages = self.pdf_view.update(cx, |pdf_view, cx| {
            pdf_view.render_pages(bounds.size, window, cx)
        });
        pages.prepaint_as_root(
            bounds.origin,
            bounds.size.map(AvailableSpace::Definite),
            window,
            cx,
        );
        pages
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        pages: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        pages.paint(window, cx);

        // The mouse can leave the view while selecting.
        if self.pdf_view.read(cx).is_selecting {
            window.on_mouse_event({
                let pdf_view = self.pdf_view.clone();
                move |event: &MouseMoveEvent, phase, window, cx| {
                    if phase == DispatchPhase::Capture {
                        pdf_view.update(cx, |pdf_view, cx| {
                            pdf_view.handle_selection_drag(event, window, cx);
                        });
                    }
                }
            });
            window.on_mouse_event({
                let pdf_view = self.pdf_view.clone();
                move |event: &MouseUpEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                        pdf_view.update(cx, |pdf_view, cx| pdf_view.finish_selection(cx));
                    }
                }
            });
        }
    }
}

impl Focusable for PdfView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match &self.password_prompt {
            Some(password_prompt) => password_prompt.editor.focus_handle(cx),
            None => self.focus_handle.clone(),
        }
    }
}

impl Render for PdfView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match &self.password_prompt {
            Some(password_prompt) => self
                .render_password_prompt(password_prompt, cx)
                .into_any_element(),
            None => PdfPagesElement {
                pdf_view: cx.entity(),
            }
            .into_any_element(),
        };
        div()
            .track_focus(&self.focus_handle)
            .key_context("PdfViewer")
            .on_action(cx.listener(Self::zoom_in))
            .on_action(cx.listener(Self::zoom_out))
            .on_action(cx.listener(Self::reset_zoom))
            .on_action(cx.listener(Self::fit_to_width))
            .on_action(cx.listener(Self::next_page))
            .on_action(cx.listener(Self::previous_page))
            .on_action(cx.listener(Self::scroll_up))
            .on_action(cx.listener(Self::scroll_down))
            .on_action(cx.listener(Self::scroll_page_up))
            .on_action(cx.listener(Self::scroll_page_down))
            .on_action(cx.listener(Self::scroll_to_top))
            .on_action(cx.listener(Self::scroll_to_bottom))
            .on_action(cx.listener(Self::reveal_in_file_manager))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::select_all))
            .size_full()
            .relative()
            .bg(cx.theme().colors().editor_background)
            .child(content)
            .custom_scrollbars(
                Scrollbars::for_settings::<EditorSettingsScrollbarProxy>()
                    .show_along(ScrollAxes::Both)
                    .tracked_scroll_handle(&self.scroll_handle)
                    .tracked_entity(cx.entity_id()),
                window,
                cx,
            )
    }
}

impl Item for PdfView {
    type Event = PdfViewEvent;

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        match event {
            PdfViewEvent::TitleChanged => {
                f(ItemEvent::UpdateTab);
                f(ItemEvent::UpdateBreadcrumbs);
            }
            PdfViewEvent::StateChanged => {}
        }
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        f(self.pdf_item.entity_id(), self.pdf_item.read(cx))
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        let abs_path = self.pdf_item.read(cx).abs_path(cx)?;
        Some(abs_path.compact().to_string_lossy().into_owned().into())
    }

    fn tab_content(&self, params: TabContentParams, _: &Window, cx: &App) -> AnyElement {
        let project_path = &self.pdf_item.read(cx).project_path;
        let project = self.project.read(cx);
        let label_color = project
            .entry_for_path(project_path, cx)
            .filter(|_| ItemSettings::get_global(cx).git_status)
            .map(|entry| {
                let git_status = project
                    .git_store()
                    .read(cx)
                    .display_status_for_project_path(project_path, cx)
                    .map(|status| status.summary())
                    .unwrap_or_default();
                entry_git_aware_label_color(git_status, entry.is_ignored, params.selected)
            })
            .unwrap_or_else(|| params.text_color());

        Label::new(self.tab_content_text(params.detail.unwrap_or_default(), cx))
            .single_line()
            .color(label_color)
            .when(params.preview, |this| this.italic())
            .into_any_element()
    }

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        self.pdf_item.read(cx).file_name(cx)
    }

    fn tab_icon(&self, _: &Window, cx: &App) -> Option<Icon> {
        let path = self.pdf_item.read(cx).abs_path(cx)?;
        ItemSettings::get_global(cx)
            .file_icons
            .then(|| FileIcons::get_icon(&path, cx))
            .flatten()
            .map(Icon::from_path)
    }

    fn breadcrumb_location(&self, cx: &App) -> ToolbarItemLocation {
        if EditorSettings::get_global(cx).toolbar.breadcrumbs {
            ToolbarItemLocation::PrimaryLeft
        } else {
            ToolbarItemLocation::Hidden
        }
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        let project = self.project.read(cx);
        let project_path = &self.pdf_item.read(cx).project_path;
        let mut path = project_path.path.to_rel_path_buf();
        if project.visible_worktrees(cx).count() > 1
            && let Some(worktree) = project.worktree_for_id(project_path.worktree_id, cx)
        {
            path = worktree.read(cx).root_name().join(&path);
        }

        Some((
            vec![HighlightedText {
                text: path.display(project.path_style(cx)).to_string().into(),
                highlights: vec![],
            }],
            Some(ThemeSettings::get_global(cx).buffer_font.clone()),
        ))
    }

    fn as_searchable(
        &self,
        handle: &Entity<Self>,
        _: &App,
    ) -> Option<Box<dyn SearchableItemHandle>> {
        Some(Box::new(handle.clone()))
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        _: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>> {
        let pdf_item = self.pdf_item.clone();
        let project = self.project.clone();
        let zoom = self.zoom;
        let layout = self.layout.clone();
        let offset = self.scroll_handle.offset();
        Task::ready(Some(cx.new(|cx| {
            let mut this = Self::new(pdf_item, project, window, cx);
            this.zoom = zoom;
            this.layout = layout;
            this.scroll_handle.set_offset(offset);
            this
        })))
    }

    fn has_deleted_file(&self, cx: &App) -> bool {
        self.pdf_item.read(cx).is_deleted
    }

    fn buffer_kind(&self, _: &App) -> ItemBufferKind {
        ItemBufferKind::Singleton
    }
}

impl ProjectItem for PdfView {
    type Item = PdfItem;

    fn for_project_item(
        project: Entity<Project>,
        _: Option<&Pane>,
        item: Entity<Self::Item>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(item, project, window, cx)
    }

    fn for_broken_project_item(
        abs_path: &Path,
        is_local: bool,
        error: &anyhow::Error,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<InvalidItemView> {
        Some(InvalidItemView::new(abs_path, is_local, error, window, cx))
    }
}

impl SerializableItem for PdfView {
    fn serialized_item_kind() -> &'static str {
        "PdfView"
    }

    fn deserialize(
        project: Entity<Project>,
        _: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let db = PdfViewerDb::global(cx);
        window.spawn(cx, async move |cx| {
            let (path, page_index, page_fraction, margin_offset, zoom_level, fit_to_width) = db
                .get_view(item_id, workspace_id)?
                .context("No PDF path found")?;
            let (worktree, relative_path) = project
                .update(cx, |project, cx| {
                    project.find_or_create_worktree(path, false, cx)
                })
                .await
                .context("Path not found")?;
            let project_path = ProjectPath {
                worktree_id: worktree.read_with(cx, |worktree, _| worktree.id()),
                path: relative_path,
            };
            let pdf_item = cx
                .update(|_, cx| PdfItem::open(&project, project_path, cx))?
                .await?;
            cx.update(|window, cx| {
                cx.new(|cx| {
                    let mut this = Self::new(pdf_item, project, window, cx);
                    this.zoom = match zoom_level {
                        Some(zoom_level) => Zoom::Level(zoom_level),
                        None if fit_to_width => Zoom::FitToWidth,
                        None => Zoom::Automatic,
                    };
                    let position = DocumentPosition {
                        page_index,
                        page_fraction: point(0.5, page_fraction),
                        margin_offset: point(px(0.0), px(margin_offset)),
                    };
                    this.pending_position = Some(position);
                    this.last_state = Some(ViewState {
                        position,
                        zoom: this.zoom,
                    });
                    this
                })
            })
        })
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let db = PdfViewerDb::global(cx);
        delete_unloaded_items(alive_items, workspace_id, "pdf_viewers", &db, cx)
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        _: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let path = self.pdf_item.read(cx).abs_path(cx)?;
        let db = PdfViewerDb::global(cx);
        let state = self.last_state;
        let (page_index, page_fraction, margin_offset) = state.map_or((0, 0.0, 0.0), |state| {
            (
                state.position.page_index,
                state.position.page_fraction.y,
                f32::from(state.position.margin_offset.y),
            )
        });
        let zoom_level = match self.zoom {
            Zoom::Level(zoom_level) => Some(zoom_level),
            Zoom::Automatic | Zoom::FitToWidth => None,
        };
        let fit_to_width = self.zoom == Zoom::FitToWidth;
        Some(cx.background_spawn(async move {
            db.save_view(
                item_id,
                workspace_id,
                path,
                page_index,
                page_fraction,
                margin_offset,
                zoom_level,
                fit_to_width,
            )
            .await
        }))
    }

    fn should_serialize(&self, event: &Self::Event) -> bool {
        matches!(event, PdfViewEvent::StateChanged)
    }
}

impl SearchableItem for PdfView {
    type Match = Range<TextPosition>;

    fn supported_options(&self) -> SearchOptions {
        SearchOptions {
            case: true,
            word: true,
            regex: true,
            replacement: false,
            selection: false,
            select_all: false,
            find_in_results: false,
        }
    }

    fn get_matches(&self, _: &mut Window, _: &mut App) -> (Vec<Self::Match>, SearchToken) {
        (self.search_matches.clone(), SearchToken::default())
    }

    fn clear_matches(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.search_matches.clear();
        self.active_match = None;
        cx.notify();
    }

    fn update_matches(
        &mut self,
        matches: &[Self::Match],
        active_match_index: Option<usize>,
        _: SearchToken,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.search_matches = matches.to_vec();
        self.active_match = active_match_index.and_then(|index| matches.get(index).cloned());
        cx.notify();
    }

    fn query_suggestion(
        &mut self,
        _: Option<SeedQuerySetting>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> String {
        let Some((range, document)) = self.selected_range().zip(self.document(cx)) else {
            return String::new();
        };
        if range.start.page_index != range.end.page_index {
            return String::new();
        }
        document
            .loaded_page_content(range.start.page_index)
            .map(|content| content.text_in_range(range.start.offset..range.end.offset))
            .filter(|text| !text.contains('\n'))
            .unwrap_or_default()
            .to_string()
    }

    fn activate_match(
        &mut self,
        index: usize,
        matches: &[Self::Match],
        _: SearchToken,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(active_match) = matches.get(index) {
            self.active_match = Some(active_match.clone());
            self.scroll_to_text(active_match, cx);
            cx.emit(SearchEvent::ActiveMatchChanged);
        }
    }

    fn select_matches(
        &mut self,
        _: &[Self::Match],
        _: SearchToken,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn replace(
        &mut self,
        _: &Self::Match,
        _: &SearchQuery,
        _: SearchToken,
        _: &mut Window,
        _: &mut Context<Self>,
    ) {
    }

    fn find_matches(
        &mut self,
        query: Arc<SearchQuery>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Vec<Self::Match>> {
        let Some(document) = self.document(cx) else {
            return Task::ready(Vec::new());
        };
        cx.spawn(async move |_, cx| {
            let mut matches = Vec::new();
            for page_index in 0..document.page_sizes().len() {
                // Awaiting each page allows to cancel the search in between.
                let page_matches = cx
                    .background_spawn({
                        let document = document.clone();
                        let query = query.clone();
                        async move { document.page_content(page_index).find(&query) }
                    })
                    .await;
                let position = |offset| TextPosition { page_index, offset };
                matches.extend(
                    page_matches
                        .into_iter()
                        .map(|range| position(range.start)..position(range.end)),
                );
            }
            matches
        })
    }

    fn active_match_index(
        &mut self,
        direction: Direction,
        matches: &[Self::Match],
        _: SearchToken,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let last_index = matches.len().checked_sub(1)?;
        let position = self.active_match.as_ref().map_or(
            TextPosition {
                page_index: self.current_page(),
                offset: 0,
            },
            |active_match| active_match.start,
        );
        Some(match direction {
            Direction::Next => {
                let index = matches.partition_point(|range| range.start < position);
                if index > last_index { 0 } else { index }
            }
            Direction::Prev => matches
                .partition_point(|range| range.start <= position)
                .checked_sub(1)
                .unwrap_or(last_index),
        })
    }
}

pub struct PdfViewToolbarControls {
    pdf_view: Option<WeakEntity<PdfView>>,
    _pdf_view_subscription: Option<Subscription>,
    page_editor: Option<PageNumberEditor>,
}

struct PageNumberEditor {
    editor: Entity<Editor>,
    _subscription: Subscription,
}

impl PdfViewToolbarControls {
    pub fn new() -> Self {
        Self {
            pdf_view: None,
            _pdf_view_subscription: None,
            page_editor: None,
        }
    }

    fn start_editing_page(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pdf_view) = self.pdf_view.as_ref().and_then(|view| view.upgrade()) else {
            return;
        };
        let page_number = pdf_view.read(cx).current_page() + 1;
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text(page_number.to_string(), window, cx);
            editor.set_text_style_refinement(gpui::TextStyleRefinement {
                color: Some(cx.theme().colors().text),
                text_align: Some(gpui::TextAlign::Center),
                font_size: Some(TextSize::Small.rems(cx).into()),
                ..Default::default()
            });
            editor.select_all(&SelectAll, window, cx);
            editor
        });
        let subscription = cx.subscribe(&editor, |this, _, event, cx| {
            if let EditorEvent::Blurred = event {
                this.page_editor = None;
                cx.notify();
            }
        });
        editor.focus_handle(cx).focus(window, cx);
        self.page_editor = Some(PageNumberEditor {
            editor,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn finish_editing_page(&mut self, confirm: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(page_editor) = self.page_editor.take() else {
            return;
        };
        cx.notify();
        let Some(pdf_view) = self.pdf_view.as_ref().and_then(|view| view.upgrade()) else {
            return;
        };
        pdf_view.focus_handle(cx).focus(window, cx);
        if confirm
            && let Ok(page_number) = page_editor.editor.read(cx).text(cx).trim().parse::<usize>()
        {
            pdf_view.update(cx, |pdf_view, cx| {
                let last_page = pdf_view.page_count(cx).saturating_sub(1);
                pdf_view.go_to_page(page_number.saturating_sub(1).min(last_page), cx);
            });
        }
    }
}

impl Render for PdfViewToolbarControls {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(pdf_view) = self.pdf_view.as_ref().and_then(|view| view.upgrade()) else {
            return div().into_any_element();
        };
        if pdf_view.read(cx).password_prompt.is_some() {
            return div().into_any_element();
        }
        let page_count = pdf_view.read(cx).page_count(cx);
        let page_number = pdf_view.read(cx).current_page() + 1;
        let zoom_percentage = (pdf_view.read(cx).zoom_level() * 100.0).round() as i32;

        h_flex()
            .gap_1()
            .child(
                IconButton::new("previous-page", IconName::ChevronUp)
                    .icon_size(IconSize::Small)
                    .disabled(page_number <= 1)
                    .tooltip(|_, cx| Tooltip::for_action("Previous Page", &PreviousPage, cx))
                    .on_click(action_listener(&pdf_view, PdfView::previous_page)),
            )
            .child(
                h_flex()
                    .id("page-number")
                    .gap_1()
                    .child(if let Some(page_editor) = &self.page_editor {
                        h_flex()
                            .w_10()
                            .px_1()
                            .rounded_sm()
                            .bg(cx.theme().colors().editor_background)
                            .child(page_editor.editor.clone())
                            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                                this.finish_editing_page(true, window, cx);
                            }))
                            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                                this.finish_editing_page(false, window, cx);
                            }))
                            .into_any_element()
                    } else {
                        Label::new(page_number.to_string())
                            .size(LabelSize::Small)
                            .into_any_element()
                    })
                    .child(
                        Label::new(format!("/ {page_count}"))
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    )
                    .when(self.page_editor.is_none(), |this| {
                        this.cursor_pointer()
                            .tooltip(Tooltip::text("Go to Page"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.start_editing_page(window, cx);
                            }))
                    }),
            )
            .child(
                IconButton::new("next-page", IconName::ChevronDown)
                    .icon_size(IconSize::Small)
                    .disabled(page_number >= page_count)
                    .tooltip(|_, cx| Tooltip::for_action("Next Page", &NextPage, cx))
                    .on_click(action_listener(&pdf_view, PdfView::next_page)),
            )
            .child(
                IconButton::new("zoom-out", IconName::Dash)
                    .icon_size(IconSize::Small)
                    .tooltip(|_, cx| Tooltip::for_action("Zoom Out", &ZoomOut, cx))
                    .on_click(action_listener(&pdf_view, PdfView::zoom_out)),
            )
            .child(
                div()
                    .id("zoom-level")
                    .cursor_pointer()
                    .child(Label::new(format!("{zoom_percentage}%")).size(LabelSize::Small))
                    .tooltip(|_, cx| Tooltip::for_action("Reset Zoom", &ResetZoom, cx))
                    .on_click(action_listener(&pdf_view, PdfView::reset_zoom)),
            )
            .child(
                IconButton::new("zoom-in", IconName::Plus)
                    .icon_size(IconSize::Small)
                    .tooltip(|_, cx| Tooltip::for_action("Zoom In", &ZoomIn, cx))
                    .on_click(action_listener(&pdf_view, PdfView::zoom_in)),
            )
            .child(
                IconButton::new("fit-to-width", IconName::Maximize)
                    .icon_size(IconSize::Small)
                    .tooltip(|_, cx| Tooltip::for_action("Fit to Width", &FitToWidth, cx))
                    .on_click(action_listener(&pdf_view, PdfView::fit_to_width)),
            )
            .into_any_element()
    }
}

fn action_listener<A: Default + 'static>(
    pdf_view: &Entity<PdfView>,
    handler: fn(&mut PdfView, &A, &mut Window, &mut Context<PdfView>),
) -> impl Fn(&ClickEvent, &mut Window, &mut App) + 'static {
    let pdf_view = pdf_view.downgrade();
    move |_, window, cx| {
        pdf_view
            .update(cx, |pdf_view, cx| {
                handler(pdf_view, &A::default(), window, cx)
            })
            .ok();
    }
}

impl EventEmitter<ToolbarItemEvent> for PdfViewToolbarControls {}

impl ToolbarItemView for PdfViewToolbarControls {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.page_editor = None;
        let pdf_view = active_pane_item.and_then(|item| item.downcast::<PdfView>());
        self._pdf_view_subscription = pdf_view
            .as_ref()
            .map(|pdf_view| cx.observe(pdf_view, |_, _, cx| cx.notify()));
        self.pdf_view = pdf_view.map(|pdf_view| pdf_view.downgrade());
        cx.notify();
        if self.pdf_view.is_some() {
            ToolbarItemLocation::PrimaryRight
        } else {
            ToolbarItemLocation::Hidden
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::fs::{FakeFs, Fs as _};
    use gpui::{TestAppContext, VisualTestContext};
    use settings::SettingsStore;
    use util::{path, rel_path::rel_path};

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            init(cx);
        });
    }

    /// Builds a PDF with US Letter sized pages that are filled with a color.
    fn test_pdf(page_count: usize, color: &str) -> Vec<u8> {
        let content = format!("{color} rg 0 0 612 792 re f");
        let page_ids = (0..page_count)
            .map(|index| format!("{} 0 R", index + 4))
            .collect::<Vec<_>>();
        let mut objects = vec![
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            format!(
                "<< /Type /Pages /Kids [{}] /Count {page_count} /MediaBox [0 0 612 792] >>",
                page_ids.join(" ")
            ),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            ),
        ];
        objects.extend(
            page_ids
                .iter()
                .map(|_| "<< /Type /Page /Parent 2 0 R /Contents 3 0 R >>".to_string()),
        );
        build_pdf(&objects)
    }

    /// Builds a PDF with links and text, whose second page can be reached through
    /// a named destination.
    fn text_pdf() -> Vec<u8> {
        let stream = |content: &str| {
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len()
            )
        };
        build_pdf(&[
            "<< /Type /Catalog /Pages 2 0 R /Names << /Dests << /Names [(second) [4 0 R /XYZ 0 692 0]] >> >> >>"
                .to_string(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 /MediaBox [0 0 612 792] \
             /Resources << /Font << /F 5 0 R >> >> >>"
                .to_string(),
            "<< /Type /Page /Parent 2 0 R /Contents 6 0 R /Annots [\
             << /Type /Annot /Subtype /Link /Rect [72 600 272 620] /A << /S /URI /URI (https://zed.dev) >> >> \
             << /Type /Annot /Subtype /Link /Rect [72 500 272 520] /Dest (second) >>] >>"
                .to_string(),
            "<< /Type /Page /Parent 2 0 R /Contents 7 0 R >>".to_string(),
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
            stream("BT /F 20 Tf 72 700 Td (The quick brown) Tj 0 -24 Td [(fox) -600 (jumps)] TJ ET"),
            stream("BT /F 20 Tf 72 700 Td (Another fox) Tj ET"),
        ])
    }

    fn build_pdf(objects: &[String]) -> Vec<u8> {
        let mut pdf = "%PDF-1.7\n".to_string();
        let mut xref = format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1);
        for (index, object) in objects.iter().enumerate() {
            xref.push_str(&format!("{:010} 00000 n \n", pdf.len()));
            pdf.push_str(&format!("{} 0 obj\n{object}\nendobj\n", index + 1));
        }
        let xref_offset = pdf.len();
        pdf.push_str(&xref);
        pdf.push_str(&format!(
            "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            objects.len() + 1
        ));
        pdf.into_bytes()
    }

    async fn test_project(fs: &Arc<FakeFs>, cx: &mut TestAppContext) -> Entity<Project> {
        Project::test(fs.clone(), [Path::new(path!("/root"))], cx).await
    }

    async fn open_pdf(
        project: &Entity<Project>,
        path: &str,
        cx: &mut TestAppContext,
    ) -> Result<Entity<PdfItem>> {
        cx.update(|cx| {
            let worktree_id = project
                .read(cx)
                .worktrees(cx)
                .next()
                .expect("the project should have a worktree")
                .read(cx)
                .id();
            let project_path = ProjectPath {
                worktree_id,
                path: rel_path(path).into(),
            };
            <PdfItem as project::ProjectItem>::try_open(project, &project_path, cx)
                .expect("the file should be recognized as a PDF")
        })
        .await
    }

    async fn open_pdf_view<'a>(
        fs: &Arc<FakeFs>,
        cx: &'a mut TestAppContext,
    ) -> (Entity<PdfView>, &'a mut VisualTestContext) {
        let project = test_project(fs, cx).await;
        let pdf_item = open_pdf(&project, "document.pdf", cx)
            .await
            .expect("the PDF should open");
        let (pdf_view, cx) =
            cx.add_window_view(|window, cx| PdfView::new(pdf_item, project, window, cx));
        cx.simulate_resize(size(px(848.0), px(600.0)));
        render_pages(cx);
        (pdf_view, cx)
    }

    fn render_pages(cx: &mut VisualTestContext) {
        cx.run_until_parked();
        cx.executor().advance_clock(RENDER_DEBOUNCE);
        cx.run_until_parked();
    }

    /// The bitmap size and the BGRA color in the center of each rendered page.
    fn rendered_pages(
        pdf_view: &Entity<PdfView>,
        cx: &mut VisualTestContext,
    ) -> Vec<(usize, (i32, i32), [u8; 4])> {
        pdf_view.read_with(cx, |pdf_view, _| {
            let mut pages = pdf_view
                .page_renders
                .iter()
                .filter_map(|(page_index, page_render)| {
                    let (_, image) = page_render.image.as_ref()?;
                    let size = image.size(0);
                    let pixels = image.as_bytes(0)?.as_chunks::<4>().0;
                    let center = *pixels.get(pixels.len() / 2)?;
                    Some((*page_index, (size.width.0, size.height.0), center))
                })
                .collect::<Vec<_>>();
            pages.sort();
            pages
        })
    }

    async fn open_document(
        content: Vec<u8>,
        cx: &mut TestAppContext,
    ) -> (Entity<PdfView>, &mut VisualTestContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.create_dir(path!("/root").as_ref())
            .await
            .expect("the directory should be created");
        fs.insert_file(path!("/root/document.pdf"), content).await;
        open_pdf_view(&fs, cx).await
    }

    fn copied_text(cx: &mut VisualTestContext) -> Option<String> {
        cx.dispatch_action(Copy);
        cx.run_until_parked();
        cx.read_from_clipboard().and_then(|item| item.text())
    }

    /// The location in the window of a point on a page.
    fn window_location(
        pdf_view: &Entity<PdfView>,
        page_index: usize,
        location: Point<f32>,
        cx: &mut VisualTestContext,
    ) -> Point<Pixels> {
        pdf_view.read_with(cx, |pdf_view, cx| {
            let (page, scale) = pdf_view
                .page_placement(page_index, cx)
                .expect("the page should exist");
            pdf_view.scroll_handle.bounds().origin
                + pdf_view.scroll_handle.offset()
                + page.origin
                + location.map(|coordinate| px(coordinate * scale))
        })
    }

    #[gpui::test]
    async fn test_selecting_and_copying_text(cx: &mut TestAppContext) {
        let (pdf_view, cx) = open_document(text_pdf(), cx).await;

        // The baselines of the lines are 92 and 116 points below the top.
        let start = window_location(&pdf_view, 0, point(73.0, 86.0), cx);
        let end = window_location(&pdf_view, 0, point(500.0, 110.0), cx);
        cx.simulate_mouse_down(start, MouseButton::Left, Default::default());
        cx.simulate_mouse_move(end, MouseButton::Left, Default::default());
        cx.simulate_mouse_up(end, MouseButton::Left, Default::default());
        assert_eq!(
            copied_text(cx).as_deref(),
            Some("The quick brown\nfox jumps")
        );

        let word = window_location(&pdf_view, 0, point(125.0, 86.0), cx);
        cx.simulate_event(MouseDownEvent {
            position: word,
            button: MouseButton::Left,
            click_count: 2,
            ..Default::default()
        });
        cx.simulate_mouse_up(word, MouseButton::Left, Default::default());
        assert_eq!(copied_text(cx).as_deref(), Some("quick"));

        cx.dispatch_action(SelectAll);
        assert_eq!(
            copied_text(cx).as_deref(),
            Some("The quick brown\nfox jumps\nAnother fox")
        );
    }

    #[gpui::test]
    async fn test_dragging_outside_of_view_scrolls(cx: &mut TestAppContext) {
        let (pdf_view, cx) = open_document(text_pdf(), cx).await;
        let start = window_location(&pdf_view, 0, point(73.0, 86.0), cx);
        cx.simulate_mouse_down(start, MouseButton::Left, Default::default());
        let outside = point(start.x + px(400.0), px(700.0));
        cx.simulate_mouse_move(outside, MouseButton::Left, Default::default());
        for _ in 0..200 {
            cx.executor().advance_clock(AUTOSCROLL_INTERVAL);
            cx.run_until_parked();
        }
        cx.simulate_mouse_up(outside, MouseButton::Left, Default::default());
        assert_eq!(pdf_view.read_with(cx, |view, _| view.current_page()), 1);
        assert_eq!(
            copied_text(cx).as_deref(),
            Some("The quick brown\nfox jumps\nAnother fox")
        );
        let offset = pdf_view.read_with(cx, |view, _| view.scroll_handle.offset());
        cx.executor().advance_clock(AUTOSCROLL_INTERVAL * 10);
        cx.run_until_parked();
        assert_eq!(
            pdf_view.read_with(cx, |view, _| view.scroll_handle.offset()),
            offset
        );
    }

    #[gpui::test]
    async fn test_search(cx: &mut TestAppContext) {
        let (pdf_view, cx) = open_document(text_pdf(), cx).await;
        let search = |query: &str, cx: &mut VisualTestContext| {
            let query = SearchQuery::text(
                query,
                false,
                false,
                false,
                Default::default(),
                Default::default(),
                false,
                None,
            )
            .expect("the query should be valid");
            pdf_view.update_in(cx, |pdf_view, window, cx| {
                pdf_view.find_matches(Arc::new(query), window, cx)
            })
        };
        assert!(search("cat", cx).await.is_empty());
        assert_eq!(
            search("brown fox", cx).await.len(),
            1,
            "wrapped phrases should be found"
        );

        let matches = search("FOX", cx).await;
        assert_eq!(
            matches
                .iter()
                .map(|range| range.start.page_index)
                .collect::<Vec<_>>(),
            [0, 1]
        );
        pdf_view.update_in(cx, |pdf_view, window, cx| {
            let token = SearchToken::default();
            let index = pdf_view.active_match_index(Direction::Next, &matches, token, window, cx);
            assert_eq!(index, Some(0));
            pdf_view.update_matches(&matches, index, token, window, cx);
            pdf_view.activate_match(1, &matches, token, window, cx);
            let index = pdf_view.active_match_index(Direction::Next, &matches, token, window, cx);
            assert_eq!(index, Some(1));
        });
        cx.run_until_parked();
        assert_eq!(pdf_view.read_with(cx, |view, _| view.current_page()), 1);
    }

    #[gpui::test]
    async fn test_links(cx: &mut TestAppContext) {
        let (pdf_view, cx) = open_document(text_pdf(), cx).await;

        let url = window_location(&pdf_view, 0, point(100.0, 182.0), cx);
        cx.simulate_click(url, Default::default());
        assert_eq!(cx.opened_url().as_deref(), Some("https://zed.dev"));

        let internal_link = window_location(&pdf_view, 0, point(100.0, 282.0), cx);
        cx.simulate_click(internal_link, Default::default());
        cx.run_until_parked();
        let destination = window_location(&pdf_view, 1, point(0.0, 100.0), cx);
        let top = pdf_view.read_with(cx, |view, _| view.scroll_handle.bounds().top());
        assert!((destination.y - top).abs() < px(1.0));

        assert!(is_safe_url("HTTPS://zed.dev"));
        assert!(is_safe_url("mailto:hi@zed.dev"));
        for url in ["file:///etc/passwd", "zed://settings", "zed.dev", ""] {
            assert!(!is_safe_url(url), "{url}");
        }
    }

    #[gpui::test]
    async fn test_password_protected_document(cx: &mut TestAppContext) {
        let content = include_bytes!("../test_data/protected.pdf").to_vec();
        let (pdf_view, cx) = open_document(content, cx).await;
        let submit = |password: &str, cx: &mut VisualTestContext| {
            pdf_view.update_in(cx, |pdf_view, window, cx| {
                let password_prompt = pdf_view
                    .password_prompt
                    .as_ref()
                    .expect("the password should be requested");
                password_prompt.editor.update(cx, |editor, cx| {
                    editor.set_text(password, window, cx);
                });
                pdf_view.focus_handle(cx).focus(window, cx);
            });
            cx.dispatch_action(menu::Confirm);
            render_pages(cx);
        };
        assert_eq!(pdf_view.read_with(cx, |view, cx| view.page_count(cx)), 0);

        submit("wrong", cx);
        pdf_view.read_with(cx, |pdf_view, _| {
            let password_prompt = pdf_view.password_prompt.as_ref();
            assert_eq!(
                password_prompt.and_then(|prompt| prompt.error.as_deref()),
                Some("Incorrect password")
            );
        });

        submit("secret", cx);
        pdf_view.update_in(cx, |pdf_view, window, cx| {
            assert!(pdf_view.password_prompt.is_none());
            assert_eq!(pdf_view.page_count(cx), 1);
            assert!(pdf_view.focus_handle.is_focused(window));
        });
        assert_eq!(rendered_pages(&pdf_view, cx).len(), 1);
    }

    #[gpui::test]
    async fn test_large_pages_are_rendered_in_full_resolution(cx: &mut TestAppContext) {
        let (pdf_view, cx) = open_document(test_pdf(1, "1 0 0"), cx).await;
        let details = |cx: &mut VisualTestContext| {
            pdf_view.read_with(cx, |pdf_view, _| {
                pdf_view
                    .detail_renders
                    .values()
                    .filter_map(|render| {
                        let (region, image) = render.image.as_ref()?;
                        let pixels = image.as_bytes(0)?.as_chunks::<4>().0;
                        assert_eq!(pixels.get(pixels.len() / 2), Some(&RED));
                        Some(*region)
                    })
                    .collect::<Vec<_>>()
            })
        };
        assert!(details(cx).is_empty());

        pdf_view.update(cx, |pdf_view, cx| {
            pdf_view.set_zoom(Zoom::Level(page_layout::MAX_ZOOM), None, cx)
        });
        render_pages(cx);
        let scale_factor = cx.update(|window, _| window.scale_factor());
        let [region] = details(cx)[..] else {
            panic!("the visible part of the page should be rendered");
        };
        assert_eq!(
            region.page_size.width,
            (816.0 * page_layout::MAX_ZOOM * scale_factor) as u32
        );

        pdf_view.update(cx, |pdf_view, cx| pdf_view.scroll_by(px(20.0), cx));
        render_pages(cx);
        assert_eq!(details(cx), [region], "small movements should be covered");
        pdf_view.update(cx, |pdf_view, cx| pdf_view.scroll_by(px(2000.0), cx));
        render_pages(cx);
        assert_ne!(details(cx), [region]);

        pdf_view.update(cx, |pdf_view, cx| {
            pdf_view.set_zoom(Zoom::Level(1.0), None, cx)
        });
        render_pages(cx);
        assert!(details(cx).is_empty());
    }

    #[gpui::test]
    async fn test_restoring_position(cx: &mut TestAppContext) {
        let (pdf_view, cx) = open_document(test_pdf(9, "1 0 0"), cx).await;
        pdf_view.update(cx, |pdf_view, cx| {
            pdf_view.set_zoom(Zoom::Level(1.5), None, cx)
        });
        cx.run_until_parked();
        pdf_view.update(cx, |pdf_view, cx| {
            pdf_view.go_to_page(5, cx);
            pdf_view.scroll_by(px(300.0), cx);
        });
        cx.run_until_parked();
        let (state, offset, pdf_item, project) = pdf_view.read_with(cx, |pdf_view, _| {
            (
                pdf_view.last_state.expect("the state should be known"),
                pdf_view.scroll_handle.offset(),
                pdf_view.pdf_item.clone(),
                pdf_view.project.clone(),
            )
        });

        let restored_view = cx.update(|window, cx| {
            cx.new(|cx| {
                let mut view = PdfView::new(pdf_item, project, window, cx);
                view.zoom = state.zoom;
                view.pending_position = Some(state.position);
                view
            })
        });
        restored_view.update_in(cx, |view, window, cx| {
            view.update_layout(size(px(848.0), px(600.0)), window.scale_factor(), cx);
            assert!((view.scroll_handle.offset().y - offset.y).abs() < px(1.0));
        });
    }

    #[gpui::test]
    async fn test_persistence(cx: &mut TestAppContext) {
        init_test(cx);
        let db = cx.update(|cx| PdfViewerDb::global(cx));
        let workspace_db = cx.update(|cx| workspace::WorkspaceDb::global(cx));
        let workspace_id = workspace_db
            .next_id()
            .await
            .expect("the workspace should be created");
        let path = PathBuf::from(path!("/root/document.pdf"));
        for (zoom_level, fit_to_width) in [(Some(1.5), false), (None, true)] {
            db.save_view(
                1,
                workspace_id,
                path.clone(),
                5,
                0.25,
                -16.0,
                zoom_level,
                fit_to_width,
            )
            .await
            .expect("the view should be saved");
            assert_eq!(
                db.get_view(1, workspace_id)
                    .expect("the view should be loaded"),
                Some((path.clone(), 5, 0.25, -16.0, zoom_level, fit_to_width))
            );
        }
    }

    const RED: [u8; 4] = [0, 0, 255, 255];
    const BLUE: [u8; 4] = [255, 0, 0, 255];

    #[gpui::test]
    async fn test_only_nearby_pages_are_rendered(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.create_dir(path!("/root").as_ref())
            .await
            .expect("the directory should be created");
        fs.insert_file(path!("/root/document.pdf"), test_pdf(100, "1 0 0"))
            .await;
        let (pdf_view, cx) = open_pdf_view(&fs, cx).await;

        pdf_view.read_with(cx, |pdf_view, cx| {
            assert_eq!(pdf_view.page_count(cx), 100);
            assert_eq!(pdf_view.zoom_level(), 1.0);
            assert_eq!(pdf_view.current_page(), 0);
        });
        let scale_factor = cx.update(|window, _| window.scale_factor());
        let page_size = (
            (816.0 * scale_factor) as i32,
            (1056.0 * scale_factor) as i32,
        );
        assert_eq!(
            rendered_pages(&pdf_view, cx),
            [(0, page_size, RED), (1, page_size, RED)]
        );

        pdf_view.update(cx, |pdf_view, cx| pdf_view.go_to_page(50, cx));
        render_pages(cx);
        assert_eq!(pdf_view.read_with(cx, |view, _| view.current_page()), 50);
        assert_eq!(
            rendered_pages(&pdf_view, cx),
            [
                (49, page_size, RED),
                (50, page_size, RED),
                (51, page_size, RED)
            ]
        );
    }

    #[gpui::test]
    async fn test_navigation_and_zoom_actions(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.create_dir(path!("/root").as_ref())
            .await
            .expect("the directory should be created");
        fs.insert_file(path!("/root/document.pdf"), test_pdf(3, "1 0 0"))
            .await;
        let (pdf_view, cx) = open_pdf_view(&fs, cx).await;
        pdf_view.update_in(cx, |pdf_view, window, cx| {
            pdf_view.focus_handle.focus(window, cx);
        });
        cx.run_until_parked();
        let current_page =
            |cx: &mut VisualTestContext| pdf_view.read_with(cx, |view, _| view.current_page());
        let zoom_level =
            |cx: &mut VisualTestContext| pdf_view.read_with(cx, |view, _| view.zoom_level());

        cx.dispatch_action(NextPage);
        assert_eq!(current_page(cx), 1);
        cx.dispatch_action(PreviousPage);
        cx.dispatch_action(PreviousPage);
        assert_eq!(current_page(cx), 0);
        cx.dispatch_action(ScrollToBottom);
        render_pages(cx);
        assert_eq!(current_page(cx), 2);
        assert_eq!(
            rendered_pages(&pdf_view, cx)
                .into_iter()
                .map(|(page_index, _, _)| page_index)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        cx.dispatch_action(ScrollToTop);
        assert_eq!(current_page(cx), 0);
        cx.dispatch_action(ScrollPageUp);
        cx.run_until_parked();
        assert_eq!(
            pdf_view.read_with(cx, |view, _| view.scroll_handle.offset().y),
            px(0.0)
        );

        cx.dispatch_action(NextPage);
        cx.dispatch_action(ZoomIn);
        cx.run_until_parked();
        assert_eq!(zoom_level(cx), ZOOM_STEP);
        assert_eq!(current_page(cx), 1);
        cx.dispatch_action(ResetZoom);
        cx.run_until_parked();
        assert_eq!(zoom_level(cx), 1.0);

        cx.dispatch_action(FitToWidth);
        cx.simulate_resize(size(px(1664.0), px(600.0)));
        cx.run_until_parked();
        assert_eq!(zoom_level(cx), 2.0);
        assert_eq!(current_page(cx), 1, "resizing should keep the page in view");
    }

    #[gpui::test]
    async fn test_reloading_changed_file(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.create_dir(path!("/root").as_ref())
            .await
            .expect("the directory should be created");
        fs.insert_file(path!("/root/document.pdf"), test_pdf(2, "1 0 0"))
            .await;
        let (pdf_view, cx) = open_pdf_view(&fs, cx).await;

        let colors = |cx: &mut VisualTestContext| {
            rendered_pages(&pdf_view, cx)
                .into_iter()
                .map(|(_, _, color)| color)
                .collect::<Vec<_>>()
        };
        assert_eq!(colors(cx), [RED, RED]);

        fs.insert_file(path!("/root/document.pdf"), b"%PDF-1.7 incomplete".to_vec())
            .await;
        render_pages(cx);
        assert_eq!(
            colors(cx),
            [RED, RED],
            "a partially written file should not replace the document"
        );

        fs.insert_file(path!("/root/document.pdf"), test_pdf(1, "0 0 1"))
            .await;
        render_pages(cx);
        assert_eq!(colors(cx), [BLUE]);

        fs.rename(
            path!("/root/document.pdf").as_ref(),
            path!("/root/renamed.pdf").as_ref(),
            Default::default(),
        )
        .await
        .expect("the file should be renamed");
        cx.run_until_parked();
        pdf_view.read_with(cx, |pdf_view, cx| {
            assert_eq!(pdf_view.tab_content_text(0, cx), "renamed.pdf");
            assert!(!pdf_view.has_deleted_file(cx));
        });

        fs.remove_file(path!("/root/renamed.pdf").as_ref(), Default::default())
            .await
            .expect("the file should be removed");
        cx.run_until_parked();
        assert!(pdf_view.read_with(cx, |pdf_view, cx| pdf_view.has_deleted_file(cx)));
    }

    #[gpui::test]
    async fn test_opening_invalid_files(cx: &mut TestAppContext) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.create_dir(path!("/root").as_ref())
            .await
            .expect("the directory should be created");
        fs.insert_file(path!("/root/invalid.PDF"), b"not a PDF".to_vec())
            .await;
        fs.insert_file(path!("/root/empty.pdf"), Vec::new()).await;
        let project = test_project(&fs, cx).await;

        for path in ["invalid.PDF", "empty.pdf", "missing.pdf"] {
            assert!(
                open_pdf(&project, path, cx).await.is_err(),
                "{path} should fail to open"
            );
        }
        cx.update(|cx| {
            let worktree_id = project
                .read(cx)
                .worktrees(cx)
                .next()
                .expect("the project should have a worktree")
                .read(cx)
                .id();
            for path in ["document.txt", "pdf", "document.pdf.txt"] {
                let project_path = ProjectPath {
                    worktree_id,
                    path: rel_path(path).into(),
                };
                assert!(!is_pdf_file(&project, &project_path, cx), "{path}");
            }
        });
    }
}

mod persistence {
    use std::path::PathBuf;

    use db::{
        query,
        sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
        sqlez_macros::sql,
    };
    use workspace::{ItemId, WorkspaceDb, WorkspaceId};

    pub struct PdfViewerDb(ThreadSafeConnection);

    impl Domain for PdfViewerDb {
        const NAME: &str = stringify!(PdfViewerDb);

        const MIGRATIONS: &[&str] = &[
            sql!(
                CREATE TABLE pdf_viewers (
                    workspace_id INTEGER,
                    item_id INTEGER UNIQUE,

                    path BLOB,

                    PRIMARY KEY(workspace_id, item_id),
                    FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                    ON DELETE CASCADE
                ) STRICT;
            ),
            sql!(
                ALTER TABLE pdf_viewers ADD COLUMN page_index INTEGER NOT NULL DEFAULT 0;
                ALTER TABLE pdf_viewers ADD COLUMN page_fraction REAL NOT NULL DEFAULT 0;
                ALTER TABLE pdf_viewers ADD COLUMN margin_offset REAL NOT NULL DEFAULT 0;
                ALTER TABLE pdf_viewers ADD COLUMN zoom_level REAL;
                ALTER TABLE pdf_viewers ADD COLUMN fit_to_width INTEGER NOT NULL DEFAULT 0;
            ),
        ];
    }

    db::static_connection!(PdfViewerDb, [WorkspaceDb]);

    impl PdfViewerDb {
        query! {
            pub async fn save_view(
                item_id: ItemId,
                workspace_id: WorkspaceId,
                path: PathBuf,
                page_index: usize,
                page_fraction: f32,
                margin_offset: f32,
                zoom_level: Option<f32>,
                fit_to_width: bool
            ) -> Result<()> {
                INSERT OR REPLACE INTO pdf_viewers(
                    item_id, workspace_id, path,
                    page_index, page_fraction, margin_offset, zoom_level, fit_to_width
                )
                VALUES (?, ?, ?, ?, ?, ?, ?, ?)
            }
        }

        query! {
            pub fn get_view(
                item_id: ItemId,
                workspace_id: WorkspaceId
            ) -> Result<Option<(PathBuf, usize, f32, f32, Option<f32>, bool)>> {
                SELECT path, page_index, page_fraction, margin_offset, zoom_level, fit_to_width
                FROM pdf_viewers
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}
