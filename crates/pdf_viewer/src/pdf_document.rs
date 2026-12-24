use std::{
    sync::{Arc, LazyLock},
    time::Duration,
};

use anyhow::{Context as _, Result, anyhow};
use collections::HashMap;
use gpui::{ImageFrame, RenderImage, Size, size};
use hayro::{
    RenderCache, RenderSettings,
    hayro_interpret::{
        InterpreterSettings,
        font::{FallbackFontQuery, FontData, FontQuery},
        hayro_cmap::CidFamily,
        util::TransformExt as _,
    },
    hayro_syntax::{DecryptionError, LoadPdfError, Pdf},
    kurbo::Affine,
    vello_cpu::{
        PixmapMut, RasterizerSettings, RenderContext, Resources, TargetInit,
        color::palette::css::WHITE,
    },
};
use parking_lot::Mutex;

/// Malformed page boxes can claim near-infinite dimensions, which would break
/// layout arithmetic.
const MAX_PAGE_DIMENSION: f32 = 100_000.0;

pub struct PdfDocument {
    pdf: Pdf,
    page_sizes: Vec<Size<f32>>,
    interpreter_settings: InterpreterSettings,
}

impl PdfDocument {
    pub fn parse(bytes: Vec<u8>) -> Result<Self> {
        let pdf = Pdf::new(bytes).map_err(|error| match error {
            LoadPdfError::Decryption(DecryptionError::PasswordProtected) => {
                anyhow!("Password-protected PDFs are not supported")
            }
            LoadPdfError::Decryption(error) => anyhow!("Could not decrypt the PDF: {error}"),
            LoadPdfError::Invalid => anyhow!("The file is not a valid PDF"),
        })?;
        let page_sizes = pdf
            .pages()
            .iter()
            .map(|page| {
                let (width, height) = page.render_dimensions();
                size(
                    width.min(MAX_PAGE_DIMENSION),
                    height.min(MAX_PAGE_DIMENSION),
                )
            })
            .collect::<Vec<_>>();
        anyhow::ensure!(!page_sizes.is_empty(), "The PDF has no pages");

        Ok(Self {
            pdf,
            page_sizes,
            interpreter_settings: InterpreterSettings {
                font_resolver: Arc::new({
                    let system_fonts = SystemFontCache::default();
                    move |query| match query {
                        FontQuery::Standard(font) => Some(font.get_font_data()),
                        FontQuery::Fallback(query) => system_fonts
                            .load(query)
                            .or_else(|| Some(query.pick_standard_font().get_font_data())),
                    }
                }),
                ..Default::default()
            },
        })
    }

    /// The size of each page in points (1/72 of an inch).
    pub fn page_sizes(&self) -> &[Size<f32>] {
        &self.page_sizes
    }

    /// Rasterizes a page to a bitmap of exactly the given size.
    pub fn render_page(&self, page_index: usize, bitmap_size: Size<u16>) -> Result<RenderImage> {
        let page = self
            .pdf
            .pages()
            .get(page_index)
            .context("page index out of range")?;
        let page_size = self
            .page_sizes
            .get(page_index)
            .context("page index out of range")?;
        let Size { width, height } = bitmap_size;

        let transform = Affine::scale_non_uniform(
            f64::from(width) / f64::from(page_size.width),
            f64::from(height) / f64::from(page_size.height),
        ) * page.initial_transform(true).to_kurbo();
        let mut context = RenderContext::new(width, height);
        hayro::render_into(
            page,
            &RenderCache::new(),
            &self.interpreter_settings,
            &RenderSettings::default(),
            &mut context,
            transform,
        );
        context.flush();

        let mut pixels = vec![0; usize::from(width) * usize::from(height) * 4];
        let pixmap =
            PixmapMut::new(width, height, &mut pixels).context("invalid page bitmap size")?;
        context.render_with(
            pixmap,
            &mut Resources::default(),
            RasterizerSettings {
                target_init: TargetInit::Clear(WHITE),
                ..Default::default()
            },
        );
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }

        Ok(RenderImage::from_frames([ImageFrame::from_bgra(
            width.into(),
            height.into(),
            pixels,
            Duration::ZERO,
        )?]))
    }
}

/// Resolves fonts that a PDF references without embedding them. The fonts built
/// into the renderer only cover Latin text, so CJK documents would otherwise
/// show up without any text.
#[derive(Default)]
struct SystemFontCache {
    loaded_fonts: Mutex<HashMap<fontdb::ID, (FontData, u32)>>,
}

