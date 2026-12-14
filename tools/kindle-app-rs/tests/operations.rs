use std::fs;
use std::path::Path;

use image::{ImageFormat, Rgb, RgbImage};
use kindle_capture::image_ops::CropBox;
use kindle_capture::operations::{DuplicateThresholds, create_pdf, dedupe_tail, trim_images};
use tempfile::tempdir;

const ZERO_TOLERANCE: DuplicateThresholds = DuplicateThresholds {
    hash_distance: 0,
    mean_difference: 0.0,
    size_kb: None,
    size_ratio: None,
};

fn save_fixture(path: &Path, width: u32, height: u32, value: u8) {
    let image = RgbImage::from_pixel(width, height, Rgb([value, value, value]));
    image.save_with_format(path, ImageFormat::Png).unwrap();
}

#[test]
fn trim_creates_selected_crops_without_touching_sources() {
    let directory = tempdir().unwrap();
    let input = directory.path().join("input");
    let output = directory.path().join("output");
    fs::create_dir(&input).unwrap();
    save_fixture(&input.join("page_0001.png"), 100, 80, 10);
    save_fixture(&input.join("page_0002.png"), 100, 80, 20);

    let summary = trim_images(
        &input,
        &output,
        CropBox {
            left: 10,
            top: 5,
            right: 90,
            bottom: 65,
        },
        Some(&[2]),
    )
    .unwrap();

    assert_eq!(summary.processed, 1);
    assert!(!output.join("page_0001.png").exists());
    assert_eq!(
        image::open(output.join("page_0002.png")).unwrap().width(),
        80
    );
    assert_eq!(
        image::open(input.join("page_0002.png")).unwrap().width(),
        100
    );
    assert!(output.join("trim_metadata.json").exists());
}

#[test]
fn dedupe_is_a_dry_run_by_default_and_apply_moves_recoverable_files() {
    let directory = tempdir().unwrap();
    let input = directory.path();
    save_fixture(&input.join("page_0001.png"), 32, 32, 0);
    save_fixture(&input.join("page_0002.png"), 32, 32, 255);
    save_fixture(&input.join("page_0003.png"), 32, 32, 255);

    let preview = dedupe_tail(input, ZERO_TOLERANCE, 1, false).unwrap();
    assert_eq!(preview.duplicates.len(), 1);
    assert!(input.join("page_0003.png").exists());

    let applied = dedupe_tail(input, ZERO_TOLERANCE, 1, true).unwrap();
    assert_eq!(applied.duplicates.len(), 1);
    assert!(!input.join("page_0003.png").exists());
    assert!(input.join(".dedupe-trash/page_0003.png").exists());
}

#[test]
fn dedupe_checks_all_recovery_paths_before_moving_any_pages() {
    let directory = tempdir().unwrap();
    let input = directory.path();
    for page in 1..=3 {
        save_fixture(&input.join(format!("page_{page}.png")), 32, 32, 0);
    }
    let trash = input.join(".dedupe-trash");
    fs::create_dir(&trash).unwrap();
    fs::write(trash.join("page_2.png"), b"keep").unwrap();

    let error = dedupe_tail(input, ZERO_TOLERANCE, 1, true).unwrap_err();
    assert!(error.to_string().contains("refusing to overwrite"));
    assert_eq!(fs::read(trash.join("page_2.png")).unwrap(), b"keep");
    assert!(input.join("page_2.png").is_file());
    assert!(input.join("page_3.png").is_file());
}

#[test]
fn dedupe_updates_web_pages_by_page_number_without_adding_top_level_fields() {
    let directory = tempdir().unwrap();
    let input = directory.path();
    save_fixture(&input.join("page_0001.png"), 32, 32, 0);
    save_fixture(&input.join("page_0002.png"), 32, 32, 255);
    save_fixture(&input.join("page_0003.png"), 32, 32, 255);
    fs::write(
        input.join("metadata.json"),
        r#"{
          "asin":"B0H6W8JQ6B",
          "layout":"double",
          "total_pages":3,
          "position_range":[1,30],
          "capture_range":[1,30],
          "captured_at":"2026-08-31T17:00:00+09:00",
          "pages":[
            {"page":1,"location":{"current":1,"total":30,"percent":3},"timestamp":"a"},
            {"page":2,"location":{"current":15,"total":30,"percent":50},"timestamp":"b"},
            {"page":3,"location":{"current":15,"total":30,"percent":50},"timestamp":"c"}
          ]
        }"#,
    )
    .unwrap();

    dedupe_tail(input, ZERO_TOLERANCE, 1, true).unwrap();

    let metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(input.join("metadata.json")).unwrap()).unwrap();
    let keys = metadata.as_object().unwrap().keys().collect::<Vec<_>>();
    assert_eq!(metadata["total_pages"], 2);
    assert_eq!(metadata["pages"].as_array().unwrap().len(), 2);
    assert_eq!(metadata["pages"][1]["page"], 2);
    assert_eq!(
        keys,
        [
            "asin",
            "capture_range",
            "captured_at",
            "layout",
            "pages",
            "position_range",
            "total_pages"
        ]
    );
}

