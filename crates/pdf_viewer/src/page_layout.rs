use std::ops::Range;

use gpui::{Bounds, Pixels, Point, Size, point, px, size};

pub const MIN_ZOOM: f32 = 0.1;
pub const MAX_ZOOM: f32 = 8.0;
pub const PAGE_MARGIN: Pixels = px(16.0);

/// PDF points are 1/72 of an inch while logical pixels are 1/96 of an inch, so
/// this is the scale at which a zoom of 100% matches the physical page size.
const PIXELS_PER_POINT: f32 = 96.0 / 72.0;

/// Bounds the memory used by the bitmap of a single page to 64 MiB. Pages that
/// would need more are rasterized at a lower resolution and scaled up.
const MAX_BITMAP_PIXELS: f32 = 16.0 * 1024.0 * 1024.0;
/// The texture size that every GPU we support can handle.
const MAX_BITMAP_DIMENSION: f32 = 8192.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Zoom {
    /// Fit the width of the view, without enlarging the page past 100%.
    Automatic,
    FitToWidth,
    Level(f32),
}

/// The placement of all pages in a single, vertically scrolling column.
#[derive(Clone, Debug, PartialEq)]
pub struct PageLayout {
    pub zoom_level: f32,
    pub size: Size<Pixels>,
    pub pages: Vec<Bounds<Pixels>>,
    scale_factor: f32,
}

/// A location in the document that is independent of the zoom level.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DocumentPosition {
    pub page_index: usize,
    pub page_fraction: Point<f32>,
    /// The distance to the page for locations in the margins, which don't scale.
    pub margin_offset: Point<Pixels>,
}

/// A part of a page that is rasterized separately, because the page is too large
/// to do so at once.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DetailRegion {
    pub page_size: Size<u32>,
    pub bounds: Bounds<u32>,
}

impl DetailRegion {
    pub fn contains(&self, other: &Self) -> bool {
        self.page_size == other.page_size
            && self.bounds.left() <= other.bounds.left()
            && self.bounds.top() <= other.bounds.top()
            && self.bounds.right() >= other.bounds.right()
            && self.bounds.bottom() >= other.bounds.bottom()
    }
}

impl PageLayout {
    pub fn new(
        page_sizes: &[Size<f32>],
        zoom: Zoom,
        viewport_size: Size<Pixels>,
        scale_factor: f32,
    ) -> Self {
        let widest_page = page_sizes
            .iter()
            .fold(1.0_f32, |widest, page_size| widest.max(page_size.width));
        let fit_to_width =
            (viewport_size.width - PAGE_MARGIN * 2.0) / px(widest_page * PIXELS_PER_POINT);
        let zoom_level = match zoom {
            Zoom::Automatic => fit_to_width.min(1.0),
            Zoom::FitToWidth => fit_to_width,
            Zoom::Level(level) => level,
        }
        .clamp(MIN_ZOOM, MAX_ZOOM);

        // Bitmaps are only sharp if they line up with device pixels.
        let snap = |value: f32| px((value * scale_factor).round() / scale_factor);
        let scale = zoom_level * PIXELS_PER_POINT;
        let one_device_pixel = px(1.0 / scale_factor);
        let page_sizes = page_sizes.iter().map(|page_size| {
            size(
                snap(page_size.width * scale).max(one_device_pixel),
                snap(page_size.height * scale).max(one_device_pixel),
            )
        });

        let content_width = page_sizes
            .clone()
            .fold(px(0.0), |widest, page_size| widest.max(page_size.width))
            + PAGE_MARGIN * 2.0;
        let width = content_width.max(viewport_size.width);

        let mut top = PAGE_MARGIN;
        let mut pages = Vec::with_capacity(page_sizes.len());
        for page_size in page_sizes {
            let left = snap(((width - page_size.width) / 2.0).into());
            pages.push(Bounds::new(point(left, top), page_size));
            top += page_size.height + PAGE_MARGIN;
        }

        Self {
            zoom_level,
            size: size(width, top.max(viewport_size.height)),
            pages,
            scale_factor,
        }
    }

    pub fn pages_between(&self, top: Pixels, bottom: Pixels) -> Range<usize> {
        let start = self.pages.partition_point(|page| page.bottom() <= top);
        let end = self.pages.partition_point(|page| page.top() < bottom);
        start..end.max(start)
    }

