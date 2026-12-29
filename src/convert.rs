//! Re-encode an image, on this machine.
//!
//! The `image` crate can only write lossless WebP, which is the wrong tool for the
//! job — the whole point is trading a little quality for a lot of bytes. This uses
//! libwebp directly for both, and picks between them by whether the source has
//! meaningful transparency.
//!
//! AVIF goes through libavif's libaom backend, with libyuv colour conversion where
//! packaged. The system libraries are the same path as `avifenc`, without starting a
//! process per image.
//!
//! JPEG XL encoding uses jixel and decoding uses jxl-oxide, both in Rust.
//!
//! JPEG goes through mozjpeg (pure Rust). Its container has no alpha plane, so a
//! see-through source is composited onto white and reported with a warning rather
//! than silently altered or refused.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use image::DynamicImage;
use libwebp_sys::{
    WEBP_ENCODER_ABI_VERSION, WebPConfig, WebPConfigInitInternal, WebPData, WebPDataClear,
    WebPEncode, WebPMemoryWrite, WebPMemoryWriter, WebPMemoryWriterClear, WebPMemoryWriterInit,
    WebPMuxAssemble, WebPMuxDelete, WebPMuxError, WebPMuxNew, WebPMuxSetChunk, WebPMuxSetImage,
    WebPPicture, WebPPictureFree, WebPPictureImportRGB, WebPPictureImportRGBA,
    WebPPictureInitInternal, WebPPreset, WebPValidateConfig,
};

/// Encoder quality, 1 to 100. `None` means lossless.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quality(pub Option<f32>);

impl Quality {
    pub const LOSSLESS: Self = Self(None);

    pub fn lossy(value: f32) -> Self {
        Self(Some(value.clamp(1., 100.)))
    }

    pub fn label(&self) -> String {
        match self.0 {
            None => "lossless".to_string(),
            Some(value) => format!("q{}", value.round() as u32),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    Failed,
    LosslessNeedsEightBit,
    LosslessNeedsIntegerSamples,
    /// The image would need more decoded memory than one file may hold.
    TooLarge,
    /// AVIF orientation or crop metadata is outside the supported preparation subset.
    UnsupportedAvifTransform,
    ProfileNotAttached,
    KeepFormatUnavailable(String),
    ExtensionLies(String, &'static str),
    AnimatedGif,
    AnimatedPng,
    AnimatedWebP,
    AnimatedJpegXl,
    SourceChanged,
    OutputChanged,
    OutsideOutput,
    UnsafeOutputPath,
    OverwritesSource,
    BackupOccupied(PathBuf),
    BackupFailed,
    InstallFailed,
    OriginalLeftInBackup(PathBuf),
    RecordNotWritten(String),
    StalePartial(PathBuf),
}

impl Failure {
    pub fn reason(&self) -> Option<String> {
        match self {
            Self::Failed => None,
            Self::LosslessNeedsEightBit => {
                Some("lossless WebP cannot keep more than 8 bits per colour channel".into())
            }
            Self::LosslessNeedsIntegerSamples => {
                Some("lossless JPEG XL cannot keep 32-bit floating point samples".into())
            }
            Self::TooLarge => Some("this image is too large to convert".into()),
            Self::UnsupportedAvifTransform => {
                Some("AVIF orientation transforms are not supported".into())
            }
            Self::ProfileNotAttached => Some("the colour profile could not be attached".into()),
            Self::KeepFormatUnavailable(name) => {
                Some(format!("keep format is not available for {name}"))
            }
            Self::ExtensionLies(extension, probed) => Some(format!(
                "named .{extension} but the bytes are {probed}; convert it explicitly"
            )),
            Self::AnimatedGif => Some("animated GIFs are not converted".into()),
            Self::AnimatedPng => Some("animated PNG files are not converted".into()),
            Self::AnimatedWebP => Some("animated WebP files are not converted".into()),
            Self::AnimatedJpegXl => Some("animated JPEG XL files are not converted".into()),
            Self::SourceChanged => Some(
                "the source changed while it was being converted; nothing was installed".into(),
            ),
            Self::OutputChanged => {
                Some("the output changed after planning; it was left untouched".into())
            }
            Self::OutsideOutput => Some("the target is outside the output folder".into()),
            Self::UnsafeOutputPath => {
                Some("a folder on the way to the target is not a plain folder".into())
            }
            Self::OverwritesSource => Some("the output would overwrite a source image".into()),
            Self::BackupOccupied(path) => Some(format!(
                "an earlier run already backed up an original here: {}",
                path.display()
            )),
            Self::BackupFailed => {
                Some("the original could not be moved into the backup folder".into())
            }
            Self::InstallFailed => {
                Some("the finished file could not take its place; the original is unchanged".into())
            }
            Self::OriginalLeftInBackup(path) => Some(format!(
                "the finished file could not take its place and the original is in the backup: {}",
                path.display()
            )),
            Self::RecordNotWritten(reason) => {
                Some(format!("the run record could not be written: {reason}"))
            }
            Self::StalePartial(path) => Some(format!(
                "a leftover partial file is in the way: {}",
                path.display()
            )),
        }
    }
}

/// Longest edge of the exported image. `None` leaves the source alone.
///
/// This is where most of the weight actually is. Re-encoding a 6400px photo as AVIF
/// still hands back a 6400px photo, which is the wrong image for a web page however
/// well it is compressed.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub struct MaxEdge(pub Option<u32>);

impl MaxEdge {
    pub const FULL: Self = Self(None);

    /// The sizes offered in the window, in order. Listed once so the buttons and the
    /// value they select cannot disagree.
    pub const PRESETS: [Self; 4] = [
        Self::FULL,
        Self(Some(2400)),
        Self(Some(1600)),
        Self(Some(1000)),
    ];

    pub fn label(&self) -> String {
        match self.0 {
            None => "full".to_string(),
            Some(edge) => format!("{edge}px"),
        }
    }

    /// A size typed into the window. The same rule as `--max-edge`: a positive whole
    /// number of pixels. An emptied box means the source size again; anything else
    /// is `None`, and the caller leaves the current size alone rather than guess.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.is_empty() {
            return Some(Self::FULL);
        }
        text.parse()
            .ok()
            .filter(|edge| *edge > 0)
            .map(|edge| Self(Some(edge)))
    }

    /// Scale `image` down to fit. Never scales up: an 800px source asked to fit 2000px
    /// is already inside the budget, and stretching it would invent detail.
    pub fn apply(&self, image: DynamicImage) -> DynamicImage {
        let Some(edge) = self.0 else {
            return image;
        };
        if image.width().max(image.height()) <= edge {
            return image;
        }
        // Lanczos3 rather than the fast filter used for thumbnails: this one is what
        // gets shipped, and a soft downscale wastes the bytes it saves.
        image.resize(edge, edge, image::imageops::FilterType::Lanczos3)
    }
}

/// The container to write.
///
/// `Same` keeps each source's own container, so `hero.jpg` comes out as `hero.jpg`
/// and every `<img src>` that named it still resolves. With a max edge it is the
/// "just make them smaller" run. `Png` exists for that path alone: the window and
/// the CLI never offer it, because a PNG is only ever the right output for a PNG.
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq)]
pub enum Format {
    WebP,
    Avif,
    JpegXl,
    Jpeg,
    Png,
    Same,
}

impl Format {
    /// `None` for `Same`: the output keeps whatever extension the source has.
    pub fn extension(&self) -> Option<&'static str> {
        match self {
            Format::WebP => Some("webp"),
            Format::Avif => Some("avif"),
            Format::JpegXl => Some("jxl"),
            Format::Jpeg => Some("jpg"),
            Format::Png => Some("png"),
            Format::Same => None,
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            Format::WebP => "webp",
            Format::Avif => "avif",
            Format::JpegXl => "jxl",
            Format::Jpeg => "jpeg",
            Format::Png => "png",
            Format::Same => "same",
        }
    }

    /// `Same` says no: a folder holds JPEGs and AVIFs side by side, and the label
    /// would be true of some files and false of the rest.
    pub fn supports_lossless(self) -> bool {
        matches!(self, Self::WebP | Self::JpegXl | Self::Png)
    }

    /// The window's word for the format. `Same` is a verb in the window ("Keep"),
    /// where "SAME" beside four container names would read as a fifth.
    pub fn display(&self) -> &'static str {
        match self {
            Format::WebP => "WEBP",
            Format::Avif => "AVIF",
            Format::JpegXl => "JXL",
            Format::Jpeg => "JPEG",
            Format::Png => "PNG",
            Format::Same => "Keep",
        }
    }

    /// The format a source's name promises, or `None` when no encoder here answers
    /// to that name. Reads nothing: the comparison view asks during a render.
    pub fn from_extension(source: &Path) -> Option<Format> {
        let extension = source.extension()?.to_string_lossy().to_lowercase();
        match extension.as_str() {
            "jpg" | "jpeg" | "jpe" => Some(Format::Jpeg),
            "png" => Some(Format::Png),
            "webp" => Some(Format::WebP),
            "avif" => Some(Format::Avif),
            "jxl" => Some(Format::JpegXl),
            _ => None,
        }
    }

    /// The encoder `Same` means for one source. The name is what the output keeps,
    /// so the name and the bytes have to agree: a PNG called `.jpg` is the audit's
    /// own headline finding, and writing a lossy JPEG under that name would report
    /// the lie as a conversion. It is refused by name, as is anything without an
    /// encoder here. Reads the file header, so this belongs off the main thread.
    pub fn resolve(self, source: &Path) -> Result<Format, Failure> {
        if self != Format::Same {
            return Ok(self);
        }
        let (extension, format) = same_extension(source)?;
        if let Some(entry) = crate::scan::probe(source)
            && entry.extension_lies()
        {
            return Err(Failure::ExtensionLies(
                extension,
                crate::scan::format_name(entry.format),
            ));
        }
        Ok(format)
    }

    /// Resolve after decoding the bounded source snapshot. `Same` must not use
    /// `resolve` at the processing boundary: that path probe could see one file,
    /// while the decoder later consumes a replacement under the same name.
    pub(crate) fn resolve_content(
        self,
        source: &Path,
        content: crate::scan::FileFormat,
    ) -> Result<Format, Failure> {
        if self != Format::Same {
            return Ok(self);
        }
        let (extension, format) = same_extension(source)?;
        if let Some((_, actual)) = crate::scan::extension_lie(source, content) {
            return Err(Failure::ExtensionLies(extension, actual));
        }
        Ok(format)
    }
}

fn same_extension(source: &Path) -> Result<(String, Format), Failure> {
    let extension = source
        .extension()
        .map(|extension| extension.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if extension.is_empty() {
        return Err(Failure::KeepFormatUnavailable(
            "a file with no extension".into(),
        ));
    }
    let format = Format::from_extension(source)
        .ok_or_else(|| Failure::KeepFormatUnavailable(extension.to_uppercase()))?;
    Ok((extension, format))
}

/// A non-fatal change the encoder had to make to write the requested format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Warning {
    /// JPEG has no alpha channel, so see-through pixels were composited onto white.
    FlattenedOntoWhite,
}

impl Warning {
    pub fn reason(self) -> &'static str {
        match self {
            Self::FlattenedOntoWhite => "transparency flattened onto white",
        }
    }
}

/// The result of re-encoding one file.
#[derive(Clone, Debug, PartialEq)]
pub struct Converted {
    /// The source may have changed since the audit. Report the bytes the
    /// encoder actually consumed alongside the output it produced.
    pub source_bytes: u64,
    pub written: PathBuf,
    pub bytes: u64,
    /// Dimensions actually written, which differ from the source when resizing.
    pub width: u32,
    pub height: u32,
    /// Set when the encoder had to adapt the source (such as flattening alpha
    /// onto white for JPEG) so callers can warn without refusing the file.
    pub warning: Option<Warning>,
}

impl Converted {
    pub fn grew(&self) -> bool {
        self.bytes > self.source_bytes
    }

    pub fn saving_percent(&self) -> f32 {
        self.source_bytes.saturating_sub(self.bytes) as f32 / self.source_bytes.max(1) as f32 * 100.
    }
}

/// Encode `image` in `format` at whatever AVIF speed the process is currently set
/// to. For callers with no run or request to freeze — the thumbnail cache, a
/// Studio candidate, a test — the global dial is the only answer there is.
///
/// Anything that also records or caches what it encoded uses `encode_with_speed`
/// instead, so the bytes and the record cannot come from two different reads of a
/// setting the user can change mid-run.
///
/// `profile` is the source's ICC profile, which every output format here can carry.
/// A file being written to disk passes what it was decoded with, or the colours it
/// was tagged with are lost on the way out.
pub fn encode(
    image: &DynamicImage,
    format: Format,
    quality: Quality,
    profile: Option<&[u8]>,
) -> Result<Vec<u8>, Failure> {
    encode_with_speed(image, format, quality, profile, crate::avif::speed())
}

/// The same encode at an explicitly frozen AVIF speed.
///
/// Speed changes the bytes libaom writes, so the run that stamps a manifest, the
/// comparison that keys a cache on it and the estimate that quotes a size all have
/// to encode at the speed they captured, not at the speed the settings file happens
/// to hold when the encoder is finally reached.
pub fn encode_with_speed(
    image: &DynamicImage,
    format: Format,
    quality: Quality,
    profile: Option<&[u8]>,
    avif_speed: u8,
) -> Result<Vec<u8>, Failure> {
    encode_with_speed_and_warning(image, format, quality, profile, avif_speed)
        .map(|(encoded, _)| encoded)
}

fn encode_with_speed_and_warning(
    image: &DynamicImage,
    format: Format,
    quality: Quality,
    profile: Option<&[u8]>,
    avif_speed: u8,
) -> Result<(Vec<u8>, Option<Warning>), Failure> {
    let profile = profile.filter(|profile| !profile.is_empty());
    match format {
        Format::WebP => {
            let encoded = encode_webp(image, quality).ok_or(Failure::Failed)?;
            let encoded = match profile {
                Some(profile) => {
                    attach_webp_profile(&encoded, profile).ok_or(Failure::ProfileNotAttached)?
                }
                None => encoded,
            };
            Ok((encoded, None))
        }
        Format::Avif => encode_avif(image, quality, profile, avif_speed)
            .map(|encoded| (encoded, None))
            .ok_or(Failure::Failed),
        Format::JpegXl => encode_jpeg_xl(image, quality, profile)
            .map(|encoded| (encoded, None))
            .ok_or(Failure::Failed),
        Format::Jpeg => {
            let (encoded, warning) = encode_jpeg(image, quality)?;
            let encoded = match profile {
                Some(profile) => {
                    attach_jpeg_profile(&encoded, profile).ok_or(Failure::ProfileNotAttached)?
                }
                None => encoded,
            };
            Ok((encoded, warning))
        }
        Format::Png => encode_png(image, profile)
            .map(|encoded| (encoded, None))
            .ok_or(Failure::Failed),
        // Callers resolve `Same` against the source before encoding; there is no
        // source here to resolve it against.
        Format::Same => Err(Failure::Failed),
    }
}

/// PNG is lossless whatever the quality says, so the only knob worth turning is
/// how hard the deflater works. The samples go in at the source's own depth: a
/// 16-bit PNG asked to keep its format keeps its bits.
///
/// `Default` was measured 44% faster for 2.1% larger output on 16 real PNGs
/// (16.1s vs 28.9s debug). Best stays: output bytes are the product, and PNG
/// runs are rare enough that the time is not the bottleneck.
fn encode_png(image: &DynamicImage, profile: Option<&[u8]>) -> Option<Vec<u8>> {
    let mut encoded = Vec::new();
    let mut encoder = image::codecs::png::PngEncoder::new_with_quality(
        &mut encoded,
        image::codecs::png::CompressionType::Best,
        image::codecs::png::FilterType::Adaptive,
    );
    if let Some(profile) = profile {
        image::ImageEncoder::set_icc_profile(&mut encoder, profile.to_vec()).ok()?;
    }
    image::ImageEncoder::write_image(
        encoder,
        image.as_bytes(),
        image.width(),
        image.height(),
        image.color().into(),
    )
    .ok()?;
    Some(encoded)
}

/// The JPEG encoder writes no metadata, so the profile goes in by hand: APP2 segments
/// tagged `ICC_PROFILE`, at most 65519 profile bytes each, right after the JFIF
/// APP0 the spec wants first. Every decoder that reads a profile reads it there.
fn attach_jpeg_profile(encoded: &[u8], profile: &[u8]) -> Option<Vec<u8>> {
    const CHUNK: usize = 65_533 - 14;
    let mut at = 2;
    if encoded.get(at..at + 2) == Some(&[0xff, 0xe0]) {
        let length = encoded.get(at + 2..at + 4)?;
        at += 2 + usize::from(u16::from_be_bytes([length[0], length[1]]));
    }
    let count = u8::try_from(profile.chunks(CHUNK).len()).ok()?;
    let mut tagged = Vec::with_capacity(encoded.len() + profile.len() + 18 * usize::from(count));
    tagged.extend_from_slice(encoded.get(..at)?);
    for (index, chunk) in profile.chunks(CHUNK).enumerate() {
        tagged.extend_from_slice(&[0xff, 0xe2]);
        tagged.extend_from_slice(&(chunk.len() as u16 + 16).to_be_bytes());
        tagged.extend_from_slice(b"ICC_PROFILE\0");
        tagged.extend_from_slice(&[index as u8 + 1, count]);
        tagged.extend_from_slice(chunk);
    }
    tagged.extend_from_slice(&encoded[at..]);
    Some(tagged)
}

/// 4:2:0 subsampling and baseline scans: what every camera and CMS writes, so the
/// output opens everywhere the source did. mozjpeg's trellis quantization and
/// optimised Huffman tables buy the size: at the same SSIMULACRA2 score 70 it came
/// out 11% smaller than libjpeg-turbo on photos, for about nine times the encode
/// time, which is still well under a WebP encode. It is a pure-Rust port, so it
/// cannot collide with the libjpeg-turbo symbols the decoders link. A grayscale
/// source stays one plane; promoted to RGB it would pay for two chroma planes of
/// nothing. Lossless never reaches here; the window and the CLI both refuse it for
/// JPEG, so `None` only has to be safe.
fn encode_jpeg(
    image: &DynamicImage,
    quality: Quality,
) -> Result<(Vec<u8>, Option<Warning>), Failure> {
    let encoder = mozjpeg_rs::Encoder::new(mozjpeg_rs::Preset::BaselineBalanced)
        .quality(quality.0.unwrap_or(100.).round().clamp(1., 100.) as u8)
        .subsampling(mozjpeg_rs::Subsampling::S420);
    let (width, height) = (image.width(), image.height());
    let flattened = has_transparency(image);
    // Photographs already arrive as RGB8 or Luma8: borrow those buffers instead of
    // copying every pixel into a second frame before the compressor reads it. A
    // source with real transparency must be composited onto white rather than
    // handed to `to_rgb8()`, which drops the alpha plane and exposes whatever RGB
    // values sat underneath transparent pixels (usually black).
    let encoded = if flattened {
        match image {
            DynamicImage::ImageLumaA8(buffer) => {
                let gray = flatten_luma_a8_onto_white(buffer);
                encoder.encode_gray(&gray, width, height)
            }
            DynamicImage::ImageLumaA16(buffer) => {
                let gray = flatten_luma_a16_onto_white(buffer);
                encoder.encode_gray(&gray, width, height)
            }
            DynamicImage::ImageRgba8(buffer) => {
                let rgb = flatten_rgba8_onto_white(buffer);
                encoder.encode_rgb(&rgb, width, height)
            }
            DynamicImage::ImageRgba16(buffer) => {
                let rgb = flatten_rgba16_onto_white(buffer);
                encoder.encode_rgb(&rgb, width, height)
            }
            DynamicImage::ImageRgba32F(buffer) => {
                let rgb = flatten_rgba32f_onto_white(buffer);
                encoder.encode_rgb(&rgb, width, height)
            }
            _ => {
                let rgba = image.to_rgba8();
                let rgb = flatten_rgba8_onto_white(&rgba);
                encoder.encode_rgb(&rgb, width, height)
            }
        }
    } else {
        match image {
            DynamicImage::ImageLuma8(gray) => encoder.encode_gray(gray.as_raw(), width, height),
            DynamicImage::ImageLuma16(_) => {
                encoder.encode_gray(&image.to_luma8().into_raw(), width, height)
            }
            _ => match image.as_rgb8() {
                Some(rgb) => encoder.encode_rgb(rgb.as_raw(), width, height),
                None => encoder.encode_rgb(&image.to_rgb8().into_raw(), width, height),
            },
        }
    };
    let bytes = encoded.map_err(|_| Failure::Failed)?;
    Ok((bytes, flattened.then_some(Warning::FlattenedOntoWhite)))
}

#[inline]
fn blend_u8_over_white(channel: u8, alpha: u8) -> u8 {
    let c = u16::from(channel);
    let a = u16::from(alpha);
    ((c * a + 255 * (255 - a) + 127) / 255) as u8
}

#[inline]
fn blend_u16_over_white(channel: u16, alpha: u16) -> u8 {
    let c = f32::from(channel) / 65535.0;
    let a = f32::from(alpha) / 65535.0;
    ((c * a + (1.0 - a)) * 255.0).round().clamp(0.0, 255.0) as u8
}

#[inline]
fn blend_f32_over_white(channel: f32, alpha: f32) -> u8 {
    let c = channel.clamp(0.0, 1.0);
    let a = alpha.clamp(0.0, 1.0);
    ((c * a + (1.0 - a)) * 255.0).round().clamp(0.0, 255.0) as u8
}