#[test]
fn pdf_contains_one_page_per_input_image() {
    let directory = tempdir().unwrap();
    let input = directory.path().join("input");
    let output = directory.path().join("book.pdf");
    fs::create_dir(&input).unwrap();
    save_fixture(&input.join("page_0001.png"), 120, 80, 20);
    save_fixture(&input.join("page_0002.png"), 80, 120, 220);

    let summary = create_pdf(&input, &output, 1.0, 85, false).unwrap();
    let document = lopdf::Document::load(&output).unwrap();

    assert_eq!(summary.pages, 2);
    assert_eq!(document.get_pages().len(), 2);
    let original = fs::read(&output).unwrap();
    assert!(create_pdf(&input, &output, 1.0, 85, false).is_err());
    assert_eq!(fs::read(&output).unwrap(), original);
}

#[test]
fn pdf_preserves_neighboring_partial_file() {
    let directory = tempdir().unwrap();
    let input = directory.path();
    save_fixture(&input.join("page_0001.png"), 32, 32, 40);
    let partial = input.join(".book.pdf.partial");
    fs::write(&partial, b"keep").unwrap();

    create_pdf(input, &input.join("book.pdf"), 1.0, 85, false).unwrap();

    assert_eq!(fs::read(partial).unwrap(), b"keep");
}

#[test]
fn pdf_keeps_full_size_capture_pixels_at_default_resize() {
    let directory = tempdir().unwrap();
    let input = directory.path();
    let output = input.join("full-size.pdf");
    RgbImage::from_pixel(1600, 1200, Rgb([12, 34, 56]))
        .save(input.join("page_0001.png"))
        .unwrap();

    create_pdf(input, &output, 1.0, 85, false).unwrap();
    let doc = lopdf::Document::load(output).unwrap();
    let pages = doc.get_pages();
    let images = doc.get_page_images(pages[&1]).unwrap();
    assert_eq!((images[0].width, images[0].height), (1600, 1200));
    let stream = doc.get_object(images[0].id).unwrap().as_stream().unwrap();
    assert_eq!(
        stream.get_plain_content().unwrap(),
        [12, 34, 56].repeat(1600 * 1200)
    );
}

#[test]
fn pdf_preserves_transparency_and_sixteen_bit_grayscale() {
    let directory = tempdir().unwrap();
    let input = directory.path();
    let output = input.join("alpha.pdf");
    image::ImageBuffer::from_pixel(8, 4, image::LumaA([0x1234_u16, 0xabcd]))
        .save(input.join("page_0001.png"))
        .unwrap();
    create_pdf(input, &output, 1.0, 85, false).unwrap();
    let doc = lopdf::Document::load(output).unwrap();
    let pages = doc.get_pages();
    let images = doc.get_page_images(pages[&1]).unwrap();
    let stream = doc.get_object(images[0].id).unwrap().as_stream().unwrap();
    assert_eq!(images[0].bits_per_component, Some(16));
    assert_eq!(stream.get_plain_content().unwrap(), [0x12, 0x34].repeat(32));
    let mask = stream.dict.get(b"SMask").unwrap().as_reference().unwrap();
    let alpha = doc.get_object(mask).unwrap().as_stream().unwrap();
    assert_eq!(alpha.get_plain_content().unwrap(), [0xab, 0xcd].repeat(32));
}

#[test]
fn resized_pdf_embeds_the_requested_jpeg_without_reencoding() {
    let directory = tempdir().unwrap();
    let input = directory.path();
    let output = input.join("resized.pdf");
    let color = Rgb([71, 92, 144]);
    RgbImage::from_pixel(48, 64, color)
        .save(input.join("page_0001.png"))
        .unwrap();
    for quality in [40, 90] {
        create_pdf(input, &output, 0.5, quality, true).unwrap();
        let doc = lopdf::Document::load(&output).unwrap();
        let pages = doc.get_pages();
        let images = doc.get_page_images(pages[&1]).unwrap();
        assert_eq!((images[0].width, images[0].height), (24, 32));
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality)
            .encode_image(&RgbImage::from_pixel(24, 32, color))
            .unwrap();
        assert_eq!(images[0].content, jpeg);
    }
}
