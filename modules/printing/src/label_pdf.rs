//! Labels and travelers as PDF: text lines and Code 128 barcodes, placed
//! in millimetres on pages of any size. A label is one small page; a
//! traveler is A4 pages. Drawn with `krilla`, as [`crate::pdf`] is, with
//! the same bundled fonts.

use std::sync::OnceLock;

use krilla::Document;
use krilla::color::rgb;
use krilla::geom::{PathBuilder, Point};
use krilla::metadata::Metadata;
use krilla::num::NormalizedF32;
use krilla::page::PageSettings;
use krilla::paint::Fill;
use krilla::text::{Font, TextDirection};

const REGULAR: &[u8] = include_bytes!("../fonts/LiberationSans-Regular.ttf");
const BOLD: &[u8] = include_bytes!("../fonts/LiberationSans-Bold.ttf");

/// Points per millimetre.
const MM: f32 = 72.0 / 25.4;
/// The most pages one sheet makes.
pub const MAX_PAGES: usize = 200;

fn fonts() -> &'static (Font, Font) {
    static FONTS: OnceLock<(Font, Font)> = OnceLock::new();
    FONTS.get_or_init(|| {
        (
            Font::new(REGULAR.into(), 0).expect("the bundled font loads"),
            Font::new(BOLD.into(), 0).expect("the bundled font loads"),
        )
    })
}

/// One thing drawn on a page, placed in millimetres from its top left.
#[derive(Debug, Clone)]
pub enum Item {
    Text {
        x: f32,
        /// The baseline.
        y: f32,
        /// In points.
        size: f32,
        bold: bool,
        text: String,
    },
    /// A Code 128 barcode (GS1-128 with `gs1`, GS in `data` as FNC1).
    Barcode {
        x: f32,
        /// Its top.
        y: f32,
        height: f32,
        /// The narrowest bar.
        module: f32,
        data: String,
        gs1: bool,
    },
}

/// The width a barcode of `data` takes at `module`, in millimetres, quiet
/// zones left out. `None` when the data cannot be encoded.
pub fn barcode_width(data: &str, gs1: bool, module: f32) -> Option<f32> {
    let widths = crate::code128::widths(data, gs1)?;
    Some(widths.iter().map(|w| f32::from(*w)).sum::<f32>() * module)
}

/// The pages as a PDF, each `width` by `height` millimetres.
pub fn render(
    pages: &[Vec<Item>],
    width: f32,
    height: f32,
    title: &str,
) -> Result<Vec<u8>, String> {
    if pages.is_empty() {
        return Err("nothing to print".into());
    }
    if pages.len() > MAX_PAGES {
        return Err(format!("more than {MAX_PAGES} pages"));
    }
    if !(10.0..=1000.0).contains(&width) || !(10.0..=1000.0).contains(&height) {
        return Err("a page is between 10 and 1000 mm on each side".into());
    }
    let (regular, bold) = fonts();
    let mut document = Document::new();
    document.set_metadata(
        Metadata::new()
            .title(title.to_owned())
            .creator("erpcraft".into())
            .producer("erpcraft".into()),
    );
    let black = || Fill {
        paint: rgb::Color::new(0, 0, 0).into(),
        opacity: NormalizedF32::ONE,
        rule: Default::default(),
    };
    for items in pages {
        let mut page = document.start_page_with(
            PageSettings::from_wh(width * MM, height * MM).ok_or("the page size is invalid")?,
        );
        let mut surface = page.surface();
        surface.set_fill(Some(black()));
        for item in items {
            match item {
                Item::Text {
                    x,
                    y,
                    size,
                    bold: is_bold,
                    text,
                } => {
                    let font = if *is_bold { bold } else { regular };
                    surface.draw_text(
                        Point::from_xy(x * MM, y * MM),
                        font.clone(),
                        *size,
                        text,
                        false,
                        TextDirection::Auto,
                    );
                }
                Item::Barcode {
                    x,
                    y,
                    height,
                    module,
                    data,
                    gs1,
                } => {
                    let widths = crate::code128::widths(data, *gs1)
                        .ok_or_else(|| format!("'{data}' cannot be written as Code 128"))?;
                    let mut pb = PathBuilder::new();
                    let mut at = *x;
                    for (i, w) in widths.iter().enumerate() {
                        let w = f32::from(*w) * module;
                        if i % 2 == 0
                            && let Some(rect) =
                                krilla::geom::Rect::from_xywh(at * MM, y * MM, w * MM, height * MM)
                        {
                            pb.push_rect(rect);
                        }
                        at += w;
                    }
                    if let Some(path) = pb.finish() {
                        surface.draw_path(&path);
                    }
                }
            }
        }
        surface.finish();
        page.finish();
    }
    document.finish().map_err(|e| format!("{e:?}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_with_a_barcode_is_a_pdf() {
        let page = vec![
            Item::Text {
                x: 3.0,
                y: 6.0,
                size: 10.0,
                bold: true,
                text: "Widget".into(),
            },
            Item::Barcode {
                x: 3.0,
                y: 10.0,
                height: 12.0,
                module: 0.33,
                data: "ABC-123".into(),
                gs1: false,
            },
        ];
        let pdf = render(&[page], 100.0, 50.0, "label").unwrap();
        assert!(pdf.starts_with(b"%PDF"));
        assert!(render(&[], 100.0, 50.0, "x").is_err());
        assert!(barcode_width("ABC", false, 0.33).unwrap() > 10.0);
    }
}
