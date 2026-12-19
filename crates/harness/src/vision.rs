use anyhow::{anyhow, ensure};
use base64::{engine::general_purpose::STANDARD, Engine};
use image::{imageops, ImageReader, RgbaImage};
use resvg::{tiny_skia, usvg};
use serde_json::{json, Value};
use std::{fs, path::Path};
use std::{
    io::Cursor,
    sync::{Arc, LazyLock},
};

static FONTS: LazyLock<Arc<usvg::fontdb::Database>> = LazyLock::new(|| {
    let mut fonts = usvg::fontdb::Database::new();
    fonts.load_system_fonts();
    Arc::new(fonts)
});

fn decode(source: &str) -> Result<RgbaImage, &'static str> {
    let encoded = source
        .trim()
        .strip_prefix("data:image/png;base64,")
        .or_else(|| source.trim().strip_prefix("data:image/jpeg;base64,"))
        .ok_or("expected SVG or PNG/JPEG data URL")?;
    let bytes = STANDARD.decode(encoded).map_err(|_| "invalid base64")?;
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "invalid image")?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    Ok(reader
        .decode()
        .map_err(|_| "invalid or oversized image")?
        .into_rgba8())
}

pub fn is_svg(source: &str) -> bool {
    source.trim_start().starts_with('<')
        && usvg::roxmltree::Document::parse(source)
            .is_ok_and(|doc| doc.root_element().has_tag_name("svg"))
}

pub fn preview(source: &str, args: &Value) -> Result<Value, &'static str> {
    let (svg, raster, width, height) = if source.trim_start().starts_with('<') {
        let options = usvg::Options {
            fontdb: FONTS.clone(),
            image_href_resolver: usvg::ImageHrefResolver {
                resolve_data: Box::new(|_, _, _| None),
                resolve_string: Box::new(|_, _| None),
            },
            ..Default::default()
        };
        let tree = usvg::Tree::from_str(source, &options).map_err(|_| "invalid SVG")?;
        let size = tree.size().to_int_size();
        (Some(tree), None, size.width(), size.height())
    } else {
        let img = decode(source)?;
        let (w, h) = img.dimensions();
        (None, Some(img), w, h)
    };
    let (x, y, w, h) = if let Some(crop) = args["crop"].as_str() {
        let mut parts = crop.split(',').map(|s| s.trim().parse::<u32>());
        let (Some(Ok(x)), Some(Ok(y)), Some(Ok(w)), Some(Ok(h)), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err("expected crop x,y,width,height");
        };
        if x >= width || y >= height || w == 0 || h == 0 || w > width - x || h > height - y {
            return Err("crop outside image");
        }
        (x, y, w, h)
    } else {
        (0, 0, width, height)
    };
    let edge = args["max_side"]
        .as_str()
        .map_or(Ok(w.max(h).min(1024)), str::parse::<u32>)
        .map_err(|_| "invalid max_side")?;
    if !(1..=1536).contains(&edge) {
        return Err("max_side must be 1..1536");
    }
    let scale = edge as f32 / w.max(h) as f32;
    let scaled = |n: u32| ((n as f32 * scale).round() as u32).max(1);
    let (ow, oh) = (scaled(w), scaled(h));
    let png = if let Some(tree) = svg {
        let mut pixmap = tiny_skia::Pixmap::new(ow, oh).ok_or("invalid preview size")?;
        let transform =
            tiny_skia::Transform::from_scale(scale, scale).pre_translate(-(x as f32), -(y as f32));
        resvg::render(&tree, transform, &mut pixmap.as_mut());
        pixmap.encode_png().map_err(|_| "PNG encoding failed")?
    } else {
        let img = raster.unwrap();
        let crop = imageops::crop_imm(&img, x, y, w, h);
        let resized = imageops::resize(&*crop, ow, oh, imageops::FilterType::Triangle);
        let mut out = Cursor::new(Vec::new());
        resized
            .write_to(&mut out, image::ImageFormat::Png)
            .map_err(|_| "PNG encoding failed")?;
        out.into_inner()
    };
    if png.len() > 2 * 1024 * 1024 {
        return Err("preview too large, reduce max_side");
    }
    Ok(
        json!({"width":width,"height":height,"preview_width":ow,"preview_height":oh,
        "url":format!("data:image/png;base64,{}",STANDARD.encode(png))}),
    )
}

pub fn render_svg_to_png_file(svg_source: &str, out_png: &Path) -> anyhow::Result<()> {
    if let Some(parent) = out_png.parent() {
        fs::create_dir_all(parent)?;
    }
    let rendered = preview(svg_source, &serde_json::json!({}))
        .map_err(|e| anyhow!("SVG preview failed: {e}"))?;
    let url = rendered["url"]
        .as_str()
        .ok_or_else(|| anyhow!("missing preview data url"))?;
    let b64 = url
        .strip_prefix("data:image/png;base64,")
        .ok_or_else(|| anyhow!("invalid preview data url"))?;

    let bytes = STANDARD.decode(b64)?;
    fs::write(out_png, bytes)?;
    Ok(())
}

pub fn read_image_as_runtime_image(path: &Path) -> anyhow::Result<crate::runtime::RuntimeImage> {
    let bytes = fs::read(path)?;
    ensure!(bytes.len() <= 8 * 1024 * 1024, "preview image too large");
    let mime_type = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        _ => "image/png",
    };
    Ok(crate::runtime::RuntimeImage {
        mime_type: mime_type.into(),
        base64_data: STANDARD.encode(bytes),
    })
}
