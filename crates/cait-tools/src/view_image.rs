use crate::{Workspace, args::decode, schema};
use async_trait::async_trait;
use cait_core::{Image, Tool, ToolContext, ToolError, ToolOutput, ToolSpec};
use image::imageops::FilterType;
use image::{DynamicImage, ImageFormat as Format, ImageReader};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::Cursor;

/// Anthropic rejects images over 5MB base64; 3MB raw is ~4MB encoded, which
/// leaves headroom.
const MAX_RAW_BYTES: usize = 3 * 1024 * 1024;
/// Providers downscale anything over 1568px on the long edge anyway, so ship
/// fewer bytes and do it here.
const MAX_EDGE: u32 = 1568;
/// Refuse absurdly large files up front. Decoding also has a pixel cap below.
const MAX_INPUT_BYTES: u64 = 50 * 1024 * 1024;
/// Decode-bomb guard: a tiny file can declare huge dimensions and balloon into
/// gigabytes of RGBA.
const MAX_PIXELS: u64 = 50_000_000;

#[derive(Clone, Debug)]
pub struct ViewImage {
    workspace: Workspace,
}

impl ViewImage {
    pub fn new(workspace: Workspace) -> Self {
        Self { workspace }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    #[serde(alias = "file_path")]
    path: String,
}

#[async_trait]
impl Tool for ViewImage {
    fn spec(&self) -> ToolSpec {
        let description = "View an image file (png, jpeg, gif, webp) so you can actually see it; it is \
            returned as vision input alongside the tool result. Use instead of `read` for \
            images.\n\nOversized images are downscaled automatically (animated gif/webp keep \
            only the first frame).";
        ToolSpec {
            name: "view_image".into(),
            description: description.into(),
            schema: schema(
                json!({
                    "path": {
                        "type": "string",
                        "description": self.workspace.path_description(),
                    },
                }),
                &["path"],
            ),
        }
    }

    async fn execute(&self, args: &Value, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: Args = decode(args)?;
        let workspace = self.workspace.clone();
        let cancel = ctx.cancel.clone();
        tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let bytes = workspace.read_bytes_limited(&args.path, MAX_INPUT_BYTES)?;
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            load(&args.path, bytes, &cancel)
        })
        .await
        .map_err(|err| ToolError::failed(err.to_string()))?
    }
}

fn load(
    path: &str,
    bytes: Vec<u8>,
    cancel: &cait_core::CancelToken,
) -> Result<ToolOutput, ToolError> {
    let (format, width, height) = probe(path, &bytes)?;
    // Decode fully even on the pass-through path: a corrupt file shipped
    // undecoded poisons message history and fails every later request.
    let pixels = image::load_from_memory_with_format(&bytes, format)
        .map_err(|err| ToolError::failed(format!("cannot decode {path}: {err}")))?;
    if cancel.is_cancelled() {
        return Err(ToolError::Cancelled);
    }

    if bytes.len() <= MAX_RAW_BYTES && width.max(height) <= MAX_EDGE {
        let size = bytes.len();
        let mut output = ToolOutput::text(caption(path, size, width, height, ""));
        output.annotation = Some(format!("{width}x{height}"));
        output.image = Some(Image {
            media_type: media_type(format).expect("probed format").into(),
            data: bytes,
        });
        return Ok(output);
    }

    // Too big for the API: downscale to fit MAX_EDGE and re-encode. JPEG stays
    // JPEG (photos recompress far smaller); everything else becomes PNG since
    // gif/webp encoding is not available here.
    let resized = width.max(height) > MAX_EDGE;
    let pixels = if resized {
        pixels.resize(MAX_EDGE, MAX_EDGE, FilterType::Triangle)
    } else {
        pixels
    };
    let mut out_format = if format == Format::Jpeg {
        Format::Jpeg
    } else {
        Format::Png
    };
    let mut encoded = encode(&pixels, out_format)?;
    if encoded.len() > MAX_RAW_BYTES && out_format == Format::Png {
        // PNG can stay huge at 1568px (e.g. noisy screenshots); JPEG is the
        // only remaining lever.
        out_format = Format::Jpeg;
        encoded = encode(&pixels, out_format)?;
    }
    if encoded.len() > MAX_RAW_BYTES {
        return Err(ToolError::failed(format!(
            "{path} is too large to view ({} after downscaling; limit {})",
            format_size(encoded.len()),
            format_size(MAX_RAW_BYTES)
        )));
    }

    let mut note = if resized {
        format!(", downscaled from {width}x{height}")
    } else {
        ", re-encoded".to_string()
    };
    // Animated gif/webp lose their animation when re-encoded.
    if matches!(format, Format::Gif | Format::WebP) {
        note.push_str(", first frame only");
    }
    let (width, height) = (pixels.width(), pixels.height());
    let mut output = ToolOutput::text(caption(path, encoded.len(), width, height, &note));
    output.annotation = Some(format!("{width}x{height}"));
    output.image = Some(Image {
        media_type: media_type(out_format).expect("encoded format").into(),
        data: encoded,
    });
    Ok(output)
}

