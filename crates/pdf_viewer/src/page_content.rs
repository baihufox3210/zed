use std::ops::Range;

use gpui::{Bounds, Point, Size, point, size};
use hayro::{
    hayro_interpret::{
        BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
        InterpreterCache, InterpreterSettings, SoftMask,
        font::{Glyph, GlyphRun},
        hayro_cmap::{BfString, WritingMode},
        interpret_page,
        util::TransformExt as _,
    },
    hayro_syntax::{
        Pdf,
        object::{
            Array, Dict, MaybeRef, Name, Object, ObjectIdentifier, Rect, String as PdfString,
        },
        page::Page,
    },
    kurbo::{self, Affine, BezPath},
};
use project::search::SearchQuery;

/// Glyph metrics are relative to an em size of 1000 units. The actual ascent and
/// descent of a font aren't always known, so typical ones are assumed.
const UNITS_PER_EM: f64 = 1000.0;
const ASCENT: f64 = 880.0;
const DESCENT: f64 = -220.0;

/// Bounds the recursion for malformed name trees that contain themselves.
const MAX_NAME_TREE_DEPTH: usize = 32;

/// The parts of a page that can be interacted with. All coordinates are in
/// points, relative to the top left corner of the page.
#[derive(Default)]
pub struct PageContent {
    text: String,
    glyphs: Vec<TextGlyph>,
    pub links: Vec<PageLink>,
}

struct TextGlyph {
    range: Range<usize>,
    bounds: Bounds<f32>,
    line: usize,
    is_vertical: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PageLink {
    pub bounds: Bounds<f32>,
    pub target: LinkTarget,
}

#[derive(Clone, Debug, PartialEq)]
pub enum LinkTarget {
    Url(String),
    Page { page_index: usize, top: Option<f32> },
}

impl PageContent {
    pub fn extract(
        pdf: &Pdf,
        page: &Page<'_>,
        page_size: Size<f32>,
        settings: &InterpreterSettings,
    ) -> Self {
        let transform = page.initial_transform(true).to_kurbo();
        let cache = InterpreterCache::new();
        let mut context = Context::new(
            transform,
            kurbo::Rect::new(0.0, 0.0, page_size.width.into(), page_size.height.into()),
            &cache,
            page.xref(),
            settings.clone(),
        );
        let mut extractor = TextExtractor {
            page_bounds: Bounds::new(Point::default(), page_size),
            content: Self::default(),
            previous_glyph: None,
            previous_run_origin: None,
        };
        interpret_page(page, &mut context, &mut extractor);

        let mut content = extractor.content;
        content.links = extract_links(pdf, page, transform);
        content
    }

    pub fn has_text(&self) -> bool {
        !self.glyphs.is_empty()
    }

    pub fn text_in_range(&self, range: Range<usize>) -> &str {
        self.text
            .get(range.start..range.end.min(self.text.len()))
            .unwrap_or_default()
    }

    /// The boundary between two characters that is closest to the location.
    pub fn offset_at(&self, location: Point<f32>) -> Option<usize> {
        let glyph = self.closest_glyph(location)?;
        let center = glyph.bounds.center();
        let is_after = if glyph.is_vertical {
            location.y > center.y
        } else {
            location.x > center.x
        };
        Some(if is_after {
            glyph.range.end
        } else {
            glyph.range.start
        })
    }

    fn closest_glyph(&self, location: Point<f32>) -> Option<&TextGlyph> {
        // Being on the same line matters more than the distance along it.
        const LINE_DISTANCE_WEIGHT: f32 = 10.0;

        self.glyphs
            .iter()
            .map(|glyph| {
                let bounds = &glyph.bounds;
                let x_distance = (bounds.left() - location.x)
                    .max(location.x - bounds.right())
                    .max(0.0);
                let y_distance = (bounds.top() - location.y)
                    .max(location.y - bounds.bottom())
                    .max(0.0);
                let distance = if glyph.is_vertical {
                    x_distance * LINE_DISTANCE_WEIGHT + y_distance
                } else {
                    y_distance * LINE_DISTANCE_WEIGHT + x_distance
                };
                (glyph, distance)
            })
            .min_by(|(_, left), (_, right)| left.total_cmp(right))
            .map(|(glyph, _)| glyph)
    }

    pub fn word_at(&self, location: Point<f32>) -> Option<Range<usize>> {
        let glyph = self.closest_glyph(location)?;
        let is_word = |character: char| character.is_alphanumeric() || character == '_';
        let (before, after) = self.text.split_at_checked(glyph.range.start)?;
        if !after.starts_with(is_word) {
            return Some(glyph.range.clone());
        }
        let start = before.trim_end_matches(is_word).len();
        let end = self.text.len() - after.trim_start_matches(is_word).len();
        Some(start..end)
    }