    /// The page that takes up the most space between the given positions,
    /// relative to its own size.
    pub fn most_visible_page(&self, top: Pixels, bottom: Pixels) -> usize {
        let mut most_visible = None;
        for page_index in self.pages_between(top, bottom) {
            let Some(page) = self.pages.get(page_index) else {
                continue;
            };
            let visible_height = page.bottom().min(bottom) - page.top().max(top);
            let visible_fraction = visible_height / page.size.height;
            // The tolerance keeps rounding errors from preferring a later page
            // when several of them are entirely visible.
            if most_visible.is_none_or(|(_, fraction)| visible_fraction > fraction + 0.01) {
                most_visible = Some((page_index, visible_fraction));
            }
        }
        most_visible.map_or(0, |(page_index, _)| page_index)
    }

    pub fn position_at(&self, location: Point<Pixels>) -> Option<DocumentPosition> {
        let page_index = self
            .pages
            .partition_point(|page| page.bottom() < location.y)
            .min(self.pages.len().checked_sub(1)?);
        let page = self.pages.get(page_index)?;
        let page_fraction = point(
            ((location.x - page.origin.x) / page.size.width).clamp(0.0, 1.0),
            ((location.y - page.origin.y) / page.size.height).clamp(0.0, 1.0),
        );
        Some(DocumentPosition {
            page_index,
            page_fraction,
            margin_offset: location - point_in_page(page, page_fraction),
        })
    }

    pub fn location_of(&self, position: DocumentPosition) -> Option<Point<Pixels>> {
        let last_page_index = self.pages.len().checked_sub(1)?;
        let page = self.pages.get(position.page_index.min(last_page_index))?;
        Some(point_in_page(page, position.page_fraction) + position.margin_offset)
    }

    /// The size of the page in device pixels.
    fn device_size(&self, page_index: usize) -> Option<Size<f32>> {
        let page = self.pages.get(page_index)?;
        Some(
            page.size
                .map(|dimension| (f32::from(dimension) * self.scale_factor).round()),
        )
    }

    pub fn bitmap_size(&self, page_index: usize) -> Option<Size<u32>> {
        let device_size = self.device_size(page_index)?;
        let reduction = (MAX_BITMAP_PIXELS / (device_size.width * device_size.height))
            .sqrt()
            .min(MAX_BITMAP_DIMENSION / device_size.width.max(device_size.height))
            .min(1.0);
        Some(device_size.map(|dimension| (dimension * reduction).round().max(1.0) as u32))
    }

    /// The part of the page within the viewport, extended by the given fraction of
    /// the viewport. Returns `None` if the bitmap of the page isn't reduced.
    pub fn detail_region(
        &self,
        page_index: usize,
        viewport: Bounds<Pixels>,
        overscan: f32,
    ) -> Option<DetailRegion> {
        let page = self.pages.get(page_index)?;
        let page_size = self
            .device_size(page_index)?
            .map(|dimension| dimension as u32);
        if self.bitmap_size(page_index)? == page_size {
            return None;
        }

        let range = |start: Pixels, length: Pixels, page_start: Pixels, page_length: u32| {
            let length = f32::from(length) * self.scale_factor;
            let overscan = (length * overscan)
                .min((MAX_BITMAP_DIMENSION - length) / 2.0 - 1.0)
                .max(0.0);
            let start = f32::from(start - page_start) * self.scale_factor;
            let end = (start + length + overscan).ceil().max(0.0) as u32;
            let start = (start - overscan).floor().max(0.0) as u32;
            let end = end.min(page_length);
            (end > start).then_some((start, end - start))
        };
        let (left, width) = range(
            viewport.left(),
            viewport.size.width,
            page.left(),
            page_size.width,
        )?;
        let (top, height) = range(
            viewport.top(),
            viewport.size.height,
            page.top(),
            page_size.height,
        )?;
        Some(DetailRegion {
            page_size,
            bounds: Bounds::new(point(left, top), size(width, height)),
        })
    }
}