fn flatten_rgba8_onto_white(buffer: &image::RgbaImage) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((buffer.width() as usize) * (buffer.height() as usize) * 3);
    for &[r, g, b, a] in buffer.pixels().map(|pixel| &pixel.0) {
        rgb.push(blend_u8_over_white(r, a));
        rgb.push(blend_u8_over_white(g, a));
        rgb.push(blend_u8_over_white(b, a));
    }
    rgb
}

fn flatten_luma_a8_onto_white(buffer: &image::GrayAlphaImage) -> Vec<u8> {
    let mut gray = Vec::with_capacity((buffer.width() as usize) * (buffer.height() as usize));
    for &[l, a] in buffer.pixels().map(|pixel| &pixel.0) {
        gray.push(blend_u8_over_white(l, a));
    }
    gray
}

fn flatten_rgba16_onto_white(buffer: &image::ImageBuffer<image::Rgba<u16>, Vec<u16>>) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((buffer.width() as usize) * (buffer.height() as usize) * 3);
    for &[r, g, b, a] in buffer.pixels().map(|pixel| &pixel.0) {
        rgb.push(blend_u16_over_white(r, a));
        rgb.push(blend_u16_over_white(g, a));
        rgb.push(blend_u16_over_white(b, a));
    }
    rgb
}

fn flatten_luma_a16_onto_white(
    buffer: &image::ImageBuffer<image::LumaA<u16>, Vec<u16>>,
) -> Vec<u8> {
    let mut gray = Vec::with_capacity((buffer.width() as usize) * (buffer.height() as usize));
    for &[l, a] in buffer.pixels().map(|pixel| &pixel.0) {
        gray.push(blend_u16_over_white(l, a));
    }
    gray
}

fn flatten_rgba32f_onto_white(buffer: &image::Rgba32FImage) -> Vec<u8> {
    let mut rgb = Vec::with_capacity((buffer.width() as usize) * (buffer.height() as usize) * 3);
    for &[r, g, b, a] in buffer.pixels().map(|pixel| &pixel.0) {
        rgb.push(blend_f32_over_white(r, a));
        rgb.push(blend_f32_over_white(g, a));
        rgb.push(blend_f32_over_white(b, a));
    }
    rgb
}

/// Rewrap an encoded bitstream in WebP's extended container so it can carry an ICCP
/// chunk. The simple container libwebp writes has nowhere to put a profile at all.
fn attach_webp_profile(encoded: &[u8], profile: &[u8]) -> Option<Vec<u8>> {
    let bitstream = WebPData {
        bytes: encoded.as_ptr(),
        size: encoded.len(),
    };
    let profile = WebPData {
        bytes: profile.as_ptr(),
        size: profile.len(),
    };
    // SAFETY: both slices outlive the calls, which are told to copy what they read.
    // The mux and the assembled data are released on every path out.
    unsafe {
        let mux = WebPMuxNew();
        if mux.is_null() {
            return None;
        }
        let mut assembled = WebPData::default();
        let assembled_ok = WebPMuxSetImage(mux, &bitstream, 1) == WebPMuxError::WEBP_MUX_OK
            && WebPMuxSetChunk(mux, c"ICCP".as_ptr(), &profile, 1) == WebPMuxError::WEBP_MUX_OK
            && WebPMuxAssemble(mux, &mut assembled) == WebPMuxError::WEBP_MUX_OK;
        WebPMuxDelete(mux);
        let output = if assembled_ok && !assembled.bytes.is_null() {
            Some(std::slice::from_raw_parts(assembled.bytes, assembled.size).to_vec())
        } else {
            None
        };
        WebPDataClear(&mut assembled);
        output
    }
}

/// A lossy WebP carries alpha in its own ALPH chunk. At alpha quality 100 that plane
/// is compressed losslessly, so a cut-out keeps every edge value while its colour
/// pays the requested quality like any photograph.
fn encode_webp(image: &DynamicImage, quality: Quality) -> Option<Vec<u8>> {
    let lossless = quality.0.is_none();
    let mut config = std::mem::MaybeUninit::<WebPConfig>::uninit();
    // SAFETY: `config` points to writable storage for exactly one WebPConfig and the
    // ABI constant comes from the same statically linked libwebp crate.
    if unsafe {
        WebPConfigInitInternal(
            config.as_mut_ptr(),
            WebPPreset::WEBP_PRESET_DEFAULT,
            quality.0.unwrap_or(75.),
            WEBP_ENCODER_ABI_VERSION as i32,
        )
    } == 0
    {
        return None;
    }
    // SAFETY: the initializer above succeeded.
    let mut config = unsafe { config.assume_init() };
    config.lossless = i32::from(lossless);
    config.alpha_compression = i32::from(!lossless);
    config.alpha_quality = 100;
    config.quality = quality.0.unwrap_or(75.);
    // libwebp's default effort. Method 1 cut a real 3.0GB folder from 69.5s to 29.6s,
    // but at the same SSIMULACRA2 score it needed 13% more bytes than method 4 on
    // photos, and a smaller file is what Press is for. Method 3 measured the same
    // size and speed as 4; method 2 was in between.
    config.method = 4;
    if unsafe { WebPValidateConfig(&config) } == 0 {
        return None;
    }

    if let Some(pixels) = image.as_rgba8() {
        encode_webp_pixels(
            pixels.as_raw(),
            pixels.width(),
            pixels.height(),
            true,
            &config,
        )
    } else if let Some(pixels) = image.as_rgb8() {
        encode_webp_pixels(
            pixels.as_raw(),
            pixels.width(),
            pixels.height(),
            false,
            &config,
        )
    } else if image.color().has_alpha() {
        let pixels = image.to_rgba8();
        encode_webp_pixels(
            pixels.as_raw(),
            pixels.width(),
            pixels.height(),
            true,
            &config,
        )
    } else {
        let pixels = image.to_rgb8();
        encode_webp_pixels(
            pixels.as_raw(),
            pixels.width(),
            pixels.height(),
            false,
            &config,
        )
    }
}

fn encode_webp_pixels(
    pixels: &[u8],
    width: u32,
    height: u32,
    alpha: bool,
    config: &WebPConfig,
) -> Option<Vec<u8>> {
    let channels = if alpha { 4 } else { 3 };
    let stride = i32::try_from(width.checked_mul(channels)?).ok()?;
    let width = i32::try_from(width).ok()?;
    let height = i32::try_from(height).ok()?;
    let expected = usize::try_from(width)
        .ok()?
        .checked_mul(usize::try_from(height).ok()?)?
        .checked_mul(channels as usize)?;
    if pixels.len() != expected {
        return None;
    }
    let mut picture = std::mem::MaybeUninit::<WebPPicture>::uninit();
    // SAFETY: all pointers remain valid through the synchronous encode. Both libwebp
    // allocations are released before returning, including every failure path.
    unsafe {
        if WebPPictureInitInternal(picture.as_mut_ptr(), WEBP_ENCODER_ABI_VERSION as i32) == 0 {
            return None;
        }
        let mut picture = picture.assume_init();
        picture.use_argb = 1;
        picture.width = width;
        picture.height = height;
        let imported = if alpha {
            WebPPictureImportRGBA(&mut picture, pixels.as_ptr(), stride)
        } else {
            WebPPictureImportRGB(&mut picture, pixels.as_ptr(), stride)
        };
        if imported == 0 {
            WebPPictureFree(&mut picture);
            return None;
        }

        let mut writer = std::mem::MaybeUninit::<WebPMemoryWriter>::uninit();
        WebPMemoryWriterInit(writer.as_mut_ptr());
        let mut writer = writer.assume_init();
        picture.writer = Some(WebPMemoryWrite);
        picture.custom_ptr = (&mut writer as *mut WebPMemoryWriter).cast();
        let encoded = if WebPEncode(config, &mut picture) != 0 && !writer.mem.is_null() {
            Some(std::slice::from_raw_parts(writer.mem, writer.size).to_vec())
        } else {
            None
        };
        WebPMemoryWriterClear(&mut writer);
        WebPPictureFree(&mut picture);
        encoded
    }
}

/// AVIF keeps alpha in a separate plane, so transparency needs no special case here.
/// libaom and rav1e calibrate their 1-100 scales differently; 75% matches the former
/// rav1e output size and measured PSNR on the real corpus.
fn encode_avif(
    image: &DynamicImage,
    quality: Quality,
    profile: Option<&[u8]>,
    speed: u8,
) -> Option<Vec<u8>> {
    let has_alpha = has_transparency(image);
    let quality = aom_quality(quality);
    let cores = std::thread::available_parallelism().map_or(4, |count| count.get());
    let threads = (cores / workers(Format::Avif)).clamp(1, 8);

    if has_alpha {
        // The common photograph with transparency is already RGBA8: handing its
        // buffer straight to the bridge saves a full-frame copy per file. Other
        // depths still convert, as they always did.
        if let Some(rgba) = image.as_rgba8() {
            crate::avif::encode(
                rgba.as_raw(),
                rgba.width(),
                rgba.height(),
                true,
                quality,
                speed,
                threads,
                profile,
            )
        } else {
            let rgba = image.to_rgba8();
            crate::avif::encode(
                rgba.as_raw(),
                rgba.width(),
                rgba.height(),
                true,
                quality,
                speed,
                threads,
                profile,
            )
        }
    } else if let Some(rgb) = image.as_rgb8() {
        crate::avif::encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            false,
            quality,
            speed,
            threads,
            profile,
        )
    } else {
        let rgb = image.to_rgb8();
        crate::avif::encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            false,
            quality,
            speed,
            threads,
            profile,
        )
    }
}

fn encode_jpeg_xl(
    image: &DynamicImage,
    quality: Quality,
    profile: Option<&[u8]>,
) -> Option<Vec<u8>> {
    let has_alpha = has_transparency(image);
    if is_high_depth(image) {
        let pixels = if has_alpha {
            image.to_rgba16().into_raw()
        } else {
            image.to_rgb16().into_raw()
        };
        return crate::jxl::encode_16bit(
            &pixels,
            image.width(),
            image.height(),
            has_alpha,
            quality.0,
            profile,
        );
    }
    // Like AVIF: the decoded frame is usually already 8-bit packed, so borrow it
    // instead of copying every pixel before the encoder reads it.
    if has_alpha {
        if let Some(rgba) = image.as_rgba8() {
            return crate::jxl::encode(
                rgba.as_raw(),
                rgba.width(),
                rgba.height(),
                true,
                quality.0,
                profile,
            );
        }
        let pixels = image.to_rgba8().into_raw();
        crate::jxl::encode(
            &pixels,
            image.width(),
            image.height(),
            true,
            quality.0,
            profile,
        )
    } else if let Some(rgb) = image.as_rgb8() {
        crate::jxl::encode(
            rgb.as_raw(),
            rgb.width(),
            rgb.height(),
            false,
            quality.0,
            profile,
        )
    } else {
        let pixels = image.to_rgb8().into_raw();
        crate::jxl::encode(
            &pixels,
            image.width(),
            image.height(),
            false,
            quality.0,
            profile,
        )
    }
}

/// True when the source carries more than eight bits per channel. Only JPEG XL can
/// keep them here: libwebp is an eight-bit encoder and the AVIF bridge writes
/// eight-bit planes.
fn is_high_depth(image: &DynamicImage) -> bool {
    let colour = image.color();
    colour.bits_per_pixel() / u16::from(colour.channel_count()) > 8
}

/// Press quality to libavif quality. Up to 80 the slope matches what rav1e used to
/// produce, so existing recipes keep their sizes. Above it the dial has to reach
/// libavif's top: the old flat cap at 75 left q98 near SSIMULACRA2 79 while avifenc
/// reaches about 92 on the same photos, so nothing Press wrote was visually
/// lossless. 90 now asks for 80, 95 for 90, 100 for 100.
fn aom_quality(quality: Quality) -> u8 {
    let quality = quality.0.unwrap_or(90.).clamp(1., 100.);
    let mapped = if quality <= 80. {
        quality * 0.75
    } else {
        60. + (quality - 80.) * 2.
    };
    (mapped.round() as u8).clamp(1, 100)
}

/// True when any pixel is not fully opaque. A PNG with an alpha channel that is
/// entirely 255 is just an RGB image paying for a fourth channel, and should still
/// get the lossy path.
fn has_transparency(image: &DynamicImage) -> bool {
    match image {
        DynamicImage::ImageRgba8(buffer) => buffer.pixels().any(|pixel| pixel.0[3] != 255),
        DynamicImage::ImageLumaA8(buffer) => buffer.pixels().any(|pixel| pixel.0[1] != 255),
        DynamicImage::ImageRgba16(buffer) => buffer.pixels().any(|pixel| pixel.0[3] != u16::MAX),
        DynamicImage::ImageLumaA16(buffer) => buffer.pixels().any(|pixel| pixel.0[1] != u16::MAX),
        // A float TIFF is rare and its alpha is still alpha. Answering "no" here would
        // send a cut-out down the opaque path and flatten it.
        DynamicImage::ImageRgba32F(buffer) => buffer.pixels().any(|pixel| pixel.0[3] != 1.0),
        _ => false,
    }
}

/// How many files to convert at once.
///
/// Each file in flight holds a fully decoded image, so this bounds memory as much as
/// it bounds speed, and the two encoders want opposite things. libwebp runs on the
/// calling thread and left one core 46% busy on a sixteen-core machine, so WebP wants
/// a file per core. libaom gets half the available threads per image, so two files
/// keep the machine busy without doubling peak decoded-image memory again.
pub fn workers(format: Format) -> usize {
    let cores = std::thread::available_parallelism().map_or(4, |count| count.get());
    match format {
        // libjpeg-turbo and the PNG deflater run on the calling thread too.
        Format::WebP | Format::Jpeg | Format::Png => cores.clamp(2, 8),
        Format::Avif => 2,
        // A kept-format folder is mostly JPEG and PNG, which want a file per core,
        // with the odd AVIF or JPEG XL whose encoder already uses them all. Four
        // keeps the first fast without letting the second double peak memory.
        Format::Same => 4,
        // jixel uses the machine's cores inside one encode. A second decoded image
        // would add memory and contention without adding useful parallelism.
        Format::JpegXl => 1,
    }
}

/// Convert every path, `workers(format)` at a time, calling `report` with each result
/// as it lands. `report` is called from a worker thread, one at a time.
///
/// `planned` is `plan_outputs`' answer for these sources, one entry each. The caller
/// plans, so it can also read the planned names — to report them without writing, or
/// to leave a file out of `sources` once it has decided the output is already current
/// — while the collision planning still sees the whole list.
///
/// The window's conversion has its own copy of this loop built out of executor tasks,
/// because it has to hand each result back to the UI thread. This one is for callers
/// that only need the work done.
#[allow(clippy::too_many_arguments)]
pub fn convert_each(
    root: &Path,
    sources: &[PathBuf],
    planned: &[Result<PathBuf, Failure>],
    destination: &Destination,
    format: Format,
    quality: Quality,
    max_edge: MaxEdge,
    report: impl Fn(&Path, Result<Converted, Failure>) + Sync,
) {
    let out_dir = destination.out_dir;
    let stamp = &crate::manifest::Stamp::new(format, quality, max_edge);
    // A shared cursor rather than a slice per thread: files in one folder differ in
    // size by a hundred times, so a fixed split leaves most threads finished early.
    let next = &AtomicUsize::new(0);
    let report = &report;
    let reporting = &parking_lot::Mutex::new(());
    std::thread::scope(|scope| {
        for _ in 0..workers(format).min(sources.len().max(1)) {
            scope.spawn(move || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let (Some(source), Some(written)) = (sources.get(index), planned.get(index))
                    else {
                        return;
                    };
                    let backup = destination.backup(root, source);
                    let recording = Recording::for_source(root, out_dir, stamp, backup.as_ref());
                    let converted = match written {
                        Ok(written) => convert_to(
                            out_dir,
                            source,
                            written,
                            Some(&recording),
                            format,
                            quality,
                            max_edge,
                        ),
                        Err(failure) => Err(failure.clone()),
                    };
                    let _ordered = reporting.lock();
                    report(source, converted);
                }
            });
        }
    });
}

/// Where one run writes.
///
/// The output root is the boundary `Context` proved. `backups` is set only in
/// replace mode, where the converted file lands beside its source and the original
/// has to be somewhere safe before that happens. The manifest is what earlier runs
/// left behind, and is the only way this run can tell its own old output from a
/// file it is about to destroy.
pub struct Destination<'a> {
    pub out_dir: &'a Path,
    pub backups: Option<&'a Path>,
    pub manifest: &'a crate::manifest::Manifest,
}

impl Destination<'_> {
    /// Where this source's original is kept, and whether this run is the one that
    /// has to put it there. `None` outside replace mode, where no original moves.
    ///
    /// A source that is itself an earlier run's output inherits that run's backup:
    /// the file worth keeping is at the start of the chain, and backing up a
    /// derived file as well would leave a second copy nobody wants and a restore
    /// that puts back an intermediate.
    pub fn backup(&self, root: &Path, source: &Path) -> Option<Backup> {
        let backups = self.backups?;
        let relative = source.strip_prefix(root).unwrap_or(source);
        if let Some(record) = self.manifest.chain(relative, source)
            && let Some(inherited) = record.backup.as_ref()
        {
            return Some(Backup {
                path: backups.join(inherited),
                moved: false,
            });
        }
        Some(Backup {
            path: backups.join(relative),
            moved: true,
        })
    }
}

/// Where one original is kept. `moved` is false when an earlier run already put
/// it there and this run only has to name it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Backup {
    pub path: PathBuf,
    pub moved: bool,
}

/// What stood at a planned destination when a person reviewed the plan.
///
/// A plan carries this and nothing else about the folder it will write into, so
/// the writer can ask whether the destination is still the one that was
/// consented to rather than infer permission from a recipe or a timestamp.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewedDestination {
    /// The name was free. What was reviewed was creating a file here, not
    /// replacing one that has arrived since.
    Absent,
    /// This plan's own source had already written exactly these bytes here, and
    /// the folder's manifest still credited them to the source bytes the plan
    /// hashed. Replacing them is the rerun that was reviewed, under whatever
    /// settings were chosen for it.
    Own { sha256: String, bytes: u64 },
    /// Something else stood here: a file no manifest credits to this source, a
    /// folder, or a link. A plan never carries consent to replace it.
    Foreign,
}

/// Who may own a destination that already exists when the run reaches it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ownership<'a> {
    /// Ordinary conversion. An unrecorded file at the destination is still
    /// overwritten when it is older than its source, which is the rule headless
    /// runs had before manifests existed and consumers still rely on.
    Legacy,
    /// Incremental exports may refresh a previous Press output, but an old
    /// timestamp alone never grants permission to overwrite an existing file.
    Recorded,
    /// A saved plan pinned this destination when it was reviewed, and this is
    /// what it pinned. Anything else standing here now belongs to somebody
    /// else, whatever its timestamp or recipe claims.
    Planned(&'a ReviewedDestination),
}

/// What one file adds to the folder's record before its output takes the name.
pub struct Recording<'a> {
    pub root: &'a Path,
    pub out_dir: &'a Path,
    pub stamp: &'a crate::manifest::Stamp,
    pub backup: Option<&'a Backup>,
    /// Checked at the writer boundary, not only in a caller's preflight: the
    /// destination can change between the two.
    pub ownership: Ownership<'a>,
}

impl<'a> Recording<'a> {
    /// The record one file's write owes the folder, with its backup claim.
    /// Both loops build it the same way: the record goes down before anything
    /// moves, so a run killed mid-file leaves a record for every original it
    /// moved and moved none it has no record for.
    pub fn for_source(
        root: &'a Path,
        out_dir: &'a Path,
        stamp: &'a crate::manifest::Stamp,
        backup: Option<&'a Backup>,
    ) -> Self {
        Self {
            root,
            out_dir,
            stamp,
            backup,
            ownership: Ownership::Legacy,
        }
    }

    /// The same record, for a destination a reviewed plan already claimed, with
    /// the state that review pinned there.
    pub fn for_planned(
        root: &'a Path,
        out_dir: &'a Path,
        stamp: &'a crate::manifest::Stamp,
        reviewed: &'a ReviewedDestination,
    ) -> Self {
        Self {
            root,
            out_dir,
            stamp,
            backup: None,
            ownership: Ownership::Planned(reviewed),
        }
    }
}

/// One spelling of a path for comparison. Case-insensitive, because `Shot.png` and
/// `shot.png` are two files on Linux and one on macOS, and by component rather than
/// by string, because Windows joins with a backslash while an audited path may
/// carry `/`, and the two spellings are one file.
pub(crate) fn path_key(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy().to_lowercase())
        .collect::<Vec<_>>()
        .join("/")
}

/// Whether two spellings name one file on this filesystem. Keys are lowercased,
/// so a key match alone cannot tell `Photo.webp` from its case twin on Linux.
/// Unix asks the filesystem (device and inode). Elsewhere std has no stable
/// file identity, and NTFS is case-insensitive by default, so a key match is
/// taken as the same file.
#[cfg(unix)]
fn same_file(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Ok(left), Ok(right)) = (std::fs::metadata(left), std::fs::metadata(right)) else {
        return false;
    };
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_file(left: &Path, right: &Path) -> bool {
    path_key(left) == path_key(right)
}

/// Where a converted file goes: the same layout as the source, rooted at `out_dir`,
/// with the selected extension. Keeping the tree means a folder of albums stays a
/// folder of albums.
pub fn output_path(root: &Path, source: &Path, out_dir: &Path, format: Format) -> PathBuf {
    let relative = source.strip_prefix(root).unwrap_or(source);
    let target = out_dir.join(relative);
    match format.extension() {
        Some(extension) => target.with_extension(extension),
        None => target,
    }
}