    pub fn line_at(&self, location: Point<f32>) -> Option<Range<usize>> {
        let line = self.closest_glyph(location)?.line;
        let mut glyphs = self.glyphs.iter().filter(|glyph| glyph.line == line);
        let start = glyphs.next()?.range.clone();
        let end = glyphs
            .next_back()
            .map_or(start.end, |glyph| glyph.range.end);
        Some(start.start..end)
    }

    /// The areas that the text covers, with one rectangle per line.
    pub fn text_bounds(&self, range: &Range<usize>) -> Vec<Bounds<f32>> {
        let mut lines: Vec<(usize, Bounds<f32>)> = Vec::new();
        let first_glyph = self
            .glyphs
            .partition_point(|glyph| glyph.range.end <= range.start);
        for glyph in self
            .glyphs
            .iter()
            .skip(first_glyph)
            .take_while(|glyph| glyph.range.start < range.end)
        {
            match lines.last_mut() {
                Some((line, bounds)) if *line == glyph.line => {
                    *bounds = bounds.union(&glyph.bounds)
                }
                _ => lines.push((glyph.line, glyph.bounds)),
            }
        }
        lines.into_iter().map(|(_, bounds)| bounds).collect()
    }

    pub fn find(&self, query: &SearchQuery) -> Vec<Range<usize>> {
        let (unwrapped_text, removed_line_breaks) = self.unwrap_lines();
        let removed_before = |offset: usize, is_end: bool| {
            removed_line_breaks.partition_point(|removed_at| {
                *removed_at < offset || (!is_end && *removed_at == offset)
            })
        };
        let mut matches = query.search_str(&self.text);
        matches.extend(
            query
                .search_str(&unwrapped_text)
                .into_iter()
                .filter(|range| !range.is_empty())
                .map(|range| {
                    range.start + removed_before(range.start, false)
                        ..range.end + removed_before(range.end, true)
                }),
        );
        matches.sort_by_key(|range| (range.start, range.end));
        let mut previous_end = 0;
        matches.retain(|range| {
            let is_new = range.start >= previous_end && !range.is_empty();
            if is_new {
                previous_end = range.end;
            }
            is_new
        });
        matches
    }

    /// Joins the lines, so that phrases can be found when they are wrapped. Also
    /// returns the offsets in the result at which a line break was removed rather
    /// than replaced by a space, which is the case between CJK characters.
    fn unwrap_lines(&self) -> (String, Vec<usize>) {
        let mut unwrapped_text = String::with_capacity(self.text.len());
        let mut removed_line_breaks = Vec::new();
        let mut characters = self.text.chars().peekable();
        while let Some(character) = characters.next() {
            if character != '\n' {
                unwrapped_text.push(character);
            } else if unwrapped_text.ends_with(is_cjk)
                && characters.peek().copied().is_some_and(is_cjk)
            {
                removed_line_breaks.push(unwrapped_text.len());
            } else {
                unwrapped_text.push(' ');
            }
        }
        (unwrapped_text, removed_line_breaks)
    }
}

fn is_cjk(character: char) -> bool {
    matches!(
        character,
        '\u{2E80}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7AF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FE30}'..='\u{FE4F}'
            | '\u{FF00}'..='\u{FFEF}'
            | '\u{20000}'..='\u{3FFFF}'
    )
}

struct TextExtractor {
    page_bounds: Bounds<f32>,
    content: PageContent,
    previous_glyph: Option<PreviousGlyph>,
    previous_run_origin: Option<kurbo::Point>,
}

struct PreviousGlyph {
    end: kurbo::Point,
    is_vertical: bool,
}

impl TextExtractor {
    fn add_glyph(&mut self, glyph: &Glyph<'_>, transform: Affine, is_vertical: bool) {
        let Some(text) = glyph.as_unicode() else {
            return;
        };
        let mut buffer = [0; 4];
        let text = match &text {
            BfString::Char(character) => character.encode_utf8(&mut buffer),
            BfString::String(text) => text.as_str(),
        };
        if text.is_empty() || text.contains(|character: char| character.is_control()) {
            return;
        }

        let width = if is_vertical {
            UNITS_PER_EM
        } else {
            let advance_width = match glyph {
                Glyph::Outline(glyph) => glyph.advance_width(),
                Glyph::Type3(glyph) => glyph.advance_width(),
            };
            advance_width.map_or(UNITS_PER_EM / 2.0, f64::from)
        };
        let rect = transform.transform_rect_bbox(kurbo::Rect::new(0.0, DESCENT, width, ASCENT));
        let bounds = Bounds::new(
            point(rect.x0 as f32, rect.y0 as f32),
            size(rect.width() as f32, rect.height() as f32),
        );
        let is_finite = rect.is_finite() && transform.is_finite();
        if !is_finite || !self.page_bounds.contains(&bounds.center()) {
            return;
        }

        let start = transform * kurbo::Point::ZERO;
        let end = transform
            * if is_vertical {
                kurbo::Point::new(0.0, -UNITS_PER_EM)
            } else {
                kurbo::Point::new(width, 0.0)
            };
        self.add_separator(text, start, transform, is_vertical);
        self.previous_glyph = Some(PreviousGlyph { end, is_vertical });

        let content = &mut self.content;
        // Runs of spaces are used for alignment, which the text doesn't preserve.
        if text.trim().is_empty() {
            if !content.text.is_empty() && !content.text.ends_with(char::is_whitespace) {
                content.text.push(' ');
            }
            return;
        }
        let range = content.text.len()..content.text.len() + text.len();
        content.text.push_str(text);
        let line = content.glyphs.last().map_or(0, |previous: &TextGlyph| {
            let is_new_line = content
                .text
                .get(previous.range.end..range.start)
                .is_some_and(|separator| separator.contains('\n'));
            previous.line + usize::from(is_new_line)
        });
        content.glyphs.push(TextGlyph {
            range,
            bounds,
            line,
            is_vertical,
        });
    }