impl SystemFontCache {
    fn load(&self, query: &FallbackFontQuery) -> Option<(FontData, u32)> {
        static SYSTEM_FONTS: LazyLock<fontdb::Database> = LazyLock::new(|| {
            let mut database = fontdb::Database::new();
            database.load_system_fonts();
            database
        });

        let font_id = find_system_font(&SYSTEM_FONTS, query)?;
        if let Some(font) = self.loaded_fonts.lock().get(&font_id) {
            return Some(font.clone());
        }
        let font = SYSTEM_FONTS.with_face_data(font_id, |data, face_index| {
            let data: FontData = Arc::new(data.to_vec());
            (data, face_index)
        })?;
        self.loaded_fonts.lock().insert(font_id, font.clone());
        Some(font)
    }
}

fn find_system_font(database: &fontdb::Database, query: &FallbackFontQuery) -> Option<fontdb::ID> {
    if let Some(post_script_name) = &query.post_script_name
        && let Some(face) = database
            .faces()
            .find(|face| face.post_script_name == *post_script_name)
    {
        return Some(face.id);
    }

    let cjk_families = query
        .character_collection
        .as_ref()
        .map(|collection| cjk_font_families(&collection.family, query.is_serif))
        .unwrap_or_default();
    let families = [&query.font_family, &query.font_name]
        .into_iter()
        .flatten()
        .map(String::as_str)
        .chain(cjk_families.iter().copied())
        .map(fontdb::Family::Name)
        .collect::<Vec<_>>();
    database.query(&fontdb::Query {
        families: &families,
        weight: if query.is_bold {
            fontdb::Weight::BOLD
        } else {
            fontdb::Weight(query.font_weight.clamp(1, 1000) as u16)
        },
        stretch: fontdb::Stretch::Normal,
        style: if query.is_italic {
            fontdb::Style::Italic
        } else {
            fontdb::Style::Normal
        },
    })
}

fn cjk_font_families(family: &CidFamily, is_serif: bool) -> &'static [&'static str] {
    match (family, is_serif) {
        (CidFamily::AdobeCNS1, true) => &[
            "PMingLiU",
            "Songti TC",
            "Noto Serif CJK TC",
            "Noto Serif TC",
            "Microsoft JhengHei",
            "Heiti TC",
            "Noto Sans CJK TC",
            "Noto Sans TC",
            "Droid Sans Fallback",
        ],
        (CidFamily::AdobeCNS1, false) => &[
            "Microsoft JhengHei",
            "Heiti TC",
            "Noto Sans CJK TC",
            "Noto Sans TC",
            "Noto Serif CJK TC",
            "Droid Sans Fallback",
        ],
        (CidFamily::AdobeGB1, true) => &[
            "SimSun",
            "Songti SC",
            "Noto Serif CJK SC",
            "Noto Serif SC",
            "Microsoft YaHei",
            "Heiti SC",
            "Noto Sans CJK SC",
            "Noto Sans SC",
            "Droid Sans Fallback",
        ],
        (CidFamily::AdobeGB1, false) => &[
            "Microsoft YaHei",
            "Heiti SC",
            "Noto Sans CJK SC",
            "Noto Sans SC",
            "Noto Serif CJK SC",
            "Droid Sans Fallback",
        ],
        (CidFamily::AdobeJapan1, true) => &[
            "Yu Mincho",
            "MS Mincho",
            "Hiragino Mincho ProN",
            "Noto Serif CJK JP",
            "Noto Serif JP",
            "Yu Gothic",
            "MS Gothic",
            "Hiragino Sans",
            "Noto Sans CJK JP",
            "Noto Sans JP",
            "Droid Sans Fallback",
        ],
        (CidFamily::AdobeJapan1, false) => &[
            "Yu Gothic",
            "MS Gothic",
            "Hiragino Sans",
            "Noto Sans CJK JP",
            "Noto Sans JP",
            "Noto Serif CJK JP",
            "Droid Sans Fallback",
        ],
        (CidFamily::AdobeKorea1, true) => &[
            "Batang",
            "AppleMyungjo",
            "Noto Serif CJK KR",
            "Noto Serif KR",
            "Malgun Gothic",
            "Apple SD Gothic Neo",
            "Noto Sans CJK KR",
            "Noto Sans KR",
            "Droid Sans Fallback",
        ],
        (CidFamily::AdobeKorea1, false) => &[
            "Malgun Gothic",
            "Apple SD Gothic Neo",
            "Noto Sans CJK KR",
            "Noto Sans KR",
            "Noto Serif CJK KR",
            "Droid Sans Fallback",
        ],
        (CidFamily::AdobeIdentity | CidFamily::Custom { .. }, _) => &[],
    }
}