/// A chosen stem under `out_dir`, with the extension `output_path` would give.
/// The stem must hold no dot, or the collision fallback's `with_extension`
/// would cut it short; `job::output_names` only makes such stems.
fn named_output_path(out_dir: &Path, stem: &str, source: &Path, format: Format) -> PathBuf {
    let named = out_dir.join(stem);
    match format.extension() {
        Some(extension) => named.with_extension(extension),
        None => named.with_extension(source.extension().unwrap_or_default()),
    }
}

/// A collision-free path for one AI result beside the normal converted files.
pub fn ai_output_path(
    root: &Path,
    out_dir: &Path,
    source: &Path,
    suffix: &str,
    extension: &str,
) -> Result<PathBuf, String> {
    let relative = source
        .strip_prefix(root)
        .map_err(|_| "the source image is outside the audited folder".to_string())?;
    let relative_parent = relative.parent().unwrap_or(Path::new(""));
    if relative_parent
        .components()
        .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err("the source image has an unsafe relative path".into());
    }
    let parent = out_dir.join(relative_parent);
    let stem = relative
        .file_stem()
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| OsStr::new("image"));
    for attempt in 1..=10_000 {
        let mut name = OsString::from(stem);
        name.push(suffix);
        if attempt > 1 {
            name.push(format!("-{attempt}"));
        }
        let candidate = parent.join(name).with_extension(extension);
        match candidate.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(candidate),
            Ok(_) => {}
            Err(error) => return Err(format!("could not inspect the AI output path: {error}")),
        }
    }
    Err("too many AI outputs already use this name".into())
}

/// One output path per source, no two of them the same.
///
/// `output_path` replaces the source extension, so `shot.jpg` and `shot.png` in one
/// folder both ask for `optimized/shot.webp`. Whichever finished second replaced the
/// other, and the run still reported two files converted and a saving that counted
/// bytes no longer on disk. A second claim on a name keeps its source extension:
/// `optimized/shot-jpg.webp`, then `-2`, `-3` if even that is taken. Claims are
/// assigned in source-path order, independent of the current table sort.
///
/// A destination that already holds audited images is refused per file rather than
/// renamed around: `a.png` landing on the original `a.webp` destroys it and the run
/// would report the loss as a saving. Such a source claims no name and does not stop
/// its siblings.
///
/// `audited` is every image in the folder, not just the ones being converted. Ticking
/// one file and writing into a subfolder full of untouched originals is the same
/// destruction, and the run that does it never had those files in `sources`.
///
/// An output an earlier run wrote from a different source is refused for the same
/// reason, read out of the manifest: the folder is the only record either run has
/// of the other, and `shot.jpg` landing on the `shot.webp` made from `shot.png`
/// destroys a file this run never looked at.
///
/// Replace mode is the one case where an output may claim an audited original: its
/// own source. The original is in the backup before the rename happens.
#[cfg(test)]
pub fn plan_outputs(
    root: &Path,
    sources: &[PathBuf],
    audited: &[PathBuf],
    destination: &Destination,
    format: Format,
) -> Vec<Result<PathBuf, Failure>> {
    plan_outputs_named(root, sources, audited, destination, format, &[])
}

/// `plan_outputs` with chosen names: `names[i]`, when present, is the stem
/// `sources[i]` asks for directly under `out_dir` instead of its mirrored path.
/// Product-set jobs name outputs by product and role this way, and list one
/// source twice to give it two names. Every collision and ownership rule above
/// still applies to the chosen name.
pub fn plan_outputs_named(
    root: &Path,
    sources: &[PathBuf],
    audited: &[PathBuf],
    destination: &Destination,
    format: Format,
    names: &[Option<String>],
) -> Vec<Result<PathBuf, Failure>> {
    let out_dir = destination.out_dir;
    let replace = destination.backups.is_some();
    let mut taken: HashSet<String> = HashSet::new();
    let key = path_key;
    // Every audited path under each key, not just whether the key is taken. A
    // key match alone cannot tell a source from its case twin on a case-sensitive
    // disk, so `own_name` below has to look at the actual paths sharing a key.
    let mut originals: std::collections::HashMap<String, Vec<&Path>> =
        std::collections::HashMap::new();
    for path in audited {
        originals.entry(key(path)).or_default().push(path.as_path());
    }
    // One pass over the manifest instead of one reverse scan per candidate. The
    // old code answered the same question per source with a linear search plus
    // a stat; on a large folder that is O(N*M) path keys. Newest record wins,
    // and only while its file is still on disk — the reverse walk below keeps
    // the first existing entry per name, which is exactly what the per-candidate
    // scan used to find.
    let mut owned: std::collections::HashMap<String, (String, bool)> =
        std::collections::HashMap::new();
    for record in destination.manifest.outputs.iter().rev() {
        let output_key = key(&record.output);
        if owned.contains_key(&output_key) {
            continue;
        }
        if out_dir.join(&record.output).symlink_metadata().is_ok() {
            owned.insert(output_key, (key(&record.source), record.backup.is_some()));
        }
    }
    // A name an earlier run wrote from somebody else. The current source may take
    // back its own name — that is a rerun, and replacing its own output is the
    // point — and so may a source that is itself that run's output, which is one
    // more link in a replace chain.
    let claimed = |candidate: &Path, mine: &str| -> bool {
        let Ok(relative) = candidate.strip_prefix(out_dir) else {
            return false;
        };
        let output_key = key(relative);
        let Some((source_key, has_backup)) = owned.get(&output_key) else {
            return false;
        };
        source_key != mine && !(output_key == *mine && *has_backup)
    };

    let mut planned = vec![Err(Failure::OverwritesSource); sources.len()];
    // Source keys computed once: the old ordering compared fresh path keys per
    // pair, which is O(N log N) allocations for the sort alone.
    let full_keys: Vec<String> = sources.iter().map(|source| key(source)).collect();
    let mine_keys: Vec<String> = sources
        .iter()
        .map(|source| key(source.strip_prefix(root).unwrap_or(source)))
        .collect();
    let mut order: Vec<usize> = (0..sources.len()).collect();
    order.sort_by(|left, right| {
        full_keys[*left]
            .cmp(&full_keys[*right])
            .then_with(|| sources[*left].cmp(&sources[*right]))
    });

    for index in order {
        let source = &sources[index];
        let mine = mine_keys[index].as_str();
        let plain = match names.get(index).and_then(Option::as_deref) {
            Some(stem) => named_output_path(out_dir, stem, source, format),
            None => output_path(root, source, out_dir, format),
        };
        // In replace mode a WebP converted to WebP writes its own name back. That
        // is not destruction: the original moves into the backup first. But a
        // case twin on a case-sensitive disk shares the key without being the
        // source, so its own name only holds if every audited path under that
        // key is the source itself.
        let own_name = replace
            && key(&plain) == key(source)
            && originals
                .get(&key(&plain))
                .is_none_or(|paths| paths.iter().all(|path| *path == source.as_path()));
        if originals.contains_key(&key(&plain)) && !own_name {
            continue;
        }
        // A name somebody else's run owns is renamed around like any other taken
        // name. Failing the file instead would stop a folder converting for a
        // reason the person cannot see or clear.
        if !claimed(&plain, mine) && taken.insert(key(&plain)) {
            planned[index] = Ok(plain);
            continue;
        }
        let extension = source
            .extension()
            .map(|extension| extension.to_string_lossy().to_lowercase())
            .unwrap_or_else(|| "file".to_string());
        let stem = plain.file_stem().unwrap_or_default().to_string_lossy();
        let parent = plain.parent().unwrap_or(out_dir);
        for attempt in 1.. {
            let suffix = if attempt == 1 {
                String::new()
            } else {
                format!("-{attempt}")
            };
            let candidate = parent
                .join(format!("{stem}-{extension}{suffix}"))
                .with_extension(plain.extension().unwrap_or_default());
            if originals.contains_key(&key(&candidate)) || claimed(&candidate, mine) {
                continue;
            }
            if taken.insert(key(&candidate)) {
                planned[index] = Ok(candidate);
                break;
            }
        }
    }
    planned
}

/// Safely install already-encoded bytes inside `output_root`.
///
/// The boundary is the destination, not the audited folder. A chosen output folder is
/// routinely somewhere else entirely — a staging directory, a share, a build tree —
/// and measuring the target against the source root failed every one of those writes
/// with nothing to tell the user.
///
/// AI tools and the normal encoder share this boundary: no symlinked ancestor, no
/// half-written final file, and no path outside the output folder.
pub fn write_output(output_root: &Path, written: &Path, encoded: &[u8]) -> Result<(), Failure> {
    write_inner(output_root, written, encoded, None)
}

/// The same write, with the two durable steps a conversion owes its folder in
/// between: the record goes down, then the original moves out of its own name,
/// and only then does the finished file take that name.
///
/// The order is what makes a killed run recoverable. A record without a moved
/// original describes a file that was never installed, and `restore` reads it as
/// nothing to do; a moved original without a record is an original nobody can
/// find. Only the first of those can happen here.
pub fn write_recorded(
    output_root: &Path,
    source: &Path,
    written: &Path,
    encoded: &[u8],
    recording: &Recording,
    source_identity: &crate::manifest::SourceIdentity,
) -> Result<(), Failure> {
    write_inner(
        output_root,
        written,
        encoded,
        Some((source, recording, source_identity)),
    )
}

fn write_inner(
    output_root: &Path,
    written: &Path,
    encoded: &[u8],
    recorded: Option<(&Path, &Recording, &crate::manifest::SourceIdentity)>,
) -> Result<(), Failure> {
    write_inner_with_hook(output_root, written, encoded, recorded, || {})
}

fn write_inner_with_hook(
    output_root: &Path,
    written: &Path,
    encoded: &[u8],
    recorded: Option<(&Path, &Recording, &crate::manifest::SourceIdentity)>,
    before_final_validation: impl FnOnce(),
) -> Result<(), Failure> {
    let relative = written
        .strip_prefix(output_root)
        .map_err(|_| Failure::OutsideOutput)?;
    let relative_parent = relative.parent().ok_or(Failure::OutsideOutput)?;
    for component in relative_parent.components() {
        if !matches!(component, std::path::Component::Normal(_)) {
            return Err(Failure::OutsideOutput);
        }
    }
    let final_parent = written.parent().ok_or(Failure::OutsideOutput)?;
    // Walk every ancestor from the filesystem root, not just from the output
    // root down. A symlink swapped into an existing parent above the
    // destination would otherwise redirect the whole write elsewhere, and the
    // old walk from the output root never looked that high.
    ensure_absolute_parents(final_parent)?;
    let (same_name, expected_output) = match recorded {
        Some((source, recording, source_identity)) => {
            output_guard(written, source, source_identity, recording)?
        }
        None => (false, None),
    };
    before_final_validation();
    // Revalidate immediately before staging so the swap above is the one that
    // fails, not a later rename. The hook is a deterministic test seam, not a
    // public extension point.
    ensure_absolute_parents(final_parent)?;
    // Write beside the target and rename onto it. A crash or a full disk part-way
    // through the write would otherwise leave a short image that looks finished.
    //
    // The staging name carries this process id. Without it a killed run's leftover
    // sat on the one name `create_new` would accept and failed that file on every
    // later run, for good.
    let mut partial = written.to_path_buf().into_os_string();
    partial.push(format!(".{}.part", std::process::id()));
    let partial = PathBuf::from(partial);
    use std::io::Write;
    let mut stage = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&partial)
    {
        Ok(file) => file,
        // Somebody else's file, so name it and leave it alone rather than delete it.
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(Failure::StalePartial(partial));
        }
        Err(_) => return Err(Failure::Failed),
    };
    let staged = stage.write_all(encoded).and_then(|()| stage.sync_all());
    if staged.is_err() {
        let _ = std::fs::remove_file(&partial);
        return Err(Failure::Failed);
    }

    let mut claim = None;
    if let Some((source, recording, source_identity)) = recorded {
        if !source_identity.matches_path(source) {
            let _ = std::fs::remove_file(&partial);
            return Err(Failure::SourceChanged);
        }
        if !same_name && !output_matches(written, expected_output.as_ref()) {
            let _ = std::fs::remove_file(&partial);
            return Err(Failure::OutputChanged);
        }
        let described = recording
            .stamp
            .record_with_identity(
                (recording.root, recording.out_dir),
                source,
                written,
                &partial,
                recording.backup.map(|backup| backup.path.as_path()),
                source_identity,
                encoded,
            )
            .ok_or(Failure::OutsideOutput);
        let appended = described.and_then(|record| {
            crate::manifest::append_record(recording.out_dir, &record)
                .map(|()| record)
                .map_err(Failure::RecordNotWritten)
        });
        match appended {
            Ok(record) => claim = Some(record),
            Err(failure) => {
                let _ = std::fs::remove_file(&partial);
                return Err(failure);
            }
        }
        if !same_name && !output_matches(written, expected_output.as_ref()) {
            let _ = std::fs::remove_file(&partial);
            return Err(withdraw(
                recording.out_dir,
                claim.as_ref(),
                Failure::OutputChanged,
            ));
        }
        // A source can change while the manifest append is being flushed. Refuse
        // before moving it into backup, so the record never claims a different
        // file than the one the decoder consumed.
        if !source_identity.matches_path(source) {
            let _ = std::fs::remove_file(&partial);
            return Err(withdraw(
                recording.out_dir,
                claim.as_ref(),
                Failure::SourceChanged,
            ));
        }
        if let Some(backup) = recording.backup.filter(|backup| backup.moved)
            && let Err(failure) = move_to_backup(
                source,
                &backup.path,
                &crate::manifest::backup_root(recording.out_dir),
            )
        {
            let _ = std::fs::remove_file(&partial);
            return Err(withdraw(recording.out_dir, claim.as_ref(), failure));
        }
        if !same_name && !output_matches(written, expected_output.as_ref()) {
            let _ = std::fs::remove_file(&partial);
            if let Some(backup) = recording.backup.filter(|backup| backup.moved)
                && std::fs::rename(&backup.path, source).is_err()
            {
                return Err(Failure::OriginalLeftInBackup(backup.path.clone()));
            }
            return Err(withdraw(
                recording.out_dir,
                claim.as_ref(),
                Failure::OutputChanged,
            ));
        }
    }

    if std::fs::rename(&partial, written).is_err() {
        let _ = std::fs::remove_file(&partial);
        if let Some((source, recording, _)) = recorded {
            // The original is out of its own name and nothing took that name, so
            // put it back. A folder left with a hole where an image was is worse
            // than a file this run could not convert.
            if let Some(backup) = recording.backup.filter(|backup| backup.moved)
                && std::fs::rename(&backup.path, source).is_err()
            {
                // The record stays: it is the only thing that now knows where
                // this original went.
                return Err(Failure::OriginalLeftInBackup(backup.path.clone()));
            }
            return Err(withdraw(
                recording.out_dir,
                claim.as_ref(),
                Failure::InstallFailed,
            ));
        }
        return Err(Failure::InstallFailed);
    }
    Ok(())
}

/// Capture ownership of an existing destination before the staged file is built.
/// A current or newer unrecorded destination is somebody else's file and is
/// never overwritten; the pre-manifest stale timestamp case remains compatible.
fn output_guard(
    written: &Path,
    source: &Path,
    source_identity: &crate::manifest::SourceIdentity,
    recording: &Recording,
) -> Result<(bool, Option<crate::manifest::FileIdentity>), Failure> {
    // A key match alone cannot tell `source` from its case twin on a
    // case-sensitive disk. Nothing standing at `written` is as good a sign as
    // `source` standing there itself; either way there is no other file to
    // destroy.
    let same_name = recording.backup.is_some()
        && path_key(source) == path_key(written)
        && (written.symlink_metadata().is_err() || same_file(source, written));
    if same_name {
        return Ok((true, None));
    }
    // Keep the old install failure for a directory occupying the target. It
    // cannot be renamed over, and allowing the final rename to report that
    // failure lets replace mode put its original back without touching the
    // directory.
    let reviewed = match recording.ownership {
        Ownership::Legacy | Ownership::Recorded => None,
        Ownership::Planned(reviewed) => Some(reviewed),
    };
    if let Ok(metadata) = written.symlink_metadata() {
        // A plan pinned one ordinary file here. A directory cannot be renamed
        // over and a symlink would install the bytes wherever it points, so
        // both are refused before anything is staged rather than left to the
        // rename.
        if reviewed.is_some() && (metadata.is_dir() || metadata.file_type().is_symlink()) {
            return Err(Failure::OutputChanged);
        }
        if metadata.is_dir() {
            return Ok((false, None));
        }
    }
    let Some(snapshot) = output_snapshot(written)? else {
        // Nothing stands here. An absence is nobody's file: a plan that pinned
        // one writes, and so does a plan whose own reviewed output has been
        // taken away since, which is the file the person asked for either way.
        return Ok((false, None));
    };
    let relative_source = source
        .strip_prefix(recording.root)
        .map_err(|_| Failure::OutsideOutput)?;
    let relative_output = written
        .strip_prefix(recording.out_dir)
        .map_err(|_| Failure::OutsideOutput)?;
    // Ponytail ceiling: this fallback reloads one manifest for one existing
    // destination; batch planning already loaded the manifest once.
    let manifest = crate::manifest::load(recording.out_dir);
    let record = manifest.latest(relative_source, relative_output);
    if recording.ownership == Ownership::Recorded
        && record.is_none_or(|record| record.output_hash.is_none())
    {
        return Err(Failure::OutputChanged);
    }
    if let Some(reviewed) = reviewed {
        return planned_guard(
            written,
            reviewed,
            record,
            snapshot,
            source_identity,
            recording,
        )
        .map(|snapshot| (false, Some(snapshot)));
    }
    let Some(record) = record else {
        // Planning proved this name was free or this run's own. An unrecorded
        // file arrived since, so the plan no longer describes the folder.
        if crate::manifest::path(recording.out_dir)
            .symlink_metadata()
            .is_ok()
        {
            return Err(Failure::OutputChanged);
        }
        // In replace mode the destination is the folder of originals itself. A
        // file there that no run recorded is somebody's original, never a stale
        // output, whatever its timestamp says.
        if recording.backup.is_some() {
            return Err(Failure::OutputChanged);
        }
        // Before manifests existed, headless runs used the source/output
        // timestamp rule. Preserve that compatibility for an output that is
        // already stale, while a current or newer unowned file remains closed.
        return if output_is_older_than_source(source, written) {
            Ok((false, Some(snapshot)))
        } else {
            Err(Failure::OutputChanged)
        };
    };
    if !record.installed(written) {
        return Err(Failure::OutputChanged);
    }
    Ok((false, Some(snapshot)))
}

/// What a saved plan may take back at a destination it already found occupied.
///
/// Two things and nothing else: the exact bytes the person reviewed as this
/// source's own output, whatever settings they have chosen since, and a file
/// this folder's manifest still credits to these very source bytes under this
/// very recipe, which is this plan's own installed result after an interruption.
///
/// A newer output written from another source after the plan was reviewed fails
/// both, even when it shares this recipe and this name and even when the source
/// it displaced has since been restored byte for byte. Somebody chose that file;
/// a plan reviewed against an absence never carried permission to replace it.
fn planned_guard(
    written: &Path,
    reviewed: &ReviewedDestination,
    record: Option<&crate::manifest::Record>,
    snapshot: crate::manifest::FileIdentity,
    source_identity: &crate::manifest::SourceIdentity,
    recording: &Recording,
) -> Result<crate::manifest::FileIdentity, Failure> {
    // The pin is one half of the evidence, and the plan is the half a stranger
    // can write. This folder's manifest still has to credit these bytes to these
    // source bytes, exactly as it did when the plan was reviewed. Without it the
    // file is an output tree copied without its manifest, or a crafted plan
    // naming a file it never produced.
    if let ReviewedDestination::Own { sha256, bytes } = reviewed
        && *sha256 == snapshot.hash
        && *bytes == snapshot.bytes
        && record.is_some_and(|record| {
            record.source_hash.as_deref() == Some(source_identity.hash.as_str())
                && record.source_bytes == source_identity.bytes
                && record.output_hash.as_deref() == Some(snapshot.hash.as_str())
                && record.output_bytes == snapshot.bytes
                && record.installed(written)
        })
    {
        return Ok(snapshot);
    }
    let mine = record.is_some_and(|record| {
        record.source_hash.as_deref() == Some(source_identity.hash.as_str())
            && record.source_bytes == source_identity.bytes
            && record.recipe.as_deref() == Some(recording.stamp.recipe())
            && record.output_hash.as_deref() == Some(snapshot.hash.as_str())
            && record.installed(written)
    });
    if mine {
        Ok(snapshot)
    } else {
        Err(Failure::OutputChanged)
    }
}

fn output_snapshot(path: &Path) -> Result<Option<crate::manifest::FileIdentity>, Failure> {
    match path.symlink_metadata() {
        Ok(_) => crate::manifest::file_identity(path)
            .map(Some)
            .ok_or(Failure::OutputChanged),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Failure::OutputChanged),
    }
}

fn output_matches(path: &Path, expected: Option<&crate::manifest::FileIdentity>) -> bool {
    output_snapshot(path).is_ok_and(|current| current.as_ref() == expected)
        || expected.is_none()
            && path
                .symlink_metadata()
                .is_ok_and(|metadata| metadata.is_dir())
}

fn output_is_older_than_source(source: &Path, output: &Path) -> bool {
    let source = std::fs::metadata(source)
        .ok()
        .and_then(|metadata| metadata.modified().ok());
    let output = std::fs::metadata(output)
        .ok()
        .and_then(|metadata| metadata.modified().ok());
    matches!((source, output), (Some(source), Some(output)) if output < source)
}

