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
    actions::SelectAll, items::entry_git_aware_label_color,
};
use file_icons::FileIcons;
use fs::MTime;
use gpui::{
    AnyElement, App, AvailableSpace, Bounds, ClickEvent, Context, Element, ElementId, Entity,
    EventEmitter, FocusHandle, Focusable, Font, GlobalElementId, InspectorElementId, IntoElement,
    LayoutId, ObjectFit, PinchEvent, Pixels, Point, Render, RenderImage, ScrollDelta, ScrollEvent,
    ScrollHandle, Size, Style, Subscription, Task, WeakEntity, Window, actions, div, img, point,
    px, size,
};
use page_layout::{PAGE_MARGIN, PageLayout, Zoom};
use pdf_document::PdfDocument;
use persistence::PdfViewerDb;
use project::{Project, ProjectEntryId, ProjectPath, Worktree, git_store::GitStoreEvent};
use settings::Settings;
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
    document: Arc<PdfDocument>,
    document_version: usize,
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
        let load_document = Self::load_document(project, &project_path, cx);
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
        cx: &mut App,
    ) -> Task<Result<Arc<PdfDocument>>> {
        let load_file =
            project.update(cx, |project, cx| project.load_binary_file(project_path, cx));
        cx.background_spawn(async move { Ok(Arc::new(PdfDocument::parse(load_file.await?)?)) })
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
        let load_document = Self::load_document(&project, &self.project_path, cx);
        self.reload_task = Some(cx.spawn(async move |this, cx| {
            // Tools that generate PDFs may write them in several steps, so it's
            // expected that this fails until the last one. The previous document
            // stays visible in the meantime.
            let Some(document) = load_document.await.context("reloading PDF").log_err() else {
                return;
            };
            this.update(cx, |this, cx| {
                this.document = document;
                this.document_version += 1;
                cx.emit(PdfItemEvent::Reloaded);
            })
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

/// Identifies what the bitmap of a page was, or is being, rendered from.
#[derive(Clone, Copy, PartialEq)]
struct RenderKey {
    document_version: usize,
    bitmap_size: Size<u16>,
}

struct PageRender {
    key: RenderKey,
    /// The most recent bitmap, which is outdated while the task is running.
    image: Option<Arc<RenderImage>>,
    _task: Task<()>,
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
    _subscriptions: [Subscription; 2],
}

pub enum PdfViewEvent {
    TitleChanged,
}

impl EventEmitter<PdfViewEvent> for PdfView {}

impl PdfView {
    fn new(pdf_item: Entity<PdfItem>, project: Entity<Project>, cx: &mut Context<Self>) -> Self {
        let git_store = project.read(cx).git_store().clone();
        let subscriptions = [
            cx.subscribe(&pdf_item, |_, _, event, cx| match event {
                PdfItemEvent::FileChanged => cx.emit(PdfViewEvent::TitleChanged),
                PdfItemEvent::Reloaded => cx.notify(),
            }),
            cx.subscribe(&git_store, |_, _, event, cx| {
                if matches!(event, GitStoreEvent::DiffBaseChanged(_)) {
                    cx.emit(PdfViewEvent::TitleChanged);
                }
            }),
        ];

        Self {
            pdf_item,
            project,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            zoom: Zoom::Automatic,
            zoom_anchor: None,
            layout: None,
            page_renders: HashMap::default(),
            _subscriptions: subscriptions,
        }
    }

    fn page_count(&self, cx: &App) -> usize {
        self.pdf_item.read(cx).document.page_sizes().len()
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
        let layout = PageLayout::new(
            self.pdf_item.read(cx).document.page_sizes(),
            self.zoom,
            viewport_size,
            scale_factor,
        );
        if self.layout.as_ref() == Some(&layout) {
            return;
        }

        if let Some(location) = self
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

    fn update_page_renders(
        &mut self,
        visible_pages: Range<usize>,
        nearby_pages: Range<usize>,
        cx: &mut Context<Self>,
    ) {
        self.page_renders
            .retain(|page_index, _| nearby_pages.contains(page_index));

        let Some(layout) = &self.layout else {
            return;
        };
        let pdf_item = self.pdf_item.read(cx);
        let document_version = pdf_item.document_version;
        let document = pdf_item.document.clone();
        let hidden_pages = nearby_pages.filter(|page_index| !visible_pages.contains(page_index));
        for page_index in visible_pages.clone().chain(hidden_pages) {
            let Some(bitmap_size) = layout.bitmap_size(page_index) else {
                continue;
            };
            let key = RenderKey {
                document_version,
                bitmap_size,
            };
            let previous = self.page_renders.get(&page_index);
            if previous.is_some_and(|page_render| page_render.key == key) {
                continue;
            }
            let image = previous.and_then(|page_render| page_render.image.clone());
            self.page_renders.insert(
                page_index,
                PageRender {
                    key,
                    image,
                    _task: Self::render_page(document.clone(), page_index, bitmap_size, cx),
                },
            );
        }
    }

    fn render_page(
        document: Arc<PdfDocument>,
        page_index: usize,
        bitmap_size: Size<u16>,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(RENDER_DEBOUNCE).await;
            let Some(image) = cx
                .background_spawn(async move { document.render_page(page_index, bitmap_size) })
                .await
                .with_context(|| format!("rendering page {}", page_index + 1))
                .log_err()
            else {
                return;
            };
            this.update(cx, |this, cx| {
                if let Some(page_render) = this.page_renders.get_mut(&page_index) {
                    page_render.image = Some(Arc::new(image));
                    cx.notify();
                }
            })
            .log_err();
        })
    }

    fn render_pages(
        &mut self,
        viewport_size: Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.update_layout(viewport_size, window.scale_factor(), cx);
        let Some(layout) = &self.layout else {
            return div().into_any_element();
        };

        // The scroll container only clamps the offset after its content was built.
        let max_top = layout.size.height - viewport_size.height;
        let top = (-self.scroll_handle.offset().y).clamp(px(0.0), max_top.max(px(0.0)));
        let bottom = top + viewport_size.height;
        let visible_pages = layout.pages_between(top, bottom);
        let nearby_pages =
            layout.pages_between(top - viewport_size.height, bottom + viewport_size.height);
        let content_size = layout.size;
        let page_bounds = nearby_pages
            .clone()
            .filter_map(|page_index| Some((page_index, *layout.pages.get(page_index)?)))
            .collect::<Vec<_>>();
        self.update_page_renders(visible_pages, nearby_pages, cx);

        let border_color = cx.theme().colors().border;
        let pages = page_bounds.into_iter().map(|(page_index, bounds)| {
            let image = self
                .page_renders
                .get(&page_index)
                .and_then(|page_render| page_render.image.clone());
            div()
                .absolute()
                .left(bounds.left())
                .top(bounds.top())
                .w(bounds.size.width)
                .h(bounds.size.height)
                .bg(gpui::white())
                .child(
                    // Drawn around the page, since the image has to cover it exactly.
                    div()
                        .absolute()
                        .inset(px(-1.0))
                        .border_1()
                        .border_color(border_color),
                )
                .children(image.map(|image| {
                    img(image)
                        .absolute()
                        .inset_0()
                        .size_full()
                        .object_fit(ObjectFit::Fill)
                }))
        });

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
                    .children(pages),
            )
            .into_any_element()
    }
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
    }
}

impl Focusable for PdfView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for PdfView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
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
            .size_full()
            .relative()
            .bg(cx.theme().colors().editor_background)
            .child(PdfPagesElement {
                pdf_view: cx.entity(),
            })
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

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        _: Option<WorkspaceId>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>> {
        let pdf_item = self.pdf_item.clone();
        let project = self.project.clone();
        let zoom = self.zoom;
        let layout = self.layout.clone();
        let offset = self.scroll_handle.offset();
        Task::ready(Some(cx.new(|cx| {
            let mut this = Self::new(pdf_item, project, cx);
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
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(item, project, cx)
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
            let path = db
                .get_path(item_id, workspace_id)?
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
            cx.update(|_, cx| cx.new(|cx| Self::new(pdf_item, project, cx)))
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
        Some(cx.background_spawn(async move { db.save_path(item_id, workspace_id, path).await }))
    }

    fn should_serialize(&self, _: &Self::Event) -> bool {
        false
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
        let (pdf_view, cx) = cx.add_window_view(|_, cx| PdfView::new(pdf_item, project, cx));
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
                    let image = page_render.image.as_ref()?;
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

        const MIGRATIONS: &[&str] = &[sql!(
            CREATE TABLE pdf_viewers (
                workspace_id INTEGER,
                item_id INTEGER UNIQUE,

                path BLOB,

                PRIMARY KEY(workspace_id, item_id),
                FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id)
                ON DELETE CASCADE
            ) STRICT;
        )];
    }

    db::static_connection!(PdfViewerDb, [WorkspaceDb]);

    impl PdfViewerDb {
        query! {
            pub async fn save_path(
                item_id: ItemId,
                workspace_id: WorkspaceId,
                path: PathBuf
            ) -> Result<()> {
                INSERT OR REPLACE INTO pdf_viewers(item_id, workspace_id, path)
                VALUES (?, ?, ?)
            }
        }

        query! {
            pub fn get_path(item_id: ItemId, workspace_id: WorkspaceId) -> Result<Option<PathBuf>> {
                SELECT path
                FROM pdf_viewers
                WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}
