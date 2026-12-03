use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use image::{DynamicImage, codecs::jpeg::JpegEncoder, imageops::FilterType};
use lopdf::{Document, Object, ObjectId, Stream, dictionary};

use crate::{atomic_file, image_ops::list_page_images};

#[derive(Debug, Eq, PartialEq)]
pub struct PdfSummary {
    pub pages: usize,
    pub output: PathBuf,
}

pub fn create_pdf(
    input: &Path,
    output: &Path,
    resize: f32,
    quality: u8,
    overwrite: bool,
) -> Result<PdfSummary> {
    ensure!(
        (0.1..=1.0).contains(&resize),
        "resize must be between 0.1 and 1.0"
    );
    ensure!(
        (1..=100).contains(&quality),
        "quality must be between 1 and 100"
    );
    ensure!(
        overwrite || !output.exists(),
        "output already exists; pass --overwrite to replace it: {}",
        output.display()
    );
    let pages = list_page_images(input)?;
    ensure!(
        !pages.is_empty(),
        "no page_*.png images found in {}",
        input.display()
    );

    let mut doc = Document::with_version("1.5");
    let parent = doc.new_object_id();
    let mut kids = Vec::with_capacity(pages.len());
    for path in &pages {
        let image = image::open(path)
            .with_context(|| format!("failed to open image: {}", path.display()))?;
        let page = add_page(&mut doc, parent, image, resize, quality)
            .with_context(|| format!("failed to embed image: {}", path.display()))?;
        kids.push(Object::Reference(page));
    }
    doc.objects.insert(
        parent,
        dictionary! {
            "Type" => "Pages", "Count" => kids.len() as i64, "Kids" => kids,
        }
        .into(),
    );
    let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => parent });
    let title = input
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("Kindle capture");
    let info = doc.add_object(dictionary! { "Title" => lopdf::text_string(title) });
    doc.trailer.set("Root", catalog);
    doc.trailer.set("Info", info);

    if let Some(parent) = output.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create PDF output directory: {}",
                parent.display()
            )
        })?;
    }
    atomic_file::write(output, overwrite, |file| Ok(doc.save_to(file)?))?;
    Ok(PdfSummary {
        pages: pages.len(),
        output: output.to_owned(),
    })
}

fn add_page(
    doc: &mut Document,
    parent: ObjectId,
    image: DynamicImage,
    resize: f32,
    quality: u8,
) -> Result<ObjectId> {
    let (width, height, stream) = if resize < 1.0 {
        let width = ((image.width() as f32 * resize).round() as u32).max(1);
        let height = ((image.height() as f32 * resize).round() as u32).max(1);
        let rgb = image
            .resize_exact(width, height, FilterType::Lanczos3)
            .into_rgb8();
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, quality).encode_image(&rgb)?;
        let mut stream = image_stream(width, height, "DeviceRGB", 8, jpeg);
        stream.dict.set("Filter", "DCTDecode");
        (width, height, stream)
    } else {
        (image.width(), image.height(), lossless_stream(doc, image)?)
    };
    let image_id = doc.add_object(stream);
    // Capture pixels use 96 DPI; PDF user space uses 72 points per inch.
    let w = width as f32 * (72.0 / 96.0);
    let h = height as f32 * (72.0 / 96.0);
    let draw_image = format!("q {w} 0 0 {h} 0 0 cm /PageImage Do Q");
    let contents = doc.add_object(Stream::new(dictionary! {}, draw_image.into_bytes()));
    Ok(doc.add_object(dictionary! {
        "Type" => "Page", "Parent" => parent,
        "MediaBox" => vec![0.into(), 0.into(), w.into(), h.into()],
        "Resources" => dictionary! { "XObject" => dictionary! { "PageImage" => image_id } },
        "Contents" => contents,
    }))
}

fn image_stream(width: u32, height: u32, space: &str, bits: u8, data: Vec<u8>) -> Stream {
    Stream::new(
        dictionary! {
            "Type" => "XObject", "Subtype" => "Image", "Width" => width, "Height" => height,
            "ColorSpace" => space, "BitsPerComponent" => i64::from(bits),
        },
        data,
    )
}

fn lossless_stream(doc: &mut Document, image: DynamicImage) -> Result<Stream> {
    let (width, height) = (image.width(), image.height());
    let color = image.color();
    let stride = usize::from(color.bytes_per_pixel());
    let sample = stride / usize::from(color.channel_count());
    ensure!(matches!(sample, 1 | 2), "unsupported PNG sample depth");
    let bits = (sample * 8) as u8;
    let space = if color.has_color() {
        "DeviceRGB"
    } else {
        "DeviceGray"
    };
    let mut pixels = image.into_bytes();
    if sample == 2 && cfg!(target_endian = "little") {
        for word in pixels.as_chunks_mut::<2>().0 {
            word.swap(0, 1);
        }
    }
    let mut alpha_id = None;
    if color.has_alpha() {
        let alpha_len = pixels.len() / stride * sample;
        let mut alpha = Vec::with_capacity(alpha_len);
        let mut colors = Vec::with_capacity(pixels.len() - alpha_len);
        for pixel in pixels.chunks_exact(stride) {
            let (channels, opacity) = pixel.split_at(stride - sample);
            colors.extend_from_slice(channels);
            alpha.extend_from_slice(opacity);
        }
        pixels = colors;
        if alpha.iter().any(|&byte| byte != 255) {
            let mut mask = image_stream(width, height, "DeviceGray", bits, alpha);
            mask.compress()?;
            alpha_id = Some(doc.add_object(mask));
        }
    }
    let mut stream = image_stream(width, height, space, bits, pixels);
    if let Some(mask) = alpha_id {
        stream.dict.set("SMask", mask);
    }
    stream.compress()?;
    Ok(stream)
}