fn probe(path: &str, bytes: &[u8]) -> Result<(Format, u32, u32), ToolError> {
    let format = image::guess_format(bytes)
        .map_err(|_| ToolError::failed(format!("{path} is not an image (unrecognized format)")))?;
    if media_type(format).is_none() {
        return Err(ToolError::failed(format!(
            "unsupported image format {}: only png, jpeg, gif, and webp can be viewed",
            format_name(format)
        )));
    }
    let (width, height) = ImageReader::with_format(Cursor::new(bytes), format)
        .into_dimensions()
        .map_err(|err| ToolError::failed(format!("cannot read image header from {path}: {err}")))?;
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(ToolError::failed(format!(
            "image too large to decode ({width}x{height}; limit {MAX_PIXELS} pixels)"
        )));
    }
    Ok((format, width, height))
}

fn encode(pixels: &DynamicImage, format: Format) -> Result<Vec<u8>, ToolError> {
    let mut out = Cursor::new(Vec::new());
    pixels
        .write_to(&mut out, format)
        .map_err(|err| ToolError::failed(format!("cannot encode image: {err}")))?;
    Ok(out.into_inner())
}

fn media_type(format: Format) -> Option<&'static str> {
    match format {
        Format::Png => Some("image/png"),
        Format::Jpeg => Some("image/jpeg"),
        Format::Gif => Some("image/gif"),
        Format::WebP => Some("image/webp"),
        _ => None,
    }
}

fn format_name(format: Format) -> &'static str {
    match format {
        Format::Jpeg => "jpeg",
        other => other.extensions_str().first().copied().unwrap_or("unknown"),
    }
}

fn format_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{}KB", bytes.div_ceil(1024))
    }
}