    /// PDFs only position glyphs, so spaces and line breaks have to be inferred
    /// from the distance between them.
    fn add_separator(
        &mut self,
        text: &str,
        start: kurbo::Point,
        transform: Affine,
        is_vertical: bool,
    ) {
        let Some(previous) = &self.previous_glyph else {
            return;
        };
        let content_text = &mut self.content.text;
        if content_text.is_empty() || content_text.ends_with('\n') {
            return;
        }

        // Measured in ems along and across the direction of the text.
        let [a, b, c, d, _, _] = transform.as_coeffs();
        let x_axis = kurbo::Vec2::new(a, b);
        let y_axis = kurbo::Vec2::new(c, d);
        let (forward, sideways) = if is_vertical {
            (-y_axis, x_axis)
        } else {
            (x_axis, y_axis)
        };
        let em = y_axis.hypot() * UNITS_PER_EM;
        if em <= f64::EPSILON || forward.hypot() <= f64::EPSILON {
            return;
        }
        let offset = start - previous.end;
        let along = offset.dot(forward) / forward.hypot() / em;
        let across = offset.dot(sideways) / sideways.hypot().max(f64::EPSILON) / em;

        if previous.is_vertical != is_vertical || across.abs() > 0.6 || along < -1.5 {
            while content_text.ends_with(' ') {
                content_text.pop();
            }
            content_text.push('\n');
        } else if along > 0.2
            && !content_text.ends_with(' ')
            && !(content_text.ends_with(is_cjk) && text.starts_with(is_cjk) && along < 1.5)
        {
            content_text.push(' ');
        }
    }
}

impl<'a> Device<'a> for TextExtractor {
    fn draw_glyph_run(
        &mut self,
        glyph_run: &GlyphRun<'_, 'a>,
        props: DrawProps<'a>,
        draw_mode: &DrawMode,
    ) {
        let Some(first_glyph) = glyph_run.glyphs().first() else {
            return;
        };
        // Text that is both filled and stroked is drawn twice.
        let origin = props.transform * first_glyph.transform() * kurbo::Point::ZERO;
        let previous_origin = self.previous_run_origin.replace(origin);
        if matches!(draw_mode, DrawMode::Stroke(_)) && previous_origin == Some(origin) {
            return;
        }

        let is_vertical = matches!(glyph_run.writing_mode(), WritingMode::Vertical);
        for glyph in glyph_run.glyphs() {
            self.add_glyph(glyph, props.transform * glyph.transform(), is_vertical);
        }
    }

    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(
        &mut self,
        _: f32,
        _: Option<SoftMask<'a>>,
        _: BlendMode,
        _: bool,
        _: bool,
    ) {
    }
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

fn extract_links(pdf: &Pdf, page: &Page<'_>, transform: Affine) -> Vec<PageLink> {
    let Some(annotations) = page.raw().get::<Array<'_>>("Annots") else {
        return Vec::new();
    };
    annotations
        .filter_iter::<Dict<'_>>()
        .filter_map(|annotation| {
            if annotation.get::<Name<'_>>("Subtype")?.as_str() != "Link" {
                return None;
            }
            let rect = annotation.get::<Rect>("Rect")?;
            let rect = transform
                .transform_rect_bbox(kurbo::Rect::new(rect.x0, rect.y0, rect.x1, rect.y1).abs());
            Some(PageLink {
                bounds: Bounds::new(
                    point(rect.x0 as f32, rect.y0 as f32),
                    size(rect.width() as f32, rect.height() as f32),
                ),
                target: link_target(pdf, &annotation)?,
            })
        })
        .collect()
}

