use crate::{BackgroundPosition, BackgroundSettingsContent, BackgroundSize, SettingsStore};
use anyhow::Context as _;
use gpui::{
    AnyElement, App, Asset, AssetLogger, Bounds, Corners, Hsla, ImageCacheError, ImageFrame,
    ImgResourceLoader, ObjectFit, Pixels, ReadGlobal as _, RenderImage, Resource, Window,
    prelude::*,
};
use std::{
    hash::{Hash, Hasher},
    path::Path,
    sync::Arc,
    time::Duration,
};
use util::ResultExt as _;

#[derive(Clone, Copy)]
pub enum Region {
    Editor,
    Panels,
    Assistant,
    Terminal,
    Chrome,
}

impl Region {
    const ALL: [Region; 5] = [
        Region::Editor,
        Region::Panels,
        Region::Assistant,
        Region::Terminal,
        Region::Chrome,
    ];
}

/// The background settings, only when an image is set and shown.
fn active(cx: &App) -> Option<&BackgroundSettingsContent> {
    SettingsStore::global(cx)
        .merged_settings()
        .background
        .as_ref()
        .filter(|settings| settings.enabled == Some(true) && settings.image_path.is_some())
}

pub fn is_enabled(cx: &App) -> bool {
    active(cx).is_some_and(|settings| {
        Region::ALL
            .into_iter()
            .any(|region| selected(settings, region))
    })
}

pub fn includes(region: Region, cx: &App) -> bool {
    active(cx).is_some_and(|settings| selected(settings, region))
}

fn selected(settings: &BackgroundSettingsContent, region: Region) -> bool {
    match settings.scope.unwrap_or_default() {
        crate::BackgroundScope::Window => true,
        crate::BackgroundScope::Editor => matches!(region, Region::Editor),
        crate::BackgroundScope::Custom => match region {
            Region::Editor => settings.editor.unwrap_or(true),
            Region::Panels => settings.panels.unwrap_or(true),
            Region::Assistant => settings.assistant.unwrap_or(true),
            Region::Terminal => settings.terminal.unwrap_or(true),
            Region::Chrome => settings.chrome.unwrap_or(true),
        },
    }
}

fn fraction(value: Option<f32>, default: f32) -> f32 {
    value.unwrap_or(default).clamp(0.0, 1.0)
}

pub fn region_color(color: Hsla, region: Region, cx: &App) -> Hsla {
    if includes(region, cx) {
        color.opacity(0.0)
    } else {
        color
    }
}

pub fn render_window(color: Hsla, cx: &App) -> Option<AnyElement> {
    if !is_enabled(cx) {
        return None;
    }
    render_image(color, cx)
}

pub fn surface_color(color: Hsla, cx: &App) -> Hsla {
    region_color(color, Region::Panels, cx)
}

pub fn chrome_surface_color(color: Hsla, region: Region, cx: &App) -> Hsla {
    match active(cx) {
        Some(settings) if selected(settings, region) => {
            color.opacity(fraction(settings.surface_opacity, 0.25))
        }
        _ => color,
    }
}

pub fn message_color(color: Hsla, cx: &App) -> Hsla {
    match active(cx) {
        Some(settings) if selected(settings, Region::Assistant) => {
            color.opacity(fraction(settings.message_opacity, 0.8))
        }
        _ => color,
    }
}

fn render_image(color: Hsla, cx: &App) -> Option<AnyElement> {
    let settings = active(cx)?;
    let path: Arc<Path> = Path::new(settings.image_path.as_ref()?).into();
    let blur = settings.blur.unwrap_or(0.0);
    let fit = match settings.size.unwrap_or_default() {
        BackgroundSize::Cover => ObjectFit::Cover,
        BackgroundSize::Contain => ObjectFit::Contain,
        BackgroundSize::Stretch => ObjectFit::Fill,
    };
    let position = match settings.position.unwrap_or_default() {
        BackgroundPosition::Center => (0.5, 0.5),
        BackgroundPosition::Top => (0.5, 0.0),
        BackgroundPosition::Bottom => (0.5, 1.0),
        BackgroundPosition::Left => (0.0, 0.5),
        BackgroundPosition::Right => (1.0, 0.5),
    };
    Some(
        gpui::div()
            .absolute()
            .inset_0()
            .size_full()
            .overflow_hidden()
            .bg(color)
            .child(
                gpui::canvas(
                    |_, _, _| (),
                    move |bounds, _, window, cx| {
                        paint_background_image(path, fit, position, blur, bounds, window, cx);
                    },
                )
                .absolute()
                .inset_0()
                .size_full()
                .opacity(fraction(settings.image_opacity, 1.0)),
            )
            .child(
                gpui::div()
                    .absolute()
                    .inset_0()
                    .size_full()
                    .bg(gpui::black().opacity(fraction(settings.overlay_opacity, 0.0))),
            )
            .child(
                gpui::div()
                    .absolute()
                    .inset_0()
                    .size_full()
                    .bg(color.opacity(fraction(settings.editor_opacity, 0.8))),
            )
            .into_any_element(),
    )
}