fn caption(path: &str, bytes: usize, width: u32, height: u32, note: &str) -> String {
    format!(
        "[image: {path} {} {width}x{height}{note}]",
        format_size(bytes)
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use cait_core::Tool;
    use serde_json::json;

    use super::*;
    use crate::args::testing::Fixture;

    fn save(fx: &Fixture<ViewImage>, name: &str, width: u32, height: u32, format: Format) {
        DynamicImage::new_rgb8(width, height)
            .save_with_format(fx.path(name), format)
            .unwrap();
    }

    fn probe_data(bytes: &[u8]) -> (Format, u32, u32) {
        let reader = ImageReader::new(Cursor::new(bytes))
            .with_guessed_format()
            .unwrap();
        let format = reader.format().unwrap();
        let (width, height) = reader.into_dimensions().unwrap();
        (format, width, height)
    }

    #[tokio::test]
    async fn an_image_is_returned_with_a_caption_and_its_bytes() {
        let fx = Fixture::new(ViewImage::new);
        save(&fx, "tiny.png", 4, 2, Format::Png);
        let output = fx.output(json!({"path": "tiny.png"})).await.unwrap();
        assert!(output.text.contains("tiny.png"), "{}", output.text);
        assert!(output.text.contains("4x2"), "{}", output.text);
        assert!(output.text.starts_with("[image: "), "{}", output.text);
        assert_eq!(output.annotation.as_deref(), Some("4x2"));
        let image = output.image.unwrap();
        assert_eq!(image.media_type, "image/png");
        assert_eq!(image.data, fs::read(fx.path("tiny.png")).unwrap());
    }

    #[tokio::test]
    async fn the_file_path_alias_is_accepted() {
        let fx = Fixture::new(ViewImage::new);
        save(&fx, "tiny.png", 1, 1, Format::Png);
        let output = fx.output(json!({"file_path": "tiny.png"})).await.unwrap();
        assert_eq!(output.annotation.as_deref(), Some("1x1"));
    }

    #[tokio::test]
    async fn what_is_not_an_image_is_rejected() {
        let fx = Fixture::new(ViewImage::new);
        fx.write("notes.txt", "plain text");
        let error = fx.run(json!({"path": "notes.txt"})).await.unwrap_err();
        assert!(error.to_string().contains("not an image"), "{error}");
    }

    #[tokio::test]
    async fn missing_and_directory_paths_are_explained() {
        let fx = Fixture::new(ViewImage::new);
        fx.write("dir/file", "x");
        let missing = fx.run(json!({"path": "missing.png"})).await.unwrap_err();
        assert_eq!(missing.kind(), Some(cait_core::FailureKind::NotFound));
        let directory = fx.run(json!({"path": "dir"})).await.unwrap_err();
        assert!(directory.to_string().contains("directory"), "{directory}");
    }

    #[tokio::test]
    async fn an_oversized_png_is_downscaled_with_an_honest_caption() {
        let fx = Fixture::new(ViewImage::new);
        save(&fx, "wide.png", 2000, 100, Format::Png);
        let output = fx.output(json!({"path": "wide.png"})).await.unwrap();
        assert!(
            output.text.contains("downscaled from 2000x100"),
            "{}",
            output.text
        );
        let image = output.image.unwrap();
        assert_eq!(image.media_type, "image/png");
        let (format, width, height) = probe_data(&image.data);
        assert_eq!(format, Format::Png);
        assert_eq!(width, 1568, "long edge must land exactly on the API limit");
        assert!(height <= 79, "aspect ratio broken: {width}x{height}");
        assert!(
            output.text.contains(&format!("{width}x{height}")),
            "caption must report shipped dimensions: {}",
            output.text
        );
    }

    #[tokio::test]
    async fn an_oversized_gif_becomes_a_png_first_frame() {
        let fx = Fixture::new(ViewImage::new);
        save(&fx, "banner.gif", 2000, 8, Format::Gif);
        let output = fx.output(json!({"path": "banner.gif"})).await.unwrap();
        let image = output.image.unwrap();
        assert_eq!(image.media_type, "image/png");
        assert!(
            output.text.contains("downscaled from 2000x8"),
            "{}",
            output.text
        );
        assert!(output.text.contains("first frame only"), "{}", output.text);
        assert_eq!(probe_data(&image.data).0, Format::Png);
    }

    #[tokio::test]
    async fn a_small_gif_passes_through_unchanged() {
        let fx = Fixture::new(ViewImage::new);
        save(&fx, "tiny.gif", 4, 2, Format::Gif);
        let output = fx.output(json!({"path": "tiny.gif"})).await.unwrap();
        let image = output.image.unwrap();
        assert_eq!(image.media_type, "image/gif");
        assert!(
            !output.text.contains("first frame only"),
            "pass-through keeps animation: {}",
            output.text
        );
        assert_eq!(image.data, fs::read(fx.path("tiny.gif")).unwrap());
    }

    #[tokio::test]
    async fn a_view_that_is_cancelled_stops() {
        let fx = Fixture::new(ViewImage::new);
        save(&fx, "tiny.png", 1, 1, Format::Png);
        fx.ctx.cancel.cancel();
        assert_eq!(
            fx.output(json!({"path": "tiny.png"})).await.unwrap_err(),
            ToolError::Cancelled
        );
    }

    #[test]
    fn the_spec_has_only_a_path_and_no_sandbox_switch() {
        let fx = Fixture::new(ViewImage::new);
        let spec = fx.tool.spec();
        assert_eq!(spec.name, "view_image");
        assert_eq!(spec.schema["additionalProperties"], false);
        assert!(spec.schema["properties"].get("path").is_some());
        assert!(spec.schema["properties"].get("sandbox").is_none());
    }
}