fn link_target(pdf: &Pdf, annotation: &Dict<'_>) -> Option<LinkTarget> {
    if let Some(destination) = annotation.get::<Object<'_>>("Dest") {
        return resolve_destination(pdf, destination, true);
    }
    let action = annotation.get::<Dict<'_>>("A")?;
    match action.get::<Name<'_>>("S")?.as_str() {
        "URI" => {
            let url = action.get::<PdfString<'_>>("URI")?;
            Some(LinkTarget::Url(
                String::from_utf8_lossy(url.as_bytes()).trim().to_string(),
            ))
        }
        "GoTo" => resolve_destination(pdf, action.get::<Object<'_>>("D")?, true),
        _ => None,
    }
}

fn resolve_destination(
    pdf: &Pdf,
    destination: Object<'_>,
    can_be_named: bool,
) -> Option<LinkTarget> {
    match destination {
        Object::Array(destination) => explicit_destination(pdf, &destination),
        Object::Dict(destination) => explicit_destination(pdf, &destination.get::<Array<'_>>("D")?),
        Object::Name(name) if can_be_named => {
            let destination = catalog(pdf)?
                .get::<Dict<'_>>("Dests")?
                .get::<Object<'_>>(name.as_str())?;
            resolve_destination(pdf, destination, false)
        }
        Object::String(name) if can_be_named => {
            let names = catalog(pdf)?
                .get::<Dict<'_>>("Names")?
                .get::<Dict<'_>>("Dests")?;
            let destination = find_in_name_tree(&names, name.as_bytes(), MAX_NAME_TREE_DEPTH)?;
            resolve_destination(pdf, destination, false)
        }
        _ => None,
    }
}

fn catalog(pdf: &Pdf) -> Option<Dict<'_>> {
    pdf.xref().get::<Dict<'_>>(pdf.xref().root_id())
}

fn find_in_name_tree<'a>(node: &Dict<'a>, name: &[u8], max_depth: usize) -> Option<Object<'a>> {
    if let Some(limits) = node.get::<Array<'_>>("Limits") {
        let mut limits = limits.iter::<PdfString<'_>>();
        if let (Some(first), Some(last)) = (limits.next(), limits.next())
            && (name < first.as_bytes() || name > last.as_bytes())
        {
            return None;
        }
    }
    if let Some(entries) = node.get::<Array<'a>>("Names") {
        let mut entries = entries.iter::<Object<'a>>();
        while let (Some(key), Some(value)) = (entries.next(), entries.next()) {
            if key.into_string().is_some_and(|key| key.as_bytes() == name) {
                return Some(value);
            }
        }
    }
    let max_depth = max_depth.checked_sub(1)?;
    node.get::<Array<'a>>("Kids")?
        .filter_iter::<Dict<'a>>()
        .find_map(|child| find_in_name_tree(&child, name, max_depth))
}

fn explicit_destination(pdf: &Pdf, destination: &Array<'_>) -> Option<LinkTarget> {
    let pages = pdf.pages();
    let page_index = match destination.raw_iter().next()? {
        MaybeRef::Ref(reference) => {
            let page_id = ObjectIdentifier::from(reference);
            pages
                .iter()
                .position(|page| page.raw().obj_id() == Some(page_id))?
        }
        MaybeRef::NotRef(page_index) => usize::try_from(page_index.into_i32()?).ok()?,
    };
    let page = pages.get(page_index)?;

    let mut parameters = destination.iter::<Object<'_>>().skip(1);
    let kind = parameters.next().and_then(Object::into_name);
    let coordinates = parameters.map(Object::into_f32).collect::<Vec<_>>();
    let coordinate = |index: usize| coordinates.get(index).copied().flatten();
    let (left, top) = match kind.as_ref().map(|kind| kind.as_str()) {
        Some("XYZ") => (coordinate(0), coordinate(1)),
        Some("FitH" | "FitBH") => (None, coordinate(0)),
        Some("FitR") => (coordinate(0), coordinate(3)),
        _ => (None, None),
    };
    Some(LinkTarget::Page {
        page_index,
        top: top.map(|top| {
            let location = kurbo::Point::new(left.unwrap_or(0.0).into(), top.into());
            (page.initial_transform(true).to_kurbo() * location).y as f32
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_finding_wrapped_text() {
        let content = PageContent {
            text: "支援瀏\n覽功能 and\nmore 瀏覽".to_string(),
            ..Default::default()
        };
        let find = |query: &str| {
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
            content
                .find(&query)
                .into_iter()
                .map(|range| content.text_in_range(range))
                .collect::<Vec<_>>()
        };
        assert_eq!(find("瀏覽"), ["瀏\n覽", "瀏覽"]);
        assert_eq!(find("支援瀏"), ["支援瀏"]);
        assert_eq!(find("覽功能"), ["覽功能"]);
        assert_eq!(find("AND MORE"), ["and\nmore"]);
        assert!(find("missing").is_empty());
    }
}