fn paint_background_image(
    path: Arc<Path>,
    fit: ObjectFit,
    position: (f32, f32),
    blur: f32,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(Ok(mut image)) = window.use_asset::<ImgResourceLoader>(&Resource::Path(path), cx)
    else {
        return;
    };
    let radius = blur_radius_in_tenths(blur);
    if radius > 0 {
        let source = BlurredImageSource { image, radius };
        let Some(Ok(blurred)) = window.use_asset::<AssetLogger<BlurredImage>>(&source, cx) else {
            return;
        };
        image = blurred;
    }
    if image.frame_count() == 0 {
        return;
    }
    let image_bounds = position_image(bounds, fit.get_bounds(bounds, image.size(0)), position);
    window
        .paint_image(bounds, image_bounds, Corners::default(), image, 0, false)
        .log_err();
}

fn position_image(
    bounds: Bounds<Pixels>,
    mut image_bounds: Bounds<Pixels>,
    (horizontal, vertical): (f32, f32),
) -> Bounds<Pixels> {
    image_bounds.origin.x =
        bounds.origin.x + (bounds.size.width - image_bounds.size.width) * horizontal;
    image_bounds.origin.y =
        bounds.origin.y + (bounds.size.height - image_bounds.size.height) * vertical;
    image_bounds
}

fn blur_radius_in_tenths(blur: f32) -> u16 {
    (blur.clamp(0.0, 30.0) * 10.0).round() as u16
}

#[derive(Clone)]
struct BlurredImageSource {
    image: Arc<RenderImage>,
    radius: u16,
}

impl Hash for BlurredImageSource {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.image.id.hash(state);
        self.radius.hash(state);
    }
}

struct BlurredImage;

impl Asset for BlurredImage {
    type Source = BlurredImageSource;
    type Output = Result<Arc<RenderImage>, ImageCacheError>;

    fn load(
        source: Self::Source,
        _: &mut App,
    ) -> impl Future<Output = Self::Output> + Send + 'static {
        async move { Ok(blur_image(&source.image, source.radius)?) }
    }
}

fn blur_image(image: &RenderImage, radius: u16) -> anyhow::Result<Arc<RenderImage>> {
    let size = image.size(0);
    let width = u32::try_from(size.width.0)?;
    let height = u32::try_from(size.height.0)?;
    let bytes = image.as_bytes(0).context("empty background image")?;
    // The channels are BGRA, which makes no difference because each one is blurred separately.
    let buffer = image::RgbaImage::from_raw(width, height, bytes.to_vec())
        .context("invalid background image dimensions")?;
    let blurred = image::imageops::blur(&buffer, f32::from(radius) / 10.0);
    let frame = ImageFrame::from_bgra(width, height, blurred.into_raw(), Duration::ZERO)?;
    Ok(Arc::new(RenderImage::from_frames([frame])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px, size};

    #[test]
    fn position_anchors_the_fitted_image() {
        let bounds = Bounds::new(point(px(10.), px(20.)), size(px(100.), px(100.)));
        let image = Bounds::new(point(px(0.), px(0.)), size(px(200.), px(50.)));
        let origin = |position| position_image(bounds, image, position).origin;
        assert_eq!(origin((0.0, 0.0)), point(px(10.), px(20.)));
        assert_eq!(origin((0.5, 0.5)), point(px(-40.), px(45.)));
        assert_eq!(origin((1.0, 1.0)), point(px(-90.), px(70.)));
    }

    #[test]
    fn blur_spreads_pixels_and_keeps_the_size() -> anyhow::Result<()> {
        let mut pixels = [0, 0, 0, 255].repeat(81);
        pixels[40 * 4] = 255;
        let frame = ImageFrame::from_bgra(9, 9, pixels, Duration::ZERO)?;
        let blurred = blur_image(&RenderImage::from_frames([frame]), 20)?;
        let bytes = blurred.as_bytes(0).context("missing frame")?;
        assert_eq!(bytes.len(), 9 * 9 * 4);
        assert!(bytes[40 * 4] < 255);
        assert!(bytes[41 * 4] > 0);
        assert_eq!(bytes[41 * 4 + 1], 0);
        Ok(())
    }
    use crate::BackgroundScope;

    #[test]
    fn scope_selects_regions_without_losing_custom_choices() {
        let mut settings = BackgroundSettingsContent {
            scope: Some(BackgroundScope::Custom),
            editor: Some(false),
            panels: Some(true),
            assistant: Some(false),
            terminal: Some(true),
            chrome: Some(false),
            ..Default::default()
        };
        let regions = Region::ALL;
        assert_eq!(
            regions.map(|region| selected(&settings, region)),
            [false, true, false, true, false]
        );
        settings.scope = Some(BackgroundScope::Window);
        assert!(
            regions
                .into_iter()
                .all(|region| selected(&settings, region))
        );
        settings.scope = Some(BackgroundScope::Editor);
        assert_eq!(
            regions.map(|region| selected(&settings, region)),
            [true, false, false, false, false]
        );
        settings.scope = Some(BackgroundScope::Custom);
        assert_eq!(
            regions.map(|region| selected(&settings, region)),
            [false, true, false, true, false]
        );
    }
}