fn point_in_page(page: &Bounds<Pixels>, fraction: Point<f32>) -> Point<Pixels> {
    page.origin + point(page.size.width * fraction.x, page.size.height * fraction.y)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn letter_pages(count: usize) -> Vec<Size<f32>> {
        vec![size(612.0, 792.0); count]
    }

    #[test]
    fn test_zoom_modes() {
        let pages = letter_pages(2);
        let zoom_level = |zoom, viewport_width: f32| {
            PageLayout::new(&pages, zoom, size(px(viewport_width), px(600.0)), 1.0).zoom_level
        };

        assert_eq!(zoom_level(Zoom::Automatic, 2000.0), 1.0);
        assert_eq!(zoom_level(Zoom::Automatic, 440.0), 0.5);
        assert_eq!(zoom_level(Zoom::FitToWidth, 440.0), 0.5);
        assert_eq!(zoom_level(Zoom::FitToWidth, 1664.0), 2.0);
        assert_eq!(zoom_level(Zoom::Level(1.5), 440.0), 1.5);
        assert_eq!(zoom_level(Zoom::Level(100.0), 440.0), MAX_ZOOM);
        assert_eq!(zoom_level(Zoom::FitToWidth, 0.0), MIN_ZOOM);
    }

    #[test]
    fn test_pages_are_stacked_and_centered() {
        let layout = PageLayout::new(
            &[size(612.0, 792.0), size(306.0, 396.0)],
            Zoom::Level(1.0),
            size(px(1000.0), px(600.0)),
            1.0,
        );

        assert_eq!(
            layout.pages,
            vec![
                Bounds::new(point(px(92.0), px(16.0)), size(px(816.0), px(1056.0))),
                Bounds::new(point(px(296.0), px(1088.0)), size(px(408.0), px(528.0))),
            ]
        );
        assert_eq!(layout.size, size(px(1000.0), px(1632.0)));

        assert_eq!(layout.pages_between(px(0.0), px(600.0)), 0..1);
        assert_eq!(layout.pages_between(px(600.0), px(1200.0)), 0..2);
        assert_eq!(layout.pages_between(px(1075.0), px(1080.0)), 1..1);
        assert_eq!(layout.pages_between(px(1200.0), px(1800.0)), 1..2);
    }

    #[test]
    fn test_most_visible_page() {
        let layout = PageLayout::new(
            &letter_pages(4),
            Zoom::Level(0.5),
            size(px(1000.0), px(1200.0)),
            1.0,
        );
        // Each page is 528px tall, so two of them are entirely visible.
        assert_eq!(layout.most_visible_page(px(0.0), px(1200.0)), 0);
        assert_eq!(layout.most_visible_page(px(500.0), px(1700.0)), 1);
        assert_eq!(layout.most_visible_page(px(544.0), px(1744.0)), 1);
        assert_eq!(layout.most_visible_page(px(1800.0), px(3000.0)), 3);
    }

    #[test]
    fn test_document_position_is_stable_across_zoom_levels() {
        let pages = letter_pages(3);
        let viewport_size = size(px(1000.0), px(600.0));
        let layout = PageLayout::new(&pages, Zoom::Level(1.0), viewport_size, 1.0);
        let zoomed_layout = PageLayout::new(&pages, Zoom::Level(2.0), viewport_size, 1.0);

        let second_page_center = layout.pages[1].center();
        let position = layout
            .position_at(second_page_center)
            .expect("the document has pages");
        assert_eq!(layout.location_of(position), Some(second_page_center));
        assert_eq!(
            zoomed_layout.location_of(position),
            Some(zoomed_layout.pages[1].center())
        );

        let document_top = layout
            .position_at(point(px(500.0), px(0.0)))
            .expect("the document has pages");
        assert_eq!(
            zoomed_layout.location_of(document_top).map(|top| top.y),
            Some(px(0.0))
        );
    }

    #[test]
    fn test_bitmap_size() {
        let viewport_size = size(px(1000.0), px(600.0));
        let layout = |page_size, zoom_level, scale_factor| {
            PageLayout::new(
                &[page_size],
                Zoom::Level(zoom_level),
                viewport_size,
                scale_factor,
            )
        };

        let letter = size(612.0, 792.0);
        assert_eq!(
            layout(letter, 1.0, 2.0).bitmap_size(0),
            Some(size(1632, 2112))
        );
        assert_eq!(layout(letter, 1.0, 2.0).bitmap_size(1), None);

        for (page_size, zoom_level) in [
            (letter, 8.0),
            (size(100_000.0, 100_000.0), 8.0),
            (size(1.0, 100_000.0), 0.1),
        ] {
            let bitmap_size = layout(page_size, zoom_level, 2.0)
                .bitmap_size(0)
                .expect("the page should exist");
            let width = bitmap_size.width;
            let height = bitmap_size.height;
            assert!(width >= 1 && height >= 1);
            assert!(width.max(height) <= 8192);
            assert!(width * height <= 17 * 1024 * 1024);
        }
    }
}