/// Take back the record for a file that failed after it was written.
///
/// The record goes down before the original moves, so a failure between the two
/// leaves a claim on a name this run never took. Left standing, an undo reads it
/// as a file to delete and an original to look for, and fails the real record
/// beside it as well. The withdrawal is another line rather than an edit, because
/// eight workers are appending to the same file.
fn withdraw(out_dir: &Path, claim: Option<&crate::manifest::Record>, failure: Failure) -> Failure {
    if let Some(claim) = claim {
        let _ = crate::manifest::append_record(out_dir, &claim.voided());
    }
    failure
}

/// Move one original into the backup mirror, keeping whatever is already there.
///
/// An earlier run's backup of the same name is the real original; this run's
/// "original" is that run's output. Overwriting it would lose the only copy, so
/// the file is named and left alone instead.
///
/// Every folder on the way is checked, not just the last one, for the reason the
/// output side checks them: one symlink standing in for a folder redirects the
/// whole mirror somewhere else.
fn move_to_backup(source: &Path, backup: &Path, backups: &Path) -> Result<(), Failure> {
    let relative = backup
        .strip_prefix(backups)
        .map_err(|_| Failure::OutsideOutput)?;
    let mut ancestor = backups.to_path_buf();
    ensure_directory(&ancestor, || std::fs::create_dir_all(&ancestor))?;
    for component in relative
        .parent()
        .ok_or(Failure::OutsideOutput)?
        .components()
    {
        let std::path::Component::Normal(component) = component else {
            return Err(Failure::OutsideOutput);
        };
        ancestor.push(component);
        ensure_directory(&ancestor, || std::fs::create_dir(&ancestor))?;
    }
    if backup.symlink_metadata().is_ok() {
        return Err(Failure::BackupOccupied(backup.to_path_buf()));
    }
    std::fs::rename(source, backup).map_err(|_| Failure::BackupFailed)
}

/// `path` must be a plain directory, creating it with `create` if it is missing.
fn ensure_directory(
    path: &Path,
    create: impl FnOnce() -> std::io::Result<()>,
) -> Result<(), Failure> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            Err(Failure::UnsafeOutputPath)
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => match create() {
            Ok(()) => Ok(()),
            // Another worker got there first; it still has to be a plain folder.
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let metadata = path.symlink_metadata().map_err(|_| Failure::Failed)?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(Failure::UnsafeOutputPath);
                }
                Ok(())
            }
            Err(_) => Err(Failure::Failed),
        },
        Err(_) => Err(Failure::Failed),
    }
}

/// Every directory from the filesystem root to `final_parent`, creating missing
/// normal components one at a time and refusing symlinks without following them.
///
/// Creating one level at a time matters: `create_dir_all` would build a missing
/// chain through whatever the parents currently point at, while this walk checks
/// each level before creating the next. On Windows a junction looks like a plain
/// directory to `symlink_metadata`, so every level also rejects reparse points.
fn ensure_absolute_parents(final_parent: &Path) -> Result<(), Failure> {
    use std::path::Component;
    let mut components = final_parent.components().peekable();
    let mut ancestor = PathBuf::new();
    if let Some(Component::Prefix(prefix)) = components.peek().cloned() {
        ancestor.push(prefix.as_os_str());
        components.next();
    }
    match components.next() {
        Some(Component::RootDir) => ancestor.push(std::path::MAIN_SEPARATOR_STR),
        _ => return Err(Failure::OutsideOutput),
    }
    check_plain_directory(&ancestor)?;
    for component in components {
        let Component::Normal(part) = component else {
            return Err(Failure::OutsideOutput);
        };
        ancestor.push(part);
        ensure_directory(&ancestor, || std::fs::create_dir(&ancestor))?;
        #[cfg(windows)]
        reject_windows_reparse(&ancestor)?;
    }
    Ok(())
}

fn check_plain_directory(path: &Path) -> Result<(), Failure> {
    let metadata = path.symlink_metadata().map_err(|_| Failure::Failed)?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(Failure::UnsafeOutputPath);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return Err(Failure::UnsafeOutputPath);
        }
    }
    Ok(())
}

#[cfg(windows)]
fn reject_windows_reparse(path: &Path) -> Result<(), Failure> {
    use std::os::windows::fs::MetadataExt;
    let attributes = path
        .symlink_metadata()
        .map(|metadata| metadata.file_attributes())
        .map_err(|_| Failure::Failed)?;
    if attributes & 0x400 != 0 {
        return Err(Failure::UnsafeOutputPath);
    }
    Ok(())
}

/// The most decoded bytes one image may hold: 1 GiB, or 128 megapixels of
/// eight-bit RGBA. Past this a single file stops being a conversion and starts
/// being a denial of service against the rest of the run.
///
/// The bound is per image, and the worker counts bound how many images fly at
/// once — eight WebP files at most, two AVIF, one JPEG XL — so the sum stays
/// inside a desktop machine: smaller machines have fewer cores and therefore
/// fewer workers. Codec working copies ride on top of the decoded frame
/// (AVIF and JPEG XL copy full buffers where WebP encodes in place), which is
/// why the cap sits an order of magnitude below physical RAM rather than at it.
pub const MAX_DECODE_BYTES: u64 = 1 << 30;

/// The native AVIF decoder accepts a pixel limit in addition to its byte limit.
/// At eight bytes per pixel this is the largest frame that fits the shared
/// decoded-memory budget, including sixteen-bit RGBA output.
pub const MAX_DECODE_PIXELS: u32 = (MAX_DECODE_BYTES / 8) as u32;

/// The compressed snapshot is retained beside decoded pixels until the write
/// boundary. Keep that second allocation bounded too, so a highly compressed
/// source cannot consume the entire process budget before its dimensions are
/// checked.
pub const MAX_SOURCE_BYTES: u64 = MAX_DECODE_BYTES / 4;

/// Header evidence for the budget: dimensions times eight bytes a pixel, the
/// costliest frame these dimensions could decode to (sixteen-bit RGBA).
/// Saturated, so a lying header refuses instead of overflowing. A hint, not a
/// promise — float samples cost sixteen — which is why the precise check runs
/// again after the decode.
pub fn decode_budget_estimate(width: u32, height: u32) -> u64 {
    u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(8)
}

/// Refuse an image that already spent the budget, by header hint or decoded
/// frame alike. One deterministic verdict for the writer, the comparison, and
/// the estimate sampler, so a giant projects no savings anywhere.
pub fn check_budget_bytes(bytes: u64) -> Result<(), Failure> {
    if bytes > MAX_DECODE_BYTES {
        return Err(Failure::TooLarge);
    }
    Ok(())
}

/// The precise form: what this decoded frame actually costs in memory.
pub fn check_image_budget(image: &DynamicImage) -> Result<(), Failure> {
    let color = image.color();
    check_budget_bytes(
        u64::from(image.width())
            .saturating_mul(u64::from(image.height()))
            .saturating_mul(u64::from(color.bytes_per_pixel())),
    )
}

/// The one verdict on whether a lossless request survives its source's sample
/// depth. "Lossless" is a promise of unchanged pixels: WebP cannot carry more
/// than eight bits per channel, and JPEG XL's 16-bit path cannot carry float
/// samples, so over those sources the label would survive and half the depth
/// would not. Lossy quality promises nothing and is left alone.
///
/// Every caller that encodes at a requested recipe answers through here — the
/// disk writer, the comparison preview, the estimate sampler, and Studio
/// preparation — so the same source and request gets the same refusal
/// everywhere instead of each path keeping its own copy of the rule.
pub fn check_lossless_depth(
    image: &DynamicImage,
    format: Format,
    quality: Quality,
) -> Result<(), Failure> {
    if quality != Quality::LOSSLESS {
        return Ok(());
    }
    if format == Format::WebP && is_high_depth(image) {
        return Err(Failure::LosslessNeedsEightBit);
    }
    if format == Format::JpegXl
        && matches!(
            image,
            DynamicImage::ImageRgb32F(_) | DynamicImage::ImageRgba32F(_)
        )
    {
        return Err(Failure::LosslessNeedsIntegerSamples);
    }
    Ok(())
}

/// Decode `source` from one bounded byte snapshot and bring it to the delivered
/// size: the pixels every encoder in this app must start from.
///
/// The result is `scan::DecodedSource`, unchanged — the image, the profile a wide
/// gamut file loses without, the identity of the bytes the decoder consumed, and
/// the container those same bytes were identified as. Preparation adds the one
/// resize and the memory budget; it does not add another representation of the
/// same four facts.
pub fn prepare(source: &Path, max_edge: MaxEdge) -> Result<crate::scan::DecodedSource, Failure> {
    prepare_inner(
        crate::scan::decode_for_conversion_with_identity(source, max_edge),
        max_edge,
    )
}

/// The same preparation, refused unless the bytes on disk are still the ones a
/// caller already recorded.
pub fn prepare_expected(
    source: &Path,
    max_edge: MaxEdge,
    expected: &crate::manifest::SourceIdentity,
) -> Result<crate::scan::DecodedSource, Failure> {
    prepare_inner(
        crate::scan::decode_for_conversion_checked(source, max_edge, expected),
        max_edge,
    )
}

fn prepare_inner(
    decoded: Result<crate::scan::DecodedSource, crate::scan::ConversionDecodeError>,
    max_edge: MaxEdge,
) -> Result<crate::scan::DecodedSource, Failure> {
    let mut prepared = decoded.map_err(decode_failure)?;
    // Exactly once. A second `apply` over already-scaled pixels is a second
    // resample, and the file it describes would not be the file the run writes.
    prepared.image = max_edge.apply(prepared.image);
    check_image_budget(&prepared.image)?;
    Ok(prepared)
}

/// The encoder a request means for a prepared source, resolved from the container
/// the decode identified. `Same` never re-probes the path here: that probe could
/// answer for one file while these pixels came from another.
pub fn resolve_prepared(
    prepared: &crate::scan::DecodedSource,
    source: &Path,
    format: Format,
) -> Result<Format, Failure> {
    format.resolve_content(source, prepared.format)
}

/// Encode prepared pixels at a frozen recipe, giving the resolved format beside the
/// bytes.
///
/// The writer, the comparison, the estimate and the dry run all answer through
/// here, so a `Same` request, a lossless request over a depth the format cannot
/// keep, and the speed the bytes were written at are one verdict everywhere
/// instead of four copies of the rule that drift apart.
pub fn encode_prepared(
    prepared: &crate::scan::DecodedSource,
    source: &Path,
    format: Format,
    quality: Quality,
    avif_speed: u8,
) -> Result<(Format, Vec<u8>, Option<Warning>), Failure> {
    let format = resolve_prepared(prepared, source, format)?;
    check_lossless_depth(&prepared.image, format, quality)?;
    let (encoded, warning) = encode_with_speed_and_warning(
        &prepared.image,
        format,
        quality,
        prepared.profile.as_deref(),
        avif_speed,
    )?;
    Ok((format, encoded, warning))
}

fn decode_failure(error: crate::scan::ConversionDecodeError) -> Failure {
    match error {
        crate::scan::ConversionDecodeError::Failed => Failure::Failed,
        crate::scan::ConversionDecodeError::TooLarge => Failure::TooLarge,
        crate::scan::ConversionDecodeError::UnsupportedAvifTransform => {
            Failure::UnsupportedAvifTransform
        }
        crate::scan::ConversionDecodeError::SourceChanged => Failure::SourceChanged,
        crate::scan::ConversionDecodeError::AnimatedGif => Failure::AnimatedGif,
        crate::scan::ConversionDecodeError::AnimatedPng => Failure::AnimatedPng,
        crate::scan::ConversionDecodeError::AnimatedWebP => Failure::AnimatedWebP,
        crate::scan::ConversionDecodeError::AnimatedJpegXl => Failure::AnimatedJpegXl,
    }
}

/// Read, encode, and write one file to the path `plan_outputs` chose for it.
///
/// `recording` is what the run owes the folder before the new file takes the name:
/// a line in the run record, and — in replace mode — the original moved into the
/// backup. The original is never deleted, an occupied backup name stops the file
/// rather than overwriting the older original sitting there, and a failed install
/// puts the original back.
pub fn convert_to(
    output_root: &Path,
    source: &Path,
    written: &Path,
    recording: Option<&Recording>,
    format: Format,
    quality: Quality,
    max_edge: MaxEdge,
) -> Result<Converted, Failure> {
    convert_to_inner(
        output_root,
        source,
        written,
        recording,
        format,
        quality,
        max_edge,
        None,
    )
}

/// Convert only when the source still matches a saved byte snapshot.
#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub fn convert_to_expected(
    output_root: &Path,
    source: &Path,
    written: &Path,
    recording: Option<&Recording>,
    format: Format,
    quality: Quality,
    max_edge: MaxEdge,
    expected: &crate::manifest::SourceIdentity,
) -> Result<Converted, Failure> {
    convert_to_inner(
        output_root,
        source,
        written,
        recording,
        format,
        quality,
        max_edge,
        Some(expected),
    )
}

#[allow(clippy::too_many_arguments)]
fn convert_to_inner(
    output_root: &Path,
    source: &Path,
    written: &Path,
    recording: Option<&Recording>,
    format: Format,
    quality: Quality,
    max_edge: MaxEdge,
    expected: Option<&crate::manifest::SourceIdentity>,
) -> Result<Converted, Failure> {
    let prepared = match expected {
        Some(expected) => prepare_expected(source, max_edge, expected),
        None => prepare(source, max_edge),
    }?;
    // The speed the record will claim is the speed the encoder is handed. A run
    // stamps once; a settings change while it writes cannot make the manifest
    // describe bytes nobody produced.
    let avif_speed =
        recording.map_or_else(crate::avif::speed, |recording| recording.stamp.avif_speed());
    let (width, height) = (prepared.image.width(), prepared.image.height());
    let (_, encoded, warning) = encode_prepared(&prepared, source, format, quality, avif_speed)?;
    match recording {
        Some(recording) => write_recorded(
            output_root,
            source,
            written,
            &encoded,
            recording,
            &prepared.identity,
        )?,
        None => write_output(output_root, written, &encoded)?,
    }

    Ok(Converted {
        source_bytes: prepared.identity.bytes,
        written: written.to_path_buf(),
        bytes: encoded.len() as u64,
        width,
        height,
        warning,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use image::{ImageBuffer, Rgb, Rgba};

    /// The conversions that predate replace mode: no original moves, and no run
    /// record exists yet. Shadowing the real ones keeps every test that never
    /// heard of either reading the way it always did.
    fn convert_to(
        output_root: &Path,
        source: &Path,
        written: &Path,
        format: Format,
        quality: Quality,
        max_edge: MaxEdge,
    ) -> Result<Converted, Failure> {
        super::convert_to(
            output_root,
            source,
            written,
            None,
            format,
            quality,
            max_edge,
        )
    }

    fn plan_outputs(
        root: &Path,
        sources: &[PathBuf],
        audited: &[PathBuf],
        out_dir: &Path,
        format: Format,
    ) -> Vec<Result<PathBuf, Failure>> {
        super::plan_outputs(root, sources, audited, &plain(out_dir), format)
    }

    /// A destination that writes into `out_dir` and has no history.
    pub(crate) fn plain(out_dir: &Path) -> Destination<'_> {
        Destination {
            out_dir,
            backups: None,
            manifest: &EMPTY,
        }
    }

    static EMPTY: std::sync::LazyLock<crate::manifest::Manifest> =
        std::sync::LazyLock::new(crate::manifest::Manifest::default);

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("imageguide-convert-{tag}"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // macOS hands out `/var/folders/...`, and `/var` is a symlink to
        // `/private/var`. `Context` canonicalizes its roots, so a fixture that
        // starts from the aliased spelling compares two different names.
        dir.canonicalize().unwrap()
    }

    /// Deterministic noise. A flat colour compresses to nothing, and so does a smooth
    /// gradient — lossless WebP squeezed one to 90 bytes and made an earlier version of
    /// these tests assert something false. Real photographs are noisy; this is too.
    pub(crate) fn photo(width: u32, height: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(ImageBuffer::from_fn(width, height, |x, y| {
            let mut hash = x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(2_246_822_519);
            hash ^= hash >> 13;
            hash = hash.wrapping_mul(3_266_489_917);
            Rgb([(hash >> 8) as u8, (hash >> 16) as u8, (hash >> 24) as u8])
        }))
    }

    /// The same stand-in in the one colour space the encoders accept.
    pub(crate) fn rgb_profile() -> Vec<u8> {
        colour_profile(b"RGB ")
    }

    /// A stand-in for a Display P3 profile, in the given data colour space. Nothing on
    /// the way through reads a profile's contents, so this only has to carry the header
    /// the checks read and come back byte for byte.
    fn colour_profile(space: &[u8; 4]) -> Vec<u8> {
        let mut profile = vec![0u8; 132];
        let size = profile.len() as u32;
        profile[0..4].copy_from_slice(&size.to_be_bytes());
        profile[12..16].copy_from_slice(b"mntr");
        profile[16..20].copy_from_slice(space);
        profile[20..24].copy_from_slice(b"XYZ ");
        profile[36..40].copy_from_slice(b"acsp");
        profile
    }

    pub(crate) fn write_tagged_png(path: &Path, image: &DynamicImage, profile: &[u8]) {
        let file = std::fs::File::create(path).unwrap();
        let mut encoder = image::codecs::png::PngEncoder::new(file);
        image::ImageEncoder::set_icc_profile(&mut encoder, profile.to_vec()).unwrap();
        image::ImageEncoder::write_image(
            encoder,
            image.as_bytes(),
            image.width(),
            image.height(),
            image::ExtendedColorType::Rgb8,
        )
        .unwrap();
    }

    /// The profile a written file actually carries, read back the way a browser
    /// would rather than from whatever this process still holds in memory.
    fn embedded_profile(bytes: &[u8]) -> Option<Vec<u8>> {
        if bytes.starts_with(&[0xff, 0x0a]) {
            // `rendered_icc` answers with the profile the pixels are handed back in,
            // which is a synthesized sRGB one when the file carries nothing.
            return jxl_oxide::JxlImage::builder()
                .read(std::io::Cursor::new(bytes))
                .unwrap()
                .original_icc()
                .map(<[u8]>::to_vec);
        }
        let mut decoder = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .unwrap()
            .into_decoder()
            .unwrap();
        image::ImageDecoder::icc_profile(&mut decoder).unwrap()
    }

    /// A Display P3 photo written untagged is a photo a browser renders as sRGB, and
    /// the run still calls it converted. The profile has to reach the file.
    #[test]
    fn a_source_colour_profile_reaches_the_converted_file() {
        let dir = temp_dir("colour-profile");
        let profile = colour_profile(b"RGB ");
        assert!(!profile.is_empty(), "the fixture carries a real profile");
        let source = dir.join("wide.png");
        write_tagged_png(&source, &photo(48, 48), &profile);

        let (_, read_back) = crate::scan::decode_for_conversion(&source, MaxEdge::FULL)
            .expect("the tagged PNG decodes");
        assert_eq!(
            read_back.as_deref(),
            Some(profile.as_slice()),
            "the decoder did not hand back the source profile"
        );

        for format in [Format::WebP, Format::Avif, Format::JpegXl, Format::Jpeg] {
            let out = dir.join(format.label());
            let written = output_path(&dir, &source, &out, format);
            convert_to(
                &dir,
                &source,
                &written,
                format,
                Quality::lossy(80.),
                MaxEdge::FULL,
            )
            .unwrap_or_else(|error| panic!("{format:?} conversion failed: {error:?}"));

            let bytes = std::fs::read(&written).unwrap();
            assert_eq!(
                embedded_profile(&bytes).as_deref(),
                Some(profile.as_slice()),
                "{format:?} dropped the colour profile"
            );
        }
    }

    /// Transparency gives WebP an ALPH chunk and AVIF an alpha plane, so both reach
    /// the encoders by a different route than an opaque photo. Neither route may drop
    /// the profile.
    #[test]
    fn a_colour_profile_survives_the_transparent_paths() {
        let profile = colour_profile(b"RGB ");
        assert!(!profile.is_empty(), "the fixture carries a real profile");
        let mut buffer: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(24, 24, Rgba([200u8, 30, 40, 255]));
        buffer.put_pixel(0, 0, Rgba([200, 30, 40, 0]));
        let image = DynamicImage::ImageRgba8(buffer);
        assert!(
            has_transparency(&image),
            "the fixture is really see-through"
        );

        for format in [Format::WebP, Format::Avif] {
            let encoded = encode(&image, format, Quality::lossy(80.), Some(&profile))
                .unwrap_or_else(|error| panic!("{format:?} encode failed: {error:?}"));
            assert_eq!(
                embedded_profile(&encoded).as_deref(),
                Some(profile.as_slice()),
                "{format:?} dropped the colour profile"
            );
        }
    }

    /// A decoder answers with the profile the file carried, not the one its pixels came
    /// back in. A GRAY or CMYK profile on pixels the encoders take as RGB describes the
    /// wrong thing, and a profile whose own header disagrees with its length describes
    /// nothing. All of them are worse than writing no profile at all.
    #[test]
    fn a_profile_that_does_not_describe_the_encoded_pixels_is_dropped() {
        let dir = temp_dir("mismatched-profile");
        let out = dir.join("optimised");
        for (name, profile) in [
            ("gray.png", colour_profile(b"GRAY")),
            ("cmyk.png", colour_profile(b"CMYK")),
            ("truncated.png", colour_profile(b"RGB ")[..130].to_vec()),
        ] {
            assert!(!profile.is_empty(), "{name} carries a profile at all");
            let source = dir.join(name);
            write_tagged_png(&source, &photo(16, 16), &profile);

            let (_, read_back) = crate::scan::decode_for_conversion(&source, MaxEdge::FULL)
                .expect("the tagged PNG decodes");
            assert_eq!(read_back, None, "{name} kept a profile it should not have");

            let written = output_path(&dir, &source, &out, Format::WebP);
            convert_to(
                &dir,
                &source,
                &written,
                Format::WebP,
                Quality::lossy(80.),
                MaxEdge::FULL,
            )
            .unwrap_or_else(|error| panic!("{name} did not convert: {error:?}"));
            assert_eq!(
                embedded_profile(&std::fs::read(&written).unwrap()),
                None,
                "{name} put the wrong profile in the output"
            );
        }
    }

    /// The extended container the profile needs is still a WebP the app can read
    /// back, which the comparison view does for every converted file.
    #[test]
    fn a_tagged_webp_still_decodes_to_pixels() {
        let profile = colour_profile(b"RGB ");
        let image = photo(32, 32);
        let encoded = encode(&image, Format::WebP, Quality::lossy(80.), Some(&profile))
            .expect("webp encodes");

        let decoded = crate::scan::decode_bytes(&encoded).expect("the tagged webp decodes");
        assert_eq!((decoded.width(), decoded.height()), (32, 32));
    }

    /// The quality number has to actually reach libwebp. If it were dropped on the
    /// floor both encodes would come back the same size and nobody would notice.
    #[test]
    fn lower_quality_produces_fewer_bytes() {
        let image = photo(256, 256);
        let low = encode(&image, Format::WebP, Quality::lossy(20.), None).expect("q20 encodes");
        let high = encode(&image, Format::WebP, Quality::lossy(95.), None).expect("q95 encodes");

        assert!(
            low.len() < high.len(),
            "q20 {} should be smaller than q95 {}",
            low.len(),
            high.len()
        );
    }

    #[test]
    fn output_is_a_real_webp() {
        let encoded = encode(&photo(32, 32), Format::WebP, Quality::lossy(80.), None).unwrap();
        assert_eq!(&encoded[0..4], b"RIFF");
        assert_eq!(&encoded[8..12], b"WEBP");
    }

    #[test]
    fn bundled_libwebp_has_the_current_encoder() {
        // 0xMMmmpp: major, minor, patch.
        let version = unsafe { libwebp_sys::WebPGetEncoderVersion() };
        assert!(version >= 0x010600, "bundled libwebp is {version:#08x}");
    }

    #[test]
    fn output_is_a_real_avif() {
        let encoded = encode(&photo(32, 32), Format::Avif, Quality::lossy(80.), None).unwrap();
        // ISO base media file format: a 'ftyp' box naming the AVIF brand.
        assert_eq!(&encoded[4..8], b"ftyp");
        assert_eq!(&encoded[8..12], b"avif");
    }

    #[test]
    fn jpeg_xl_round_trips_through_the_rust_decoder() {
        let image = photo(32, 32);
        let encoded = encode(&image, Format::JpegXl, Quality::lossy(80.), None).unwrap();
        assert_eq!(&encoded[..2], &[0xff, 0x0a]);

        let decoded = crate::jxl::decode_bytes(&encoded).expect("JPEG XL decodes");
        assert_eq!(
            (decoded.width(), decoded.height()),
            (image.width(), image.height())
        );
    }

    #[test]
    fn jpeg_output_decodes_with_its_dimensions_and_no_alpha() {
        let image = photo(48, 32);
        let encoded = encode(&image, Format::Jpeg, Quality::lossy(80.), None).unwrap();
        assert_eq!(&encoded[..2], &[0xff, 0xd8], "a JPEG starts with SOI");

        let decoded = image::load_from_memory(&encoded).expect("JPEG decodes");
        assert_eq!((decoded.width(), decoded.height()), (48, 32));
        assert!(
            !decoded.color().has_alpha(),
            "JPEG carries no alpha channel"
        );
    }

    #[test]
    fn lower_jpeg_quality_produces_fewer_bytes() {
        let image = photo(128, 128);
        let low = encode(&image, Format::Jpeg, Quality::lossy(20.), None).unwrap();
        let high = encode(&image, Format::Jpeg, Quality::lossy(95.), None).unwrap();
        assert!(low.len() < high.len());
    }

    /// JPEG has no alpha plane, so a transparent source is composited onto white
    /// and flagged with a warning instead of failing or dropping alpha to black.
    /// An alpha channel whose pixels are all opaque encodes quietly without a warning.
    #[test]
    fn a_transparent_source_for_jpeg_composites_onto_white_with_a_warning() {
        let mut buffer: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(32, 16, Rgba([10, 20, 30, 255]));
        let (opaque, opaque_warning) = encode_with_speed_and_warning(
            &DynamicImage::ImageRgba8(buffer.clone()),
            Format::Jpeg,
            Quality::lossy(95.),
            None,
            crate::avif::DEFAULT_SPEED,
        )
        .expect("an opaque alpha channel still encodes");
        assert!(opaque.len() > 2);
        assert_eq!(opaque_warning, None);

        // Left half: fully transparent black (raw `to_rgb8()` would turn this
        // solid black; compositing onto white must make it white). Middle band:
        // half-transparent black (must blend to mid-grey). Right half stays dark.
        for y in 0..16 {
            for x in 0..12 {
                buffer.put_pixel(x, y, Rgba([0, 0, 0, 0]));
            }
            for x in 12..20 {
                buffer.put_pixel(x, y, Rgba([0, 0, 0, 128]));
            }
        }
        let (flattened, warning) = encode_with_speed_and_warning(
            &DynamicImage::ImageRgba8(buffer),
            Format::Jpeg,
            Quality::lossy(95.),
            None,
            crate::avif::DEFAULT_SPEED,
        )
        .expect("transparent RGBA encodes to JPEG onto white");
        assert_eq!(warning, Some(Warning::FlattenedOntoWhite));
        assert_eq!(
            Warning::FlattenedOntoWhite.reason(),
            "transparency flattened onto white"
        );
        let decoded = image::load_from_memory(&flattened)
            .expect("the flattened JPEG decodes")
            .to_rgb8();
        let transparent_pixel = decoded.get_pixel(4, 8).0;
        let semi_pixel = decoded.get_pixel(16, 8).0;
        let opaque_pixel = decoded.get_pixel(28, 8).0;
        assert!(
            transparent_pixel.iter().all(|&c| c > 245),
            "transparent black must flatten onto white, got {transparent_pixel:?}"
        );
        assert!(
            semi_pixel.iter().all(|&c| (110..=145).contains(&c)),
            "half-transparent black must flatten onto mid-grey, got {semi_pixel:?}"
        );
        assert!(
            opaque_pixel.iter().all(|&c| c < 45),
            "opaque pixels keep their dark colour, got {opaque_pixel:?}"
        );

        // Grayscale with alpha stays single-channel grayscale when flattened.
        let mut gray: image::GrayAlphaImage = ImageBuffer::from_pixel(16, 16, image::LumaA([0, 0]));
        gray.put_pixel(12, 8, image::LumaA([20, 255]));
        let (gray_jpeg, gray_warning) = encode_with_speed_and_warning(
            &DynamicImage::ImageLumaA8(gray),
            Format::Jpeg,
            Quality::lossy(95.),
            None,
            crate::avif::DEFAULT_SPEED,
        )
        .expect("transparent grayscale encodes to JPEG onto white");
        assert_eq!(gray_warning, Some(Warning::FlattenedOntoWhite));
        let gray_decoded = image::load_from_memory(&gray_jpeg).expect("gray JPEG decodes");
        assert!(
            !gray_decoded.color().has_color(),
            "transparent grayscale stays single-plane grayscale"
        );
        assert!(
            gray_decoded.to_luma8().get_pixel(2, 2).0[0] > 245,
            "transparent grayscale pixel flattens to white"
        );

        // End-to-end `convert_to` reports the warning for transparent sources and
        // stays quiet for opaque sources.
        let dir = temp_dir("jpeg-flatten-warn");
        let out = dir.join("optimised");
        let transparent_src = dir.join("cutout.png");
        let mut cutout: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(16, 16, Rgba([20, 40, 60, 255]));
        cutout.put_pixel(0, 0, Rgba([0, 0, 0, 0]));
        DynamicImage::ImageRgba8(cutout)
            .save_with_format(&transparent_src, image::ImageFormat::Png)
            .unwrap();
        let written = output_path(&dir, &transparent_src, &out, Format::Jpeg);
        let converted = convert_to(
            &out,
            &transparent_src,
            &written,
            Format::Jpeg,
            Quality::lossy(85.),
            MaxEdge::FULL,
        )
        .expect("transparent PNG converts to JPEG");
        assert_eq!(converted.warning, Some(Warning::FlattenedOntoWhite));
        assert!(written.is_file());

        let opaque_src = dir.join("opaque.png");
        photo(16, 16)
            .save_with_format(&opaque_src, image::ImageFormat::Png)
            .unwrap();
        let opaque_written = output_path(&dir, &opaque_src, &out, Format::Jpeg);
        let opaque_converted = convert_to(
            &out,
            &opaque_src,
            &opaque_written,
            Format::Jpeg,
            Quality::lossy(85.),
            MaxEdge::FULL,
        )
        .expect("opaque PNG converts to JPEG");
        assert_eq!(opaque_converted.warning, None);
    }

    /// The whole point of keeping the format is that the name does not change: the
    /// pages that name `hero.jpg` keep working. So the extension is the source's,
    /// case and all, and the bytes inside are the container the name promises.
    #[test]
    fn keep_format_keeps_the_extension_for_jpg_png_and_webp() {
        let dir = temp_dir("keep-format");
        let out = dir.join("optimised");
        for (name, magic) in [
            ("shot.jpg", &[0xff, 0xd8][..]),
            ("shot.PNG", &b"\x89PNG"[..]),
            ("shot.webp", &b"RIFF"[..]),
        ] {
            let source = dir.join(name);
            photo(40, 30)
                .save_with_format(
                    &source,
                    image::ImageFormat::from_path(&source).expect("the name has a format"),
                )
                .unwrap();
            let written = output_path(&dir, &source, &out, Format::Same);
            assert_eq!(written, out.join(name), "{name} changed its name");

            let converted = convert_to(
                &dir,
                &source,
                &written,
                Format::Same,
                Quality::lossy(80.),
                MaxEdge(Some(20)),
            )
            .unwrap_or_else(|error| panic!("{name} did not convert: {error:?}"));
            let bytes = std::fs::read(&written).unwrap();
            assert!(bytes.starts_with(magic), "{name} is not its own format");
            assert_eq!((converted.width, converted.height), (20, 15), "{name}");
        }
    }

    /// A PNG called `.jpg` is the audit's own headline finding. Keeping the "format"
    /// of that file has two wrong answers: lossy JPEG under the lying name reports
    /// the lie as a conversion, and PNG bytes under `.jpg` keeps the lie. So it is
    /// refused by name, and the failure says what to do instead.
    #[test]
    fn keep_format_refuses_a_png_named_jpg_by_name() {
        let dir = temp_dir("keep-lying-name");
        let source = dir.join("photo.jpg");
        photo(16, 16)
            .save_with_format(&source, image::ImageFormat::Png)
            .unwrap();
        let out = dir.join("optimised");

        let refused = convert_to(
            &dir,
            &source,
            &output_path(&dir, &source, &out, Format::Same),
            Format::Same,
            Quality::lossy(80.),
            MaxEdge::FULL,
        );
        assert_eq!(refused, Err(Failure::ExtensionLies("jpg".into(), "PNG")));
        assert_eq!(
            Failure::ExtensionLies("jpg".into(), "PNG").reason(),
            Some("named .jpg but the bytes are PNG; convert it explicitly".into())
        );
        assert!(!out.exists(), "nothing was written under the lying name");
    }

    #[test]
    fn keep_format_rechecks_content_after_a_named_file_is_swapped() {
        let dir = temp_dir("keep-swapped-name");
        let source = dir.join("photo.jpg");
        photo(16, 16)
            .save_with_format(&source, image::ImageFormat::Jpeg)
            .unwrap();
        let resolved_before_swap = Format::Same
            .resolve(&source)
            .expect("the original JPEG name resolves");
        photo(16, 16)
            .save_with_format(&source, image::ImageFormat::Png)
            .unwrap();

        let decoded = crate::scan::decode_for_conversion_with_identity(&source, MaxEdge::FULL)
            .expect("the replacement PNG decodes");
        assert_eq!(resolved_before_swap, Format::Jpeg);
        assert_eq!(
            decoded.format,
            crate::scan::FileFormat::Image(image::ImageFormat::Png)
        );
        assert_eq!(
            Format::Same.resolve_content(&source, decoded.format),
            Err(Failure::ExtensionLies("jpg".into(), "PNG"))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A grayscale source stays a one-plane JPEG. Promoted to RGB with 4:2:0 it came
    /// out roughly twice the size for the same pixels.
    #[test]
    fn a_grayscale_source_becomes_a_single_plane_jpeg() {
        let image = DynamicImage::ImageLuma8(photo(96, 96).to_luma8());
        let gray = encode(&image, Format::Jpeg, Quality::lossy(80.), None).unwrap();
        let rgb = encode(
            &DynamicImage::ImageRgb8(image.to_rgb8()),
            Format::Jpeg,
            Quality::lossy(80.),
            None,
        )
        .unwrap();

        let decoded = image::load_from_memory(&gray).expect("the gray JPEG decodes");
        assert_eq!(decoded.color(), image::ColorType::L8);
        assert!(
            gray.len() < rgb.len(),
            "gray {} should be smaller than the RGB promotion {}",
            gray.len(),
            rgb.len()
        );
    }

    /// A real profile is bigger than one APP2 segment can hold: Display P3 from a
    /// phone is small, but a printer's is hundreds of kilobytes. The chunks have to
    /// come back in order and byte for byte.
    #[test]
    fn a_profile_larger_than_one_app2_segment_round_trips_through_jpeg() {
        let mut profile: Vec<u8> = (0..200_000u32)
            .map(|index| (index.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let size = profile.len() as u32;
        profile[0..4].copy_from_slice(&size.to_be_bytes());
        profile[16..20].copy_from_slice(b"RGB ");
        assert!(profile.len() > 3 * 65_519, "the fixture needs four chunks");

        let encoded = encode(
            &photo(24, 24),
            Format::Jpeg,
            Quality::lossy(80.),
            Some(&profile),
        )
        .expect("a large profile attaches");
        assert_eq!(
            embedded_profile(&encoded).as_deref(),
            Some(profile.as_slice()),
            "the chunks did not reassemble"
        );
    }

    #[test]
    fn keep_format_refuses_a_bmp_by_name() {
        let dir = temp_dir("keep-bmp");
        let source = dir.join("scan.bmp");
        photo(8, 8).save(&source).unwrap();

        let refused = convert_to(
            &dir,
            &source,
            &output_path(&dir, &source, &dir.join("optimised"), Format::Same),
            Format::Same,
            Quality::lossy(80.),
            MaxEdge::FULL,
        );
        assert_eq!(refused, Err(Failure::KeepFormatUnavailable("BMP".into())));
        assert_eq!(
            Failure::KeepFormatUnavailable("BMP".into()).reason(),
            Some("keep format is not available for BMP".into())
        );
        assert_eq!(
            Format::Same.resolve(Path::new("/p/noext")),
            Err(Failure::KeepFormatUnavailable(
                "a file with no extension".into()
            ))
        );
    }

    /// Keeping the format must also keep the depth: a 16-bit PNG that comes back
    /// as eight bits kept its name and lost half its samples.
    #[test]
    fn keep_format_keeps_sixteen_bit_png_samples() {
        let dir = temp_dir("keep-deep-png");
        let source = dir.join("deep.png");
        let image = deep_photo(24, 16);
        image.save(&source).unwrap();
        let written = output_path(&dir, &source, &dir.join("optimised"), Format::Same);

        convert_to(
            &dir,
            &source,
            &written,
            Format::Same,
            Quality::lossy(80.),
            MaxEdge::FULL,
        )
        .expect("a 16-bit PNG keeps its format");

        let decoded = image::open(&written).unwrap();
        assert!(is_high_depth(&decoded), "the output dropped to eight bits");
        assert_eq!(decoded.to_rgb16(), image.to_rgb16());
    }

    /// With the format kept, the output name is the source name. Written into the
    /// audited folder itself that is the original, and the guard that already
    /// stops `a.png` landing on `a.webp` has to stop this too.
    #[test]
    fn keep_format_never_writes_onto_a_source() {
        let root = Path::new("/photos");
        let sources = [
            PathBuf::from("/photos/a.jpg"),
            PathBuf::from("/photos/album/b.png"),
        ];

        let onto_itself = plan_outputs(root, &sources, &sources, root, Format::Same);
        assert_eq!(
            onto_itself,
            [
                Err(Failure::OverwritesSource),
                Err(Failure::OverwritesSource)
            ]
        );

        let mirrored = plan_outputs(
            root,
            &sources,
            &sources,
            Path::new("/photos/optimized"),
            Format::Same,
        );
        assert_eq!(
            mirrored,
            [
                Ok(PathBuf::from("/photos/optimized/a.jpg")),
                Ok(PathBuf::from("/photos/optimized/album/b.png")),
            ]
        );
    }

    #[test]
    fn lossless_jpeg_xl_preserves_rgba_pixels() {
        let image = DynamicImage::ImageRgba8(ImageBuffer::from_fn(12, 8, |x, y| {
            Rgba([
                (x * 17) as u8,
                (y * 29) as u8,
                ((x + y) * 11) as u8,
                ((x * 19 + y * 7) % 256) as u8,
            ])
        }));
        let encoded = encode(&image, Format::JpegXl, Quality::LOSSLESS, None).unwrap();
        let decoded = crate::jxl::decode_bytes(&encoded).expect("lossless JPEG XL decodes");

        assert_eq!(decoded.into_rgba8(), image.into_rgba8());
    }

    /// Deterministic 16-bit noise, for the same reason `photo` is noisy: the low byte
    /// of every channel has to actually carry something, or losing it proves nothing.
    fn deep_photo(width: u32, height: u32) -> DynamicImage {
        DynamicImage::ImageRgb16(ImageBuffer::from_fn(width, height, |x, y| {
            let mut hash = x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(2_246_822_519);
            hash ^= hash >> 13;
            hash = hash.wrapping_mul(3_266_489_917);
            image::Rgb([hash as u16, (hash >> 11) as u16, (hash >> 19) as u16])
        }))
    }

    /// JPEG XL is the one format here that can hold 16 bits, so lossless has to mean
    /// what it says: the samples come back untouched, not halved to eight bits.
    #[test]
    fn lossless_jpeg_xl_keeps_sixteen_bit_samples() {
        let image = deep_photo(24, 16);
        assert!(is_high_depth(&image), "the fixture is a 16-bit source");

        let encoded = encode(&image, Format::JpegXl, Quality::LOSSLESS, None)
            .expect("16-bit JPEG XL encodes");
        let decoded = crate::jxl::decode_bytes(&encoded).expect("16-bit JPEG XL decodes");

        assert_eq!(decoded.to_rgb16(), image.to_rgb16());
    }

    /// JPEG XL's 16-bit path is the deepest one here, so a float source is truncated on
    /// the way in. Lossless must not promise otherwise.
    #[test]
    fn lossless_jpeg_xl_refuses_a_float_source_by_name() {
        let dir = temp_dir("float-jxl");
        let source = dir.join("float.tiff");
        let deep = deep_photo(16, 12).to_rgb32f();
        DynamicImage::ImageRgb32F(deep)
            .save_with_format(&source, image::ImageFormat::Tiff)
            .unwrap();
        let out = dir.join("optimised");

        assert_eq!(
            convert_to(
                &dir,
                &source,
                &output_path(&dir, &source, &out, Format::JpegXl),
                Format::JpegXl,
                Quality::LOSSLESS,
                MaxEdge::FULL,
            ),
            Err(Failure::LosslessNeedsIntegerSamples)
        );
        assert_eq!(
            Failure::LosslessNeedsIntegerSamples.reason(),
            Some("lossless JPEG XL cannot keep 32-bit floating point samples".into())
        );
    }

    #[test]
    fn decode_budgets_saturate_instead_of_overflowing() {
        assert_eq!(decode_budget_estimate(0, 0), 0);
        assert_eq!(decode_budget_estimate(100, 100), 100 * 100 * 8);
        assert_eq!(
            decode_budget_estimate(u32::MAX, u32::MAX),
            u64::MAX,
            "a lying header refuses instead of overflowing"
        );
        assert_eq!(check_budget_bytes(MAX_DECODE_BYTES), Ok(()));
        assert_eq!(
            check_budget_bytes(MAX_DECODE_BYTES + 1),
            Err(Failure::TooLarge)
        );
        let small = DynamicImage::ImageRgba8(ImageBuffer::from_pixel(8, 8, Rgba([1u8, 2, 3, 4])));
        assert_eq!(check_image_budget(&small), Ok(()));
        assert_eq!(
            Failure::TooLarge.reason(),
            Some("this image is too large to convert".into())
        );
    }

    /// A PNM header claiming dimensions no decoder could hold. PNM readers
    /// take the width and height on trust, so without the budget probe this
    /// file would try a multi-gigabyte allocation; with it, the claim refuses
    /// before any pixel buffer exists. (Container decoders with their own
    /// bomb fuses, like PNG's, reject absurd headers themselves.)
    pub(crate) fn lying_dimensions(path: &Path, width: u32, height: u32) {
        let header = format!("P6\n{width} {height}\n255\n");
        std::fs::write(path, header.as_bytes()).unwrap();
    }

    /// The header claim refuses before any decoder allocates on its word, at
    /// any quality: the budget is about memory, not fidelity. A 20000x20000
    /// claim estimates past the cap while staying survivable if the probe
    /// ever regressed.
    #[test]
    fn a_gigapixel_header_refuses_without_decoding() {
        let dir = temp_dir("lying-header");
        let source = dir.join("huge.pnm");
        lying_dimensions(&source, 20_000, 20_000);
        let out_dir = dir.join("optimized");
        for quality in [Quality::lossy(80.), Quality::LOSSLESS] {
            assert_eq!(
                convert_to(
                    &dir,
                    &source,
                    &out_dir.join("huge.webp"),
                    Format::WebP,
                    quality,
                    MaxEdge::FULL,
                ),
                Err(Failure::TooLarge),
                "a 20000x20000 claim never reaches a decoder"
            );
        }
        assert_eq!(
            Failure::TooLarge.reason(),
            Some("this image is too large to convert".into())
        );
        assert!(
            !out_dir.exists(),
            "a refused giant writes nothing and decodes nothing"
        );
    }

    /// WebP has nowhere to put the extra bits, so a lossless run over a 16-bit source
    /// is refused by name rather than labelled lossless and quietly truncated.
    #[test]
    fn lossless_webp_refuses_a_sixteen_bit_source_by_name() {
        let dir = temp_dir("sixteen-bit-webp");
        let source = dir.join("deep.png");
        deep_photo(24, 16).save(&source).unwrap();
        let out = dir.join("optimised");

        let refused = convert_to(
            &dir,
            &source,
            &output_path(&dir, &source, &out, Format::WebP),
            Format::WebP,
            Quality::LOSSLESS,
            MaxEdge::FULL,
        );
        assert_eq!(refused, Err(Failure::LosslessNeedsEightBit));
        assert_eq!(
            Failure::LosslessNeedsEightBit.reason(),
            Some("lossless WebP cannot keep more than 8 bits per colour channel".into())
        );

        // Nothing was promised at a quality setting, so that conversion still runs.
        let lossy = convert_to(
            &dir,
            &source,
            &output_path(&dir, &source, &out, Format::WebP),
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
        )
        .expect("a quality setting still converts a 16-bit source");
        assert!(lossy.bytes > 0);
    }

    #[test]
    fn aom_quality_matches_the_measured_rav1e_output() {
        assert_eq!(aom_quality(Quality::lossy(80.)), 60);
    }

    #[test]
    fn aom_quality_reaches_the_top_of_libavif_s_range() {
        assert_eq!(aom_quality(Quality::lossy(50.)), 38);
        assert_eq!(aom_quality(Quality::lossy(90.)), 80);
        assert_eq!(aom_quality(Quality::lossy(95.)), 90);
        assert_eq!(aom_quality(Quality::lossy(100.)), 100);
    }

    #[test]
    fn lower_jpeg_xl_quality_produces_fewer_bytes() {
        let image = photo(128, 128);
        let low = encode(&image, Format::JpegXl, Quality::lossy(20.), None).unwrap();
        let high = encode(&image, Format::JpegXl, Quality::lossy(95.), None).unwrap();
        assert!(low.len() < high.len());
    }

    /// Alpha survives the trip. AVIF carries it in its own plane, so unlike WebP there
    /// is no lossless fallback protecting it, and a regression here would silently
    /// flatten every cut-out.
    #[test]
    fn avif_keeps_transparency() {
        let mut buffer: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(64, 64, Rgba([200u8, 30, 40, 255]));
        for x in 0..32 {
            for y in 0..64 {
                buffer.put_pixel(x, y, Rgba([200, 30, 40, 0]));
            }
        }

        let encoded = encode(
            &DynamicImage::ImageRgba8(buffer),
            Format::Avif,
            Quality::lossy(90.),
            None,
        )
        .expect("avif encodes");
        let decoded = image::load_from_memory(&encoded).expect("avif decodes");

        assert!(
            has_transparency(&decoded),
            "the see-through half came back opaque"
        );
    }

    #[test]
    fn one_see_through_pixel_is_transparency() {
        let mut buffer: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(16, 16, Rgba([10, 20, 30, 255]));
        assert!(!has_transparency(&DynamicImage::ImageRgba8(buffer.clone())));

        buffer.put_pixel(0, 0, Rgba([10, 20, 30, 0]));
        assert!(has_transparency(&DynamicImage::ImageRgba8(buffer)));
    }

    /// A cut-out at a lossy quality pays lossy prices for its colour and keeps every
    /// alpha value exactly, soft edge included. Forcing the whole file lossless made
    /// 259 real cut-outs only 3x smaller than their PNGs.
    #[test]
    fn a_lossy_cut_out_keeps_its_quality_and_its_exact_alpha() {
        let colour = photo(96, 96).to_rgb8();
        let cut_out = DynamicImage::ImageRgba8(ImageBuffer::from_fn(96, 96, |x, y| {
            let Rgb([r, g, b]) = *colour.get_pixel(x, y);
            let distance = ((x as f32 - 48.).powi(2) + (y as f32 - 48.).powi(2)).sqrt();
            // Opaque core, a 16-pixel feathered edge, nothing outside.
            let alpha = (255. * (40. - distance) / 16.).clamp(0., 255.) as u8;
            Rgba([r, g, b, alpha])
        }));

        let lossy = encode(&cut_out, Format::WebP, Quality::lossy(80.), None).unwrap();
        let lossless = encode(&cut_out, Format::WebP, Quality::LOSSLESS, None).unwrap();
        let chunk = |bytes: &[u8], tag: &[u8]| bytes.windows(4).any(|window| window == tag);
        assert!(chunk(&lossy, b"VP8 "), "the colour takes the lossy path");
        assert!(chunk(&lossy, b"ALPH"), "the alpha travels beside it");
        assert!(!chunk(&lossy, b"VP8L"), "nothing forced the lossless path");
        assert!(lossy.len() < lossless.len(), "quality 80 buys bytes");

        let decoded = image::load_from_memory(&lossy).unwrap().to_rgba8();
        let source = cut_out.to_rgba8();
        for (x, y, pixel) in source.enumerate_pixels() {
            assert_eq!(
                decoded.get_pixel(x, y)[3],
                pixel[3],
                "alpha moved at {x},{y}"
            );
        }
    }

    #[test]
    fn output_path_mirrors_the_source_tree() {
        let path = output_path(
            Path::new("/photos"),
            Path::new("/photos/album/one.PNG"),
            Path::new("/photos/optimised"),
            Format::WebP,
        );
        assert_eq!(path, Path::new("/photos/optimised/album/one.webp"));

        let avif = output_path(
            Path::new("/photos"),
            Path::new("/photos/album/one.PNG"),
            Path::new("/photos/optimised"),
            Format::Avif,
        );
        assert_eq!(avif, Path::new("/photos/optimised/album/one.avif"));

        let jpeg_xl = output_path(
            Path::new("/photos"),
            Path::new("/photos/album/one.PNG"),
            Path::new("/photos/optimised"),
            Format::JpegXl,
        );
        assert_eq!(jpeg_xl, Path::new("/photos/optimised/album/one.jxl"));

        let jpeg = output_path(
            Path::new("/photos"),
            Path::new("/photos/album/one.PNG"),
            Path::new("/photos/optimised"),
            Format::Jpeg,
        );
        assert_eq!(jpeg, Path::new("/photos/optimised/album/one.jpg"));
    }

    #[test]
    fn converting_writes_a_smaller_file_and_reports_its_size() {
        let dir = temp_dir("roundtrip");
        let source = dir.join("big.png");
        photo(400, 400).save(&source).unwrap();
        let out = dir.join("optimised");

        let converted = convert_to(
            &dir,
            &source,
            &output_path(&dir, &source, &out, Format::WebP),
            Format::WebP,
            Quality::lossy(75.),
            MaxEdge::FULL,
        )
        .expect("conversion runs");

        assert_eq!(converted.written, out.join("big.webp"));
        assert!(converted.written.exists(), "the file is actually on disk");
        assert_eq!(
            converted.bytes,
            std::fs::metadata(&converted.written).unwrap().len(),
            "reported size matches the file"
        );
        // Not asserting it shrank: this source is pure noise, which is the one input
        // that legitimately does not compress. Size correctness is covered above.
        assert!(converted.bytes > 0);
    }

    #[test]
    fn max_edge_scales_down_and_keeps_the_aspect_ratio() {
        let scaled = MaxEdge(Some(100)).apply(photo(400, 200));
        assert_eq!((scaled.width(), scaled.height()), (100, 50));
    }

    #[test]
    fn max_edge_never_scales_up() {
        let untouched = MaxEdge(Some(4000)).apply(photo(80, 60));
        assert_eq!(
            (untouched.width(), untouched.height()),
            (80, 60),
            "a small source must not be stretched to fill the budget"
        );
        let full = MaxEdge::FULL.apply(photo(80, 60));
        assert_eq!((full.width(), full.height()), (80, 60));
    }

    /// The window's box follows the CLI's rule: a positive whole number, never a
    /// stretch. Typing 4000 over an 80px source is a no-op, not an upscale.
    #[test]
    fn a_custom_max_edge_rejects_zero_and_never_upscales() {
        assert_eq!(MaxEdge::parse("1200"), Some(MaxEdge(Some(1200))));
        assert_eq!(MaxEdge::parse(" 640 "), Some(MaxEdge(Some(640))));
        assert_eq!(MaxEdge::parse(""), Some(MaxEdge::FULL));
        for junk in ["0", "-5", "abc", "1.5", "12px"] {
            assert_eq!(MaxEdge::parse(junk), None, "accepted {junk:?}");
        }

        let custom = MaxEdge::parse("4000").expect("a large edge parses");
        let untouched = custom.apply(photo(80, 60));
        assert_eq!((untouched.width(), untouched.height()), (80, 60));
        let scaled = MaxEdge::parse("40")
            .expect("a small edge parses")
            .apply(photo(80, 60));
        assert_eq!((scaled.width(), scaled.height()), (40, 30));
    }

    /// The speed dial has to reach libaom, not just the settings file. Six is what
    /// Press has always encoded at, so the default must still produce those bytes, and
    /// a different speed must produce different ones.
    ///
    /// Asked for by argument, never by writing the process-wide value: cargo runs
    /// these in parallel, and the other AVIF tests are encoding while this one runs.
    #[test]
    fn the_avif_speed_setting_reaches_the_encoder() {
        let rgb = photo(64, 64).to_rgb8();
        let at = |speed| {
            crate::avif::encode(rgb.as_raw(), 64, 64, false, 50, speed, 1, None)
                .expect("AVIF encodes")
        };

        let default = at(crate::avif::DEFAULT_SPEED);
        let fast = at(10);
        assert_ne!(fast, default, "speed 10 wrote the speed 6 bytes");
        assert!(
            crate::scan::decode_bytes(&fast).is_some(),
            "speed 10 is unreadable"
        );

        // And an unconfigured process still asks for six, which is what keeps an
        // existing run byte for byte what it was.
        assert_eq!(crate::avif::speed(), crate::avif::DEFAULT_SPEED);
        assert_eq!(crate::avif::configured_speed(), None);
    }

    /// Speed changes the bytes libaom writes, so the run that records a speed has to
    /// encode at that speed. The process dial stays where it is: a run's stamp is the
    /// recipe, and this proves the writer reads it rather than the dial, which
    /// another thread or a settings change could move underneath a half-finished run.
    #[test]
    fn an_avif_run_encodes_at_the_speed_its_record_claims() {
        let dir = temp_dir("stamped-speed");
        let out_dir = dir.join("optimized");
        let source = dir.join("shot.png");
        let written = out_dir.join("shot.avif");
        photo(64, 64).save(&source).unwrap();

        let stamp = crate::manifest::Stamp::with_speed(
            Format::Avif,
            Quality::lossy(60.),
            MaxEdge::FULL,
            Some(10),
        );
        assert_eq!(stamp.avif_speed(), 10);
        assert_ne!(
            crate::avif::speed(),
            10,
            "the dial must disagree or this proves nothing"
        );
        let recording = Recording::for_source(&dir, &out_dir, &stamp, None);
        super::convert_to(
            &out_dir,
            &source,
            &written,
            Some(&recording),
            Format::Avif,
            Quality::lossy(60.),
            MaxEdge::FULL,
        )
        .expect("the AVIF is written");

        let installed = std::fs::read(&written).unwrap();
        let prepared = prepare(&source, MaxEdge::FULL).expect("the source prepares");
        assert_eq!(
            installed,
            encode_with_speed(&prepared.image, Format::Avif, Quality::lossy(60.), None, 10)
                .unwrap(),
            "the run wrote bytes its record does not describe"
        );
        assert_ne!(
            installed,
            encode_with_speed(
                &prepared.image,
                Format::Avif,
                Quality::lossy(60.),
                None,
                crate::avif::speed(),
            )
            .unwrap(),
            "the run fell back to the process dial"
        );

        let manifest = crate::manifest::load(&out_dir);
        assert_eq!(manifest.outputs.len(), 1);
        assert_eq!(manifest.outputs[0].avif_speed, Some(10));

        // And the comparison view, asked for that same frozen speed, quotes the size
        // of the file that was actually installed.
        let pair = crate::compare::build(
            &source,
            Format::Avif,
            Quality::lossy(60.),
            MaxEdge::FULL,
            10,
        )
        .expect("the comparison builds");
        assert_eq!(pair.converted_bytes, installed.len() as u64);
    }

    /// The scaled decode changes what conversion holds in memory, not what it writes:
    /// a 4000px JPEG asked for 1000px still exports 1000px.
    #[test]
    fn a_big_jpeg_exports_at_the_max_edge_after_a_scaled_decode() {
        let dir = temp_dir("scaled-export");
        let source = dir.join("big.jpg");
        photo(4000, 1000).save(&source).unwrap();

        let converted = convert_to(
            &dir,
            &source,
            &output_path(&dir, &source, &dir.join("out"), Format::WebP),
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge(Some(1000)),
        )
        .expect("conversion runs");

        assert_eq!((converted.width, converted.height), (1000, 250));
        let written = crate::scan::probe(&converted.written).expect("the output is an image");
        assert_eq!((written.width, written.height), (1000, 250));
    }

    #[test]
    fn resizing_is_reported_in_the_result() {
        let dir = temp_dir("resize");
        let source = dir.join("wide.png");
        photo(600, 300).save(&source).unwrap();

        let converted = convert_to(
            &dir,
            &source,
            &output_path(&dir, &source, &dir.join("out"), Format::WebP),
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge(Some(200)),
        )
        .expect("conversion runs");

        assert_eq!((converted.width, converted.height), (200, 100));
    }

    /// A chosen name replaces the mirrored path but not the collision rules:
    /// two products sharing a SKU still get two files.
    #[test]
    fn named_sources_take_their_names_and_still_never_collide() {
        let root = Path::new("/photos");
        let out = Path::new("/photos/optimized");
        let sources = [
            PathBuf::from("/photos/raw/a.jpg"),
            PathBuf::from("/photos/raw/b.png"),
            PathBuf::from("/photos/raw/c.png"),
        ];
        let names = [
            Some("SKU-1_main".to_string()),
            Some("SKU-1_main".to_string()),
            None,
        ];
        let planned = |format| {
            super::plan_outputs_named(root, &sources, &sources, &plain(out), format, &names)
        };
        assert_eq!(
            planned(Format::WebP),
            [
                Ok(PathBuf::from("/photos/optimized/SKU-1_main.webp")),
                Ok(PathBuf::from("/photos/optimized/SKU-1_main-png.webp")),
                Ok(PathBuf::from("/photos/optimized/raw/c.webp")),
            ]
        );
        assert_eq!(
            planned(Format::Same)[0],
            Ok(PathBuf::from("/photos/optimized/SKU-1_main.jpg")),
            "a kept format keeps the source extension"
        );
    }

    /// The bug this exists to stop: `shot.jpg` and `shot.png` both asked for
    /// `optimized/shot.webp`, one silently replaced the other, and the run still
    /// reported two conversions and a total that counted bytes no longer on disk.
    #[test]
    fn two_sources_never_claim_one_output() {
        let root = Path::new("/photos");
        let out = Path::new("/photos/optimized");
        let sources = [
            PathBuf::from("/photos/shot.jpg"),
            PathBuf::from("/photos/shot.png"),
            PathBuf::from("/photos/album/shot.png"),
            PathBuf::from("/photos/shot.webp"),
        ];

        let planned = plan_outputs(root, &sources, &sources, out, Format::WebP);
        assert_eq!(
            planned,
            [
                Ok(PathBuf::from("/photos/optimized/shot.webp")),
                Ok(PathBuf::from("/photos/optimized/shot-png.webp")),
                Ok(PathBuf::from("/photos/optimized/album/shot.webp")),
                Ok(PathBuf::from("/photos/optimized/shot-webp.webp")),
            ],
            "the first claim keeps the plain name, a subfolder is not a clash"
        );
    }

    /// Names that differ only in case are two files on Linux and one on macOS, so they
    /// count as a clash either way. Three of them exhaust the extension suffix and
    /// reach the numbered fallback.
    #[test]
    fn case_alone_is_a_clash_and_a_taken_suffix_gets_numbered() {
        let sources = [
            PathBuf::from("/p/a.png"),
            PathBuf::from("/p/A.png"),
            PathBuf::from("/p/a.PNG"),
        ];

        let planned = plan_outputs(
            Path::new("/p"),
            &sources,
            &sources,
            Path::new("/p/out"),
            Format::WebP,
        );
        let names: Vec<String> = planned
            .iter()
            .map(|path| {
                path.as_ref()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(names, ["a-png-2.webp", "A.webp", "a-png.webp"]);
    }

    #[test]
    fn collision_ownership_does_not_follow_the_input_order() {
        let root = Path::new("/photos");
        let out = Path::new("/photos/optimized");
        let sources = [
            PathBuf::from("/photos/shot.png"),
            PathBuf::from("/photos/shot.jpg"),
        ];
        let forward = plan_outputs(root, &sources, &sources, out, Format::WebP);
        let reversed_sources = [sources[1].clone(), sources[0].clone()];
        let reversed = plan_outputs(
            root,
            &reversed_sources,
            &reversed_sources,
            out,
            Format::WebP,
        );

        assert_eq!(forward[0], reversed[1]);
        assert_eq!(forward[1], reversed[0]);
    }

    /// A part-written file must never be left looking like a finished one.
    #[test]
    fn a_conversion_leaves_no_partial_file_behind() {
        let dir = temp_dir("atomic");
        let source = dir.join("in.png");
        photo(64, 64).save(&source).unwrap();
        let written = dir.join("out").join("in.webp");

        convert_to(
            &dir,
            &source,
            &written,
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
        )
        .expect("conversion runs");

        let leftovers: Vec<_> = std::fs::read_dir(dir.join("out"))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".part"))
            .collect();
        assert!(leftovers.is_empty(), "found {leftovers:?}");
    }

    #[cfg(unix)]
    #[test]
    fn conversion_refuses_a_symlinked_output_folder() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("output-symlink");
        let outside = temp_dir("output-symlink-outside");
        let source = dir.join("in.png");
        photo(32, 32).save(&source).unwrap();
        symlink(&outside, dir.join("optimized")).unwrap();

        assert!(
            convert_to(
                &dir,
                &source,
                &dir.join("optimized/in.webp"),
                Format::WebP,
                Quality::lossy(80.),
                MaxEdge::FULL,
            )
            .is_err()
        );
        assert!(!outside.join("in.webp").exists());
    }

    /// A symlink swapped into an ancestor above the output root between planning
    /// and staging must fail the write, not redirect it. Installing the alias
    /// before the first walk does not prove this: only a swap between the two
    /// walks does.
    #[cfg(unix)]
    #[test]
    fn a_late_unix_ancestor_above_output_root_blocks_the_write() {
        use std::os::unix::fs::symlink;

        let base = temp_dir("late-unix-ancestor");
        let ancestor = base.join("ancestor");
        let output_root = ancestor.join("out");
        let external = base.join("external");
        std::fs::create_dir(&ancestor).unwrap();
        std::fs::create_dir(&output_root).unwrap();
        std::fs::create_dir(&external).unwrap();
        let written = output_root.join("sub").join("a.webp");
        let mut partial_os = written.clone().into_os_string();
        partial_os.push(format!(".{}.part", std::process::id()));
        let partial = PathBuf::from(partial_os);

        let result = super::write_inner_with_hook(&output_root, &written, b"bytes", None, || {
            std::fs::remove_dir_all(&ancestor).unwrap();
            symlink(&external, &ancestor).unwrap();
        });
        assert_eq!(result, Err(Failure::UnsafeOutputPath));
        assert!(!written.exists(), "final must be absent");
        assert!(!partial.exists(), ".part must be absent");
        assert!(
            !external.join("out").join("sub").join("a.webp").exists(),
            "external target must be absent"
        );
        assert!(
            !external
                .join("out")
                .join("sub")
                .join(format!("a.webp.{}.part", std::process::id()))
                .exists(),
            "external partial must be absent"
        );
        let _ = std::fs::remove_file(&ancestor);
    }

    #[cfg(windows)]
    #[test]
    fn a_late_windows_ancestor_above_output_root_blocks_the_write() {
        let base = temp_dir("late-windows-ancestor");
        let ancestor = base.join("ancestor");
        let output_root = ancestor.join("out");
        let external = base.join("external");
        std::fs::create_dir(&ancestor).unwrap();
        std::fs::create_dir(&output_root).unwrap();
        std::fs::create_dir(&external).unwrap();
        let written = output_root.join("sub").join("a.webp");
        let mut partial_os = written.clone().into_os_string();
        partial_os.push(format!(".{}.part", std::process::id()));
        let partial = PathBuf::from(partial_os);

        let result = super::write_inner_with_hook(&output_root, &written, b"bytes", None, || {
            std::fs::remove_dir_all(&ancestor).unwrap();
            let status = std::process::Command::new("cmd")
                .args([
                    "/C",
                    "mklink",
                    "/J",
                    ancestor.to_str().unwrap(),
                    external.to_str().unwrap(),
                ])
                .status()
                .unwrap();
            assert!(status.success());
        });
        assert_eq!(result, Err(Failure::UnsafeOutputPath));
        assert!(!written.exists(), "final must be absent");
        assert!(!partial.exists(), ".part must be absent");
        assert!(
            !external.join("out").join("sub").join("a.webp").exists(),
            "external target must be absent"
        );
        let _ = std::fs::remove_dir(&ancestor);
    }

    #[cfg(unix)]
    #[test]
    fn conversion_refuses_a_symlinked_partial_file() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("part-symlink");
        let out = dir.join("optimized");
        let source = dir.join("in.png");
        let output = out.join("in.webp");
        let victim = dir.join("victim");
        photo(32, 32).save(&source).unwrap();
        std::fs::create_dir(&out).unwrap();
        std::fs::write(&victim, b"keep me").unwrap();
        symlink(
            &victim,
            out.join(format!("in.webp.{}.part", std::process::id())),
        )
        .unwrap();

        assert!(
            convert_to(
                &out,
                &source,
                &output,
                Format::WebP,
                Quality::lossy(80.),
                MaxEdge::FULL,
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep me");
    }

    /// The destination people actually choose is somewhere else entirely — a staging
    /// directory, a share, a build tree. Measuring the target against the audited root
    /// refused every one of those files and had no reason to give for it.
    #[test]
    fn conversion_into_a_folder_outside_the_audited_root_writes_every_file() {
        let root = temp_dir("external-source");
        let outside = temp_dir("external-output");
        std::fs::create_dir(root.join("album")).unwrap();
        let sources = [root.join("one.png"), root.join("album").join("two.png")];
        for source in &sources {
            photo(48, 48).save(source).unwrap();
        }

        let context = crate::settings::Output::Folder(outside)
            .context(&root)
            .expect("an external output folder establishes");
        assert!(!context.output_root().starts_with(&root));

        let written = parking_lot::Mutex::new(Vec::new());
        let planned = plan_outputs(
            &root,
            &sources,
            &sources,
            context.output_root(),
            Format::WebP,
        );
        convert_each(
            &root,
            &sources,
            &planned,
            &plain(context.output_root()),
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
            |_, converted| {
                written
                    .lock()
                    .push(converted.expect("the file converts").written);
            },
        );

        let mut written = written.into_inner();
        written.sort();
        assert_eq!(
            written,
            [
                context.output_root().join("album").join("two.webp"),
                context.output_root().join("one.webp"),
            ]
        );
        assert!(written.iter().all(|path| path.is_file()));
    }

    /// A `.part` on the staging name used to fail that file for good, with nothing on
    /// the toast to say what was in the way. The staging name now carries this process
    /// id, so anything already sitting on it belongs to someone else.
    #[test]
    fn a_partial_file_this_run_did_not_create_is_named_and_left_alone() {
        let dir = temp_dir("stale-part");
        let out = dir.join("optimized");
        let source = dir.join("in.png");
        photo(32, 32).save(&source).unwrap();
        std::fs::create_dir(&out).unwrap();
        let blocker = out.join(format!("in.webp.{}.part", std::process::id()));
        std::fs::write(&blocker, b"not written by this run").unwrap();

        let failure = convert_to(
            &out,
            &source,
            &out.join("in.webp"),
            Format::WebP,
            Quality::lossy(80.),
            MaxEdge::FULL,
        )
        .expect_err("a partial file this run did not create blocks the write");

        assert_eq!(failure, Failure::StalePartial(blocker.clone()));
        assert!(
            failure
                .reason()
                .expect("the failure is named")
                .contains(&blocker.display().to_string())
        );
        assert_eq!(std::fs::read(&blocker).unwrap(), b"not written by this run");
    }

    /// Writing into a folder that holds the batch let `a.png` land on the source
    /// `a.webp`, and the run reported the destroyed original as a saving.
    #[test]
    fn a_planned_output_never_claims_a_source_of_the_batch() {
        let root = Path::new("/photos");
        let sources = [
            PathBuf::from("/photos/a.png"),
            PathBuf::from("/photos/a.webp"),
            PathBuf::from("/photos/b.png"),
        ];

        let planned = plan_outputs(root, &sources, &sources, root, Format::WebP);

        assert_eq!(
            planned,
            [
                Err(Failure::OverwritesSource),
                Err(Failure::OverwritesSource),
                Ok(PathBuf::from("/photos/b.webp")),
            ],
            "a refused source claims no name and does not stop its siblings"
        );
    }

    /// Ticking one file and pointing the output at a subfolder of the same audit is
    /// how an original nobody selected gets overwritten: this run never had it in
    /// `sources`, so only the audited set can protect it.
    #[test]
    fn a_planned_output_never_claims_an_audited_file_left_unselected() {
        let root = Path::new("/photos");
        let selected = [PathBuf::from("/photos/x.png")];
        let audited = [
            PathBuf::from("/photos/x.png"),
            PathBuf::from("/photos/album/x.webp"),
        ];

        let planned = plan_outputs(
            root,
            &selected,
            &audited,
            Path::new("/photos/album"),
            Format::WebP,
        );

        assert_eq!(planned, [Err(Failure::OverwritesSource)]);
    }

    /// Everything replace mode needs for one file: where it lands, and where its
    /// original goes first.
    fn replace_run<'a>(root: &'a Path, backups: &'a Path) -> Destination<'a> {
        Destination {
            out_dir: root,
            backups: Some(backups),
            manifest: &EMPTY,
        }
    }

    /// One file converted the way a run converts it: recorded, backed up, then
    /// installed.
    fn convert_recorded(
        root: &Path,
        out_dir: &Path,
        source: &Path,
        written: &Path,
        backup: Option<&Backup>,
        quality: Quality,
    ) -> Result<Converted, Failure> {
        let stamp = crate::manifest::Stamp::new(Format::WebP, quality, MaxEdge::FULL);
        let recording = Recording {
            root,
            out_dir,
            stamp: &stamp,
            backup,
            ownership: Ownership::Legacy,
        };
        super::convert_to(
            out_dir,
            source,
            written,
            Some(&recording),
            Format::WebP,
            quality,
            MaxEdge::FULL,
        )
    }

    #[test]
    fn a_source_swapped_after_decode_is_not_moved_into_backup() {
        let dir = temp_dir("source-swapped-after-decode");
        let out = dir.join("optimized");
        std::fs::create_dir_all(&out).unwrap();
        let source = dir.join("source.png");
        photo(49, 48).save(&source).unwrap();
        let decoded = crate::scan::decode_for_conversion_with_identity(&source, MaxEdge::FULL)
            .expect("the source decodes");
        let encoded = encode(
            &decoded.image,
            Format::WebP,
            Quality::lossy(80.),
            decoded.profile.as_deref(),
        )
        .expect("the output encodes");
        let identity = decoded.identity;
        photo(48, 48).save(&source).unwrap();
        let stamp = crate::manifest::Stamp::new(Format::WebP, Quality::lossy(80.), MaxEdge::FULL);
        let recording = Recording {
            root: &dir,
            out_dir: &out,
            stamp: &stamp,
            backup: None,
            ownership: Ownership::Legacy,
        };

        assert_eq!(
            write_recorded(
                &out,
                &source,
                &out.join("source.webp"),
                &encoded,
                &recording,
                &identity,
            ),
            Err(Failure::SourceChanged)
        );
        assert!(source.is_file(), "the replacement stays in place");
        assert!(!out.join("source.webp").exists());
        assert!(crate::manifest::load(&out).outputs.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_edited_output_with_the_same_stats_is_not_overwritten() {
        let dir = temp_dir("output-same-stats");
        let out = dir.join("optimized");
        std::fs::create_dir_all(&out).unwrap();
        let source = dir.join("source.png");
        photo(56, 56).save(&source).unwrap();
        let written = out.join("source.webp");
        convert_recorded(&dir, &out, &source, &written, None, Quality::lossy(80.))
            .expect("the first run converts");
        assert!(crate::manifest::load(&out).outputs[0].output_hash.is_some());
        let mut edited = std::fs::read(&written).unwrap();
        let modified = std::fs::metadata(&written).unwrap().modified().unwrap();
        edited[0] ^= 1;
        std::fs::write(&written, &edited).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&written)
            .unwrap()
            .set_modified(modified)
            .unwrap();

        let refused = convert_recorded(&dir, &out, &source, &written, None, Quality::lossy(80.));
        assert_eq!(refused, Err(Failure::OutputChanged));
        assert_eq!(std::fs::read(&written).unwrap(), edited);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn an_output_edited_after_planning_is_refused_before_the_manifest_claim() {
        let dir = temp_dir("output-edited-after-plan");
        let out = dir.join("optimized");
        std::fs::create_dir_all(&out).unwrap();
        let source = dir.join("source.png");
        photo(56, 56).save(&source).unwrap();
        let written = out.join("source.webp");
        convert_recorded(&dir, &out, &source, &written, None, Quality::lossy(80.))
            .expect("the first run converts");
        let mut edited = std::fs::read(&written).unwrap();
        edited[0] ^= 1;
        let modified = std::fs::metadata(&written).unwrap().modified().unwrap();
        let decoded = crate::scan::decode_for_conversion_with_identity(&source, MaxEdge::FULL)
            .expect("the source decodes");
        let identity = decoded.identity;
        let stamp = crate::manifest::Stamp::new(Format::WebP, Quality::lossy(80.), MaxEdge::FULL);
        let recording = Recording {
            root: &dir,
            out_dir: &out,
            stamp: &stamp,
            backup: None,
            ownership: Ownership::Legacy,
        };

        let failure = write_inner_with_hook(
            &out,
            &written,
            b"replacement",
            Some((&source, &recording, &identity)),
            || {
                std::fs::write(&written, &edited).unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&written)
                    .unwrap()
                    .set_modified(modified)
                    .unwrap();
            },
        );
        assert_eq!(failure, Err(Failure::OutputChanged));
        assert_eq!(std::fs::read(&written).unwrap(), edited);
        assert_eq!(crate::manifest::load(&out).outputs.len(), 1);
        assert!(stray_parts(&out).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn write_webp(path: &Path, image: &DynamicImage) {
        let encoded = encode(image, Format::WebP, Quality::lossy(80.), None).expect("WebP encodes");
        std::fs::write(path, encoded).unwrap();
    }

    fn stray_parts(dir: &Path) -> Vec<std::ffi::OsString> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|item| item.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".part"))
            .collect()
    }

    #[test]
    fn replace_mode_writes_beside_the_source_and_backs_the_original_up() {
        let dir = temp_dir("replace-in-place");
        let source = dir.join("shot.png");
        photo(64, 64).save(&source).unwrap();
        let original = std::fs::read(&source).unwrap();
        assert!(!original.is_empty(), "the fixture is a real file");

        let backups = crate::manifest::backup_root(&dir);
        let destination = replace_run(&dir, &backups);
        let sources = [source.clone()];
        let planned = super::plan_outputs(&dir, &sources, &sources, &destination, Format::WebP);
        assert_eq!(planned, [Ok(dir.join("shot.webp"))]);
        let written = planned[0].clone().unwrap();
        let backup = destination
            .backup(&dir, &source)
            .expect("replace mode names a backup");
        assert!(backup.moved, "the first run is the one that moves it");

        let converted = convert_recorded(
            &dir,
            &dir,
            &source,
            &written,
            Some(&backup),
            Quality::lossy(80.),
        )
        .expect("the file converts in place");

        assert!(converted.bytes > 0);
        assert!(written.is_file(), "the output took the source's folder");
        assert!(!source.exists(), "the original left its own name");
        assert_eq!(
            std::fs::read(&backup.path).unwrap(),
            original,
            "the original is kept byte for byte"
        );
        let recorded = crate::manifest::load(&dir);
        assert_eq!(recorded.outputs.len(), 1);
        assert_eq!(
            recorded.outputs[0].backup.as_deref(),
            Some(Path::new("shot.png"))
        );
        assert_eq!(
            recorded.outputs[0].output_bytes,
            std::fs::metadata(&written).unwrap().len(),
            "the record measures the file that landed"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Whether `dir` tells `a` from `A`. Tests of case-only collisions are
    /// meaningless on a folder that cannot hold both names.
    fn case_sensitive(dir: &Path) -> bool {
        let probe = dir.join("case-probe");
        std::fs::write(&probe, b"x").unwrap();
        let sensitive = !dir.join("CASE-PROBE").exists();
        let _ = std::fs::remove_file(&probe);
        sensitive
    }

    #[test]
    fn a_case_twin_is_not_the_sources_own_name() {
        let dir = temp_dir("case-twin-own-name");
        if !case_sensitive(&dir) {
            // Case-insensitive filesystems (default macOS APFS) cannot hold
            // `Photo.WEBP` and `Photo.webp` as two files, so this collision
            // cannot occur here; Linux CI carries the real coverage.
            std::fs::remove_dir_all(dir).unwrap();
            return;
        }
        let source = dir.join("Photo.WEBP");
        std::fs::write(
            &source,
            encode(&photo(32, 32), Format::WebP, Quality::lossy(80.), None).unwrap(),
        )
        .unwrap();
        let distinct = dir.join("Photo.webp");
        std::fs::write(&distinct, b"somebody else").unwrap();

        let backups = crate::manifest::backup_root(&dir);
        let destination = replace_run(&dir, &backups);
        let sources = [source.clone()];
        let audited = [source.clone(), distinct.clone()];
        let planned = super::plan_outputs(&dir, &sources, &audited, &destination, Format::WebP);

        assert_ne!(planned[0], Ok(dir.join("Photo.webp")));
        if let Ok(written) = &planned[0] {
            let backup = destination
                .backup(&dir, &source)
                .expect("replace mode names a backup");
            let _ = convert_recorded(
                &dir,
                &dir,
                &source,
                written,
                Some(&backup),
                Quality::lossy(80.),
            );
        }
        assert_eq!(std::fs::read(&distinct).unwrap(), b"somebody else");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_case_twin_missing_from_the_audit_is_still_refused() {
        let dir = temp_dir("case-twin-missing-from-audit");
        if !case_sensitive(&dir) {
            // See `a_case_twin_is_not_the_sources_own_name`: this collision cannot
            // occur on a case-insensitive disk.
            std::fs::remove_dir_all(dir).unwrap();
            return;
        }
        let source = dir.join("Photo.WEBP");
        std::fs::write(
            &source,
            encode(&photo(32, 32), Format::WebP, Quality::lossy(80.), None).unwrap(),
        )
        .unwrap();
        let distinct = dir.join("Photo.webp");
        std::fs::write(&distinct, b"somebody else").unwrap();

        let backups = crate::manifest::backup_root(&dir);
        let destination = replace_run(&dir, &backups);
        let backup = destination
            .backup(&dir, &source)
            .expect("replace mode names a backup");
        let written = dir.join("Photo.webp");

        // Simulates a file the scan couldn't read: it never reaches `audited`, so
        // only `output_guard`'s own-name check stands between it and the write.
        let result = convert_recorded(
            &dir,
            &dir,
            &source,
            &written,
            Some(&backup),
            Quality::lossy(80.),
        );

        assert_eq!(result, Err(Failure::OutputChanged));
        assert_eq!(std::fs::read(&distinct).unwrap(), b"somebody else");
        assert!(source.is_file(), "the source is still at its own name");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_case_only_rename_on_its_own_still_writes() {
        let dir = temp_dir("case-only-rename-on-its-own");
        if !case_sensitive(&dir) {
            // See `a_case_twin_is_not_the_sources_own_name`: nothing to prove
            // separately from that test when the disk cannot hold two spellings.
            std::fs::remove_dir_all(dir).unwrap();
            return;
        }
        let source = dir.join("Photo.WEBP");
        let original = encode(&photo(32, 32), Format::WebP, Quality::lossy(80.), None).unwrap();
        std::fs::write(&source, &original).unwrap();

        let backups = crate::manifest::backup_root(&dir);
        let destination = replace_run(&dir, &backups);
        let sources = [source.clone()];
        let planned = super::plan_outputs(&dir, &sources, &sources, &destination, Format::WebP);
        assert_eq!(planned, [Ok(dir.join("Photo.webp"))]);
        let written = planned[0].clone().unwrap();
        let backup = destination
            .backup(&dir, &source)
            .expect("replace mode names a backup");

        let converted = convert_recorded(
            &dir,
            &dir,
            &source,
            &written,
            Some(&backup),
            Quality::lossy(80.),
        );
        assert!(
            converted.is_ok(),
            "a source that converts back to its own name under a different case still writes"
        );
        assert_eq!(std::fs::read(&backup.path).unwrap(), original);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replace_mode_never_recycles_an_unrecorded_older_file() {
        let dir = temp_dir("replace-never-recycles-unrecorded-older");
        let source = dir.join("photo.png");
        photo(64, 64).save(&source).unwrap();
        let written = dir.join("photo.webp");
        std::fs::write(&written, b"not an image").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&written)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
            .unwrap();

        let backups = crate::manifest::backup_root(&dir);
        let destination = replace_run(&dir, &backups);
        let backup = destination
            .backup(&dir, &source)
            .expect("replace mode names a backup");

        // No manifest exists yet, and the destination predates the source, which
        // is exactly the pre-manifest legacy case `output_guard` otherwise
        // recycles. In replace mode the destination is the folder of originals
        // itself, so that legacy rule must not apply here.
        let result = convert_recorded(
            &dir,
            &dir,
            &source,
            &written,
            Some(&backup),
            Quality::lossy(80.),
        );

        assert_eq!(result, Err(Failure::OutputChanged));
        assert_eq!(std::fs::read(&written).unwrap(), b"not an image");
        assert!(source.is_file(), "the source is still at its own name");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_optimized_folder_keeps_its_legacy_timestamp_rule() {
        let dir = temp_dir("optimized-keeps-legacy-timestamp-rule");
        let out = dir.join(crate::scan::OUTPUT_DIR);
        std::fs::create_dir_all(&out).unwrap();
        let source = dir.join("photo.png");
        photo(64, 64).save(&source).unwrap();
        let written = out.join("photo.webp");
        std::fs::write(&written, b"not an image").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&written)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
            .unwrap();

        let converted = convert_recorded(&dir, &out, &source, &written, None, Quality::lossy(80.));

        assert!(
            converted.is_ok(),
            "a stale unrecorded output in optimized/ is still recycled"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The record has to be on disk while the run is still going. A machine that
    /// dies after four hundred of five hundred files has four hundred originals in
    /// the backup, and a record written at the end would describe none of them.
    #[test]
    fn every_file_is_recorded_before_the_run_that_wrote_it_ends() {
        let dir = temp_dir("record-during-run");
        let out = dir.join(crate::scan::OUTPUT_DIR);
        let sources: Vec<PathBuf> = (0..4)
            .map(|index| {
                let path = dir.join(format!("shot-{index}.png"));
                photo(48, 48).save(&path).unwrap();
                path
            })
            .collect();

        let seen = parking_lot::Mutex::new(Vec::new());
        // JPEG XL runs one file at a time, so "how many records are on disk" is
        // exactly "how far along the run is" and the count can be pinned.
        let planned = plan_outputs(&dir, &sources, &sources, &out, Format::JpegXl);
        convert_each(
            &dir,
            &sources,
            &planned,
            &plain(&out),
            Format::JpegXl,
            Quality::lossy(80.),
            MaxEdge::FULL,
            |_, converted| {
                converted.expect("the file converts");
                // Read back from disk, not from anything the run is holding.
                seen.lock().push(crate::manifest::load(&out).outputs.len());
            },
        );

        let seen = seen.into_inner();
        assert_eq!(seen.len(), 4);
        // `convert_each` reports one file at a time, in the order they land, so
        // the record on disk is exactly as long as the run is far along.
        for (index, recorded) in seen.iter().enumerate() {
            assert_eq!(
                *recorded,
                index + 1,
                "file {} was recorded before it reported: {seen:?}",
                index + 1
            );
        }
        assert_eq!(crate::manifest::load(&out).outputs.len(), 4);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A backup that flattened the tree would put two `shot.png` from two albums on
    /// one name, and the second would be the one that survived.
    #[test]
    fn the_backup_mirrors_the_folder_each_original_was_in() {
        let dir = temp_dir("replace-mirror");
        let album = dir.join("album").join("2019");
        std::fs::create_dir_all(&album).unwrap();
        let source = album.join("shot.png");
        photo(48, 48).save(&source).unwrap();

        let backups = crate::manifest::backup_root(&dir);
        let destination = replace_run(&dir, &backups);
        let backup = destination.backup(&dir, &source).unwrap();
        assert_eq!(
            backup.path,
            dir.join(crate::scan::BACKUP_DIR)
                .join("album")
                .join("2019")
                .join("shot.png")
        );

        convert_recorded(
            &dir,
            &dir,
            &source,
            &output_path(&dir, &source, &dir, Format::WebP),
            Some(&backup),
            Quality::lossy(80.),
        )
        .expect("the nested file converts");

        assert!(
            backup.path.is_file(),
            "the original is under its own folders"
        );
        assert!(album.join("shot.webp").is_file());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The undo the whole mode rests on. One source changes name on the way out and
    /// one keeps it, because the WebP-to-WebP case is the one where removing the
    /// output after the restore would delete the original again.
    #[test]
    fn restoring_puts_every_original_back_byte_for_byte_and_removes_what_replaced_it() {
        let dir = temp_dir("replace-restore");
        std::fs::create_dir_all(dir.join("album")).unwrap();
        let png = dir.join("album").join("shot.png");
        let webp = dir.join("kept.webp");
        photo(64, 64).save(&png).unwrap();
        write_webp(&webp, &photo(80, 40));
        let originals: Vec<Vec<u8>> = [&png, &webp]
            .iter()
            .map(|path| std::fs::read(path).unwrap())
            .collect();

        let backups = crate::manifest::backup_root(&dir);
        let destination = replace_run(&dir, &backups);
        let sources = [png.clone(), webp.clone()];
        let planned = super::plan_outputs(&dir, &sources, &sources, &destination, Format::WebP);
        assert_eq!(
            planned,
            [Ok(dir.join("album").join("shot.webp")), Ok(webp.clone())],
            "a WebP converted to WebP writes its own name back"
        );

        for (source, written) in sources.iter().zip(&planned) {
            let backup = destination.backup(&dir, source).unwrap();
            convert_recorded(
                &dir,
                &dir,
                source,
                &written.clone().unwrap(),
                Some(&backup),
                Quality::lossy(60.),
            )
            .expect("the file converts");
        }
        assert!(!png.exists() && dir.join("album").join("shot.webp").is_file());
        assert_ne!(
            std::fs::read(&webp).unwrap(),
            originals[1],
            "the WebP was really re-encoded over its own name"
        );

        let restored = crate::manifest::restore(&dir);
        assert!(
            restored.failures.is_empty(),
            "nothing refused: {:?}",
            restored.failures
        );
        assert_eq!(
            restored.restored,
            vec![webp.clone(), png.clone()],
            "the newest run is undone first"
        );
        assert_eq!(std::fs::read(&png).unwrap(), originals[0]);
        assert_eq!(std::fs::read(&webp).unwrap(), originals[1]);
        assert!(
            !dir.join("album").join("shot.webp").exists(),
            "the file that replaced the original is gone"
        );
        assert!(!backups.exists(), "the emptied backup does not linger");
        assert!(!crate::manifest::path(&dir).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The bug the run record exists for: a later run converting `shot.jpg` used to
    /// walk over the `shot.webp` an earlier one made from `shot.png`, and report the
    /// destroyed file as a saving. It gets a name of its own instead.
    #[test]
    fn a_name_an_earlier_run_wrote_from_another_source_is_never_overwritten() {
        let dir = temp_dir("manifest-claim");
        let out = dir.join(crate::scan::OUTPUT_DIR);
        let png = dir.join("shot.png");
        let jpg = dir.join("shot.jpg");
        photo(40, 40).save(&png).unwrap();
        photo(40, 40).save(&jpg).unwrap();
        let audited = [png.clone(), jpg.clone()];

        let first = super::plan_outputs(
            &dir,
            std::slice::from_ref(&png),
            &audited,
            &plain(&out),
            Format::WebP,
        );
        let written = first[0].clone().expect("the first run claims the name");
        convert_recorded(&dir, &out, &png, &written, None, Quality::lossy(80.))
            .expect("the first run converts");
        let kept = std::fs::read(&written).unwrap();

        let recorded = crate::manifest::load(&out);
        assert_eq!(recorded.outputs.len(), 1, "the first run recorded itself");
        let destination = Destination {
            out_dir: &out,
            backups: None,
            manifest: &recorded,
        };
        let second = super::plan_outputs(
            &dir,
            std::slice::from_ref(&jpg),
            &audited,
            &destination,
            Format::WebP,
        );

        assert_eq!(
            second,
            [Ok(out.join("shot-jpg.webp"))],
            "the second source is renamed around the name it does not own"
        );
        assert_eq!(
            std::fs::read(&written).unwrap(),
            kept,
            "the earlier run's output is untouched"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A claim on a file somebody has since deleted is not a reason to rename
    /// anything: the name is free again.
    #[test]
    fn a_record_for_an_output_that_is_gone_claims_nothing() {
        let dir = temp_dir("manifest-ghost");
        let out = dir.join(crate::scan::OUTPUT_DIR);
        let png = dir.join("shot.png");
        let jpg = dir.join("shot.jpg");
        photo(32, 32).save(&png).unwrap();
        photo(32, 32).save(&jpg).unwrap();

        let written = out.join("shot.webp");
        convert_recorded(&dir, &out, &png, &written, None, Quality::lossy(80.))
            .expect("the first run converts");
        std::fs::remove_file(&written).unwrap();

        let recorded = crate::manifest::load(&out);
        assert_eq!(recorded.outputs.len(), 1, "the record is still there");
        let destination = Destination {
            out_dir: &out,
            backups: None,
            manifest: &recorded,
        };
        let planned = super::plan_outputs(
            &dir,
            std::slice::from_ref(&jpg),
            &[png, jpg.clone()],
            &destination,
            Format::WebP,
        );
        assert_eq!(planned, [Ok(written)]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Its own output is the one file a source may always replace, or nothing could
    /// ever be converted twice.
    #[test]
    fn a_rerun_from_the_same_source_replaces_its_own_output() {
        let dir = temp_dir("manifest-rerun");
        let out = dir.join(crate::scan::OUTPUT_DIR);
        let source = dir.join("shot.png");
        photo(120, 120).save(&source).unwrap();
        let sources = [source.clone()];

        let mut sizes = Vec::new();
        for quality in [90., 20.] {
            let recorded = crate::manifest::load(&out);
            let destination = Destination {
                out_dir: &out,
                backups: None,
                manifest: &recorded,
            };
            let planned = super::plan_outputs(&dir, &sources, &sources, &destination, Format::WebP);
            assert_eq!(planned, [Ok(out.join("shot.webp"))]);
            let converted = convert_recorded(
                &dir,
                &out,
                &source,
                &planned[0].clone().unwrap(),
                None,
                Quality::lossy(quality),
            )
            .expect("the rerun converts");
            sizes.push(converted.bytes);
        }

        assert!(
            sizes[1] < sizes[0],
            "the second run really rewrote the file: {sizes:?}"
        );
        let recorded = crate::manifest::load(&out);
        assert_eq!(recorded.outputs.last().unwrap().quality, "q20");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A folder replaced twice is a chain: the second run's source is the first
    /// run's output, the original at the head of the chain is already safe, and a
    /// second backup of a derived file would only get in the way.
    #[test]
    fn a_second_replace_run_reuses_the_first_runs_backup_and_still_restores_the_original() {
        let dir = temp_dir("replace-chain");
        let source = dir.join("shot.png");
        photo(96, 96).save(&source).unwrap();
        let original = std::fs::read(&source).unwrap();
        let backups = crate::manifest::backup_root(&dir);
        let written = dir.join("shot.webp");

        let mut sizes = Vec::new();
        for (index, quality) in [90., 20.].into_iter().enumerate() {
            let recorded = crate::manifest::load(&dir);
            let destination = Destination {
                out_dir: &dir,
                backups: Some(&backups),
                manifest: &recorded,
            };
            let current = if index == 0 {
                source.clone()
            } else {
                written.clone()
            };
            let sources = [current.clone()];
            let planned = super::plan_outputs(&dir, &sources, &sources, &destination, Format::WebP);
            assert_eq!(planned, [Ok(written.clone())], "run {index} keeps the name");
            let backup = destination.backup(&dir, &current).unwrap();
            assert_eq!(
                backup.path,
                backups.join("shot.png"),
                "both runs point at the one original"
            );
            assert_eq!(backup.moved, index == 0, "only the first run moves it");
            sizes.push(
                convert_recorded(
                    &dir,
                    &dir,
                    &current,
                    &written,
                    Some(&backup),
                    Quality::lossy(quality),
                )
                .expect("the chained run converts")
                .bytes,
            );
        }

        assert!(sizes[1] < sizes[0], "the second run rewrote it: {sizes:?}");
        assert_eq!(
            std::fs::read_dir(&backups).unwrap().count(),
            1,
            "the chain took one backup, not two"
        );

        let restored = crate::manifest::restore(&dir);
        assert!(
            restored.failures.is_empty(),
            "nothing refused: {:?}",
            restored.failures
        );
        assert_eq!(restored.restored, vec![source.clone()]);
        assert_eq!(
            std::fs::read(&source).unwrap(),
            original,
            "the file at the head of the chain is what comes back"
        );
        assert!(!written.exists(), "neither run's output survives the undo");
        assert!(!backups.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A chain link is only a link while the file on disk is still the output that
    /// run installed. Somebody who edited or replaced it since is holding an
    /// original of their own, and inheriting a backup for it would rename over the
    /// only copy of it there is.
    #[test]
    fn an_output_edited_between_two_replace_runs_is_backed_up_as_an_original_of_its_own() {
        let dir = temp_dir("replace-edited-between-runs");
        let backups = crate::manifest::backup_root(&dir);
        let png = dir.join("changes-name.png");
        let webp = dir.join("keeps-name.webp");
        photo(64, 64).save(&png).unwrap();
        write_webp(&webp, &photo(64, 64));

        // Run one: one source changes its name on the way out, one keeps it.
        for source in [png, webp.clone()] {
            let recorded = crate::manifest::load(&dir);
            let destination = Destination {
                out_dir: &dir,
                backups: Some(&backups),
                manifest: &recorded,
            };
            let backup = destination.backup(&dir, &source).unwrap();
            convert_recorded(
                &dir,
                &dir,
                &source,
                &output_path(&dir, &source, &dir, Format::WebP),
                Some(&backup),
                Quality::lossy(80.),
            )
            .expect("the first run converts");
        }

        // Somebody works on both outputs afterwards. Still images, still at the
        // same names, and no longer the files those runs installed.
        let changed = dir.join("changes-name.webp");
        write_webp(&changed, &photo(40, 40));
        write_webp(&webp, &photo(36, 36));
        let edits: Vec<Vec<u8>> = [&changed, &webp]
            .iter()
            .map(|path| std::fs::read(path).unwrap())
            .collect();

        let recorded = crate::manifest::load(&dir);
        let destination = Destination {
            out_dir: &dir,
            backups: Some(&backups),
            manifest: &recorded,
        };

        // Its backup name is free, so the edit is kept like any other original.
        let fresh = destination.backup(&dir, &changed).unwrap();
        assert!(fresh.moved, "an edited file is nobody's output any more");
        assert_eq!(fresh.path, backups.join("changes-name.webp"));
        convert_recorded(
            &dir,
            &dir,
            &changed,
            &changed,
            Some(&fresh),
            Quality::lossy(30.),
        )
        .expect("the second run converts the edited file");
        assert_eq!(
            std::fs::read(&fresh.path).unwrap(),
            edits[0],
            "the edit was kept, not renamed over"
        );

        // This one's backup name is taken by the original it replaced, so there is
        // nowhere to keep the edit and the run refuses it by name.
        let taken = destination.backup(&dir, &webp).unwrap();
        assert!(taken.moved);
        let refused = convert_recorded(&dir, &dir, &webp, &webp, Some(&taken), Quality::lossy(30.));
        assert_eq!(refused, Err(Failure::BackupOccupied(taken.path)));
        assert_eq!(
            std::fs::read(&webp).unwrap(),
            edits[1],
            "the edit is untouched"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A record goes down before the original moves, so a file that fails after
    /// that leaves a claim on a name it never took. Left standing, the undo reads
    /// it as a file to delete and an original to look for, and fails the real
    /// record beside it.
    #[test]
    fn a_run_that_fails_after_its_record_takes_the_record_back() {
        let dir = temp_dir("replace-phantom-record");
        let backups = crate::manifest::backup_root(&dir);
        let source = dir.join("shot.png");
        photo(64, 64).save(&source).unwrap();
        let original = std::fs::read(&source).unwrap();

        let first = Backup {
            path: backups.join("shot.png"),
            moved: true,
        };
        convert_recorded(
            &dir,
            &dir,
            &source,
            &dir.join("shot.webp"),
            Some(&first),
            Quality::lossy(80.),
        )
        .expect("the first run converts");
        assert_eq!(crate::manifest::load(&dir).outputs.len(), 1);

        // A new file arrives under the name the original had.
        photo(32, 32).save(&source).unwrap();
        let refused = convert_recorded(
            &dir,
            &dir,
            &source,
            &dir.join("shot-2.webp"),
            Some(&first),
            Quality::lossy(80.),
        );
        assert_eq!(refused, Err(Failure::BackupOccupied(first.path.clone())));
        assert!(
            !dir.join("shot-2.webp").exists(),
            "the refused run installed nothing"
        );
        assert_eq!(
            crate::manifest::load(&dir).outputs.len(),
            1,
            "and its record was taken back"
        );

        // The newcomer is standing on the slot, so the undo names the conflict and
        // keeps the original where it can still be reached.
        let blocked = crate::manifest::restore(&dir);
        assert!(blocked.restored.is_empty());
        assert_eq!(blocked.failures.len(), 1);
        assert!(
            blocked.failures[0].contains("already at"),
            "the refusal says what is in the way: {:?}",
            blocked.failures
        );
        assert!(first.path.is_file(), "the original is still recoverable");

        std::fs::remove_file(&source).unwrap();
        let restored = crate::manifest::restore(&dir);
        assert!(
            restored.failures.is_empty(),
            "nothing refused once the slot is free: {:?}",
            restored.failures
        );
        assert_eq!(restored.restored, vec![source.clone()]);
        assert_eq!(std::fs::read(&source).unwrap(), original);
        assert!(!dir.join("shot.webp").exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An earlier run's backup is the real original; this run's "original" is that
    /// run's output. Overwriting it would lose the only copy there is.
    #[test]
    fn a_backup_name_an_earlier_run_took_stops_the_file_and_keeps_the_older_original() {
        let dir = temp_dir("replace-backup-taken");
        let source = dir.join("shot.webp");
        write_webp(&source, &photo(48, 48));
        let backups = crate::manifest::backup_root(&dir);
        let backup = Backup {
            path: backups.join("shot.webp"),
            moved: true,
        };
        std::fs::create_dir_all(&backups).unwrap();
        std::fs::write(&backup.path, b"the original from the first run").unwrap();

        let refused = convert_recorded(
            &dir,
            &dir,
            &source,
            &source.clone(),
            Some(&backup),
            Quality::lossy(80.),
        );

        assert_eq!(refused, Err(Failure::BackupOccupied(backup.path.clone())));
        assert_eq!(
            std::fs::read(&backup.path).unwrap(),
            b"the original from the first run",
            "the older original is what stays"
        );
        assert!(source.is_file(), "the file this run refused is still there");
        assert!(stray_parts(&dir).is_empty(), "the stage was removed");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The install is the last thing that can fail, and by then the original is out
    /// of its own name. A folder left with a hole where an image was is worse than
    /// a file that would not convert, so the original goes back.
    #[test]
    fn an_install_that_fails_after_the_move_puts_the_original_back() {
        let dir = temp_dir("replace-install-fails");
        let source = dir.join("shot.png");
        photo(56, 56).save(&source).unwrap();
        let original = std::fs::read(&source).unwrap();
        // A directory standing on the output's name: the bytes stage fine and the
        // rename onto it cannot succeed.
        let written = dir.join("shot.webp");
        std::fs::create_dir(&written).unwrap();
        let backups = crate::manifest::backup_root(&dir);
        let backup = Backup {
            path: backups.join("shot.png"),
            moved: true,
        };

        let refused = convert_recorded(
            &dir,
            &dir,
            &source,
            &written,
            Some(&backup),
            Quality::lossy(80.),
        );

        assert_eq!(refused, Err(Failure::InstallFailed));
        assert!(
            Failure::InstallFailed.reason().is_some(),
            "the failure says what happened"
        );
        assert_eq!(
            std::fs::read(&source).unwrap(),
            original,
            "the original is back under its own name"
        );
        assert!(!backup.path.exists(), "and out of the backup again");
        assert!(stray_parts(&dir).is_empty(), "the stage was removed");

        // The record went down before the move, so one describes a file that was
        // never installed. An undo reads that as nothing to do rather than a
        // failure, and drops it.
        let restored = crate::manifest::restore(&dir);
        assert!(
            restored.failures.is_empty(),
            "nothing refused: {:?}",
            restored.failures
        );
        assert!(restored.restored.is_empty());
        assert_eq!(
            std::fs::read(&source).unwrap(),
            original,
            "and the original is still there afterwards"
        );
        assert!(
            written.is_dir(),
            "whatever blocked the install is not this app's to delete"
        );
        assert!(!crate::manifest::path(&dir).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A manifest arrives with whatever folder it was in. A line pointing outside
    /// that folder is a file this app must refuse to touch, not follow.
    #[test]
    fn a_record_whose_paths_leave_the_folder_is_refused_by_name_and_nothing_is_deleted() {
        let dir = temp_dir("manifest-untrusted");
        let folder = dir.join("downloaded");
        let outside = dir.join("secret.txt");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(&outside, b"not this app's business").unwrap();
        let bystander = folder.join("kept.png");
        photo(8, 8).save(&bystander).unwrap();

        let lines = [
            r#"{"source":"a.png","source_bytes":1,"source_modified":null,"output":"../secret.txt","output_bytes":1,"output_modified":null,"format":"webp","quality":"q80","max_edge":null,"written":0,"backup":"a.png"}"#,
            &format!(
                r#"{{"source":"a.png","source_bytes":1,"source_modified":null,"output":{},"output_bytes":1,"output_modified":null,"format":"webp","quality":"q80","max_edge":null,"written":0,"backup":"a.png"}}"#,
                serde_json::to_string(&outside).unwrap()
            ),
            r#"{"source":"a.png","source_bytes":1,"source_modified":null,"output":"a.webp","output_bytes":1,"output_modified":null,"format":"webp","quality":"q80","max_edge":null,"written":0,"backup":"../../secret.txt"}"#,
            "{ this line was torn off by a killed run",
        ];
        std::fs::write(crate::manifest::path(&folder), lines.join("\n")).unwrap();

        let loaded = crate::manifest::load(&folder);
        assert!(loaded.outputs.is_empty(), "no record is trusted");
        assert_eq!(
            loaded.rejected.len(),
            3,
            "each bad record is named: {:?}",
            loaded.rejected
        );
        assert_eq!(
            crate::manifest::restorable(&folder),
            0,
            "and none of them offers an undo"
        );

        let restored = crate::manifest::restore(&folder);
        assert!(restored.restored.is_empty());
        assert_eq!(restored.failures.len(), 3);
        assert!(
            restored
                .failures
                .iter()
                .all(|failure| failure.contains(crate::manifest::NAME)),
            "the report says which lines: {:?}",
            restored.failures
        );
        assert!(
            outside.is_file(),
            "the file outside the folder is untouched"
        );
        assert!(bystander.is_file());
        // The refused lines are the only evidence of what was claimed here, so
        // the undo leaves them where they are rather than tidying them away.
        assert_eq!(
            crate::manifest::load(&folder).rejected.len(),
            3,
            "the report can be read again"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A full disk, or a share that does not honour `O_APPEND` atomically, can
    /// leave a line with no newline on the end — and it need not be the last one
    /// written. The next record must not disappear into it.
    #[test]
    fn a_torn_line_never_swallows_the_record_after_it() {
        let dir = temp_dir("manifest-torn-line");
        let out = dir.join(crate::scan::OUTPUT_DIR);
        let source = dir.join("shot.png");
        photo(32, 32).save(&source).unwrap();
        let written = out.join("shot.webp");
        convert_recorded(&dir, &out, &source, &written, None, Quality::lossy(80.))
            .expect("the first run converts");

        // Half a line, exactly as a disk that filled up would leave it.
        let torn = {
            let whole = std::fs::read_to_string(crate::manifest::path(&out)).unwrap();
            let mut torn = whole.clone();
            torn.push_str(&whole[..whole.len() / 2]);
            torn
        };
        std::fs::write(crate::manifest::path(&out), &torn).unwrap();
        assert_eq!(
            crate::manifest::load(&out).outputs.len(),
            1,
            "the torn half is stepped over"
        );

        let second = dir.join("other.png");
        photo(24, 24).save(&second).unwrap();
        convert_recorded(
            &dir,
            &out,
            &second,
            &out.join("other.webp"),
            None,
            Quality::lossy(80.),
        )
        .expect("the next run converts");

        let recorded = crate::manifest::load(&out);
        assert_eq!(
            recorded.outputs.len(),
            2,
            "the record after the torn line survives it"
        );
        assert_eq!(recorded.outputs[1].output, Path::new("other.webp"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// An undo that eats somebody's edit is not an undo. The output goes only if it
    /// is still the file the run installed.
    #[test]
    fn an_output_edited_since_the_run_is_refused_by_name_and_the_original_stays_put() {
        let dir = temp_dir("replace-edited-output");
        let source = dir.join("shot.png");
        photo(64, 64).save(&source).unwrap();
        let backups = crate::manifest::backup_root(&dir);
        let backup = Backup {
            path: backups.join("shot.png"),
            moved: true,
        };
        let written = dir.join("shot.webp");
        convert_recorded(
            &dir,
            &dir,
            &source,
            &written,
            Some(&backup),
            Quality::lossy(80.),
        )
        .expect("the file converts");

        std::fs::write(&written, b"somebody worked on this afterwards").unwrap();

        let restored = crate::manifest::restore(&dir);
        assert!(restored.restored.is_empty());
        assert_eq!(restored.failures.len(), 1);
        assert!(
            restored.failures[0].contains("shot.webp") && restored.failures[0].contains("changed"),
            "the refusal names the file: {:?}",
            restored.failures
        );
        assert_eq!(
            std::fs::read(&written).unwrap(),
            b"somebody worked on this afterwards",
            "the edit is still there"
        );
        assert!(
            backup.path.is_file(),
            "and the original is still recoverable"
        );
        assert_eq!(
            crate::manifest::restorable(&dir),
            1,
            "the record it refused is kept"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn quality_is_clamped_and_labelled() {
        assert_eq!(Quality::lossy(500.).0, Some(100.));
        assert_eq!(Quality::lossy(-3.).0, Some(1.));
        assert_eq!(Quality::lossy(80.).label(), "q80");
        assert_eq!(Quality::LOSSLESS.label(), "lossless");
    }
}
