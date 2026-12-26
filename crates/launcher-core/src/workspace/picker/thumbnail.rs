//! Bounded, host-only thumbnails for the visible items. No file contents
//! or embedded metadata leave the daemon, only the first frame's pixels.
use super::host;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{DynamicImage, ImageDecoder as _, ImageFormat, ImageReader, Limits};
use launcher_protocol::workspace::{
    PICKER_THUMBNAIL_EDGE as EDGE, PICKER_THUMBNAIL_FILE_LIMIT as FILE_LIMIT,
};
use std::fs;
use std::io::{Cursor, Read as _};
use std::path::Path;

const MAX_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_FRAME_BYTES: u64 = MAX_PIXELS * 4;

pub(super) fn render(parent: &Path, path: &Path) -> Option<String> {
    let format = ImageFormat::from_path(path).ok()?;
    if !matches!(
        format,
        ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP
    ) {
        return None;
    }
    let metadata = path.symlink_metadata().ok()?;
    if !metadata.is_file() || !(12..=FILE_LIMIT).contains(&metadata.len()) || offline(&metadata) {
        return None;
    }
    let mut file = host::open_image_file(parent, path, &metadata).ok()?;
    let mut header = [0; 12];
    file.read_exact(&mut header).ok()?;
    if image::guess_format(&header).ok()? != format {
        return None;
    }
    let mut bytes = vec![0; metadata.len() as usize];
    bytes[..12].copy_from_slice(&header);
    file.read_exact(&mut bytes[12..]).ok()?;
    drop(file);
    if format == ImageFormat::WebP && !valid_webp(&bytes) {
        return None;
    }
    decode(bytes, format)
}

fn offline(_metadata: &fs::Metadata) -> bool {
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        // Darwin's sys/stat.h. Opening a dataless item can initiate a download.
        const SF_DATALESS: u32 = 0x4000_0000;
        _metadata.st_flags() & SF_DATALESS != 0
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
            FILE_ATTRIBUTE_RECALL_ON_OPEN, FILE_ATTRIBUTE_REPARSE_POINT,
        };
        _metadata.file_attributes()
            & (FILE_ATTRIBUTE_OFFLINE
                | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS
                | FILE_ATTRIBUTE_RECALL_ON_OPEN
                | FILE_ATTRIBUTE_REPARSE_POINT)
            != 0
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    false
}

// The WebP metadata reader can allocate a chunk's declared size before
// reading its bytes. Constrain chunks to their actual container first.
fn valid_webp(bytes: &[u8]) -> bool {
    fn chunks(mut bytes: &[u8], frame: bool) -> bool {
        while !bytes.is_empty() {
            let Some((header, rest)) = bytes.split_at_checked(8) else {
                return false;
            };
            let len = u32::from_le_bytes(header[4..8].try_into().unwrap()) as usize;
            if len > rest.len() {
                return false;
            }
            if &header[..4] == b"ANMF" && (frame || len < 16 || !chunks(&rest[16..len], true)) {
                return false;
            }
            let Some(rest) = rest.get(len + (len & 1)..) else {
                return false;
            };
            bytes = rest;
        }
        true
    }
    bytes.len() >= 12
        && u32::from_le_bytes(bytes[4..8].try_into().unwrap()) as usize == bytes.len() - 8
        && chunks(&bytes[12..], false)
}

fn decode(bytes: Vec<u8>, format: ImageFormat) -> Option<String> {
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(MAX_FRAME_BYTES);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().ok()?;
    let (width, height) = decoder.dimensions();
    if width == 0
        || height == 0
        || u64::from(width) * u64::from(height) > MAX_PIXELS
        || decoder.total_bytes() > MAX_FRAME_BYTES
    {
        return None;
    }
    let orientation = decoder.orientation().ok();
    // Both bounds are equal, so rotating after scaling gives the same fit
    // without allocating a second full-size photo for a 90-degree rotation.
    let original = DynamicImage::from_decoder(decoder).ok()?;
    let mut scaled = if width.max(height) < EDGE {
        original.resize(EDGE, EDGE, image::imageops::FilterType::Nearest)
    } else {
        original.thumbnail(EDGE, EDGE)
    };
    drop(original);
    if let Some(orientation) = orientation {
        scaled.apply_orientation(orientation);
    }
    let scaled = scaled.into_rgba8();
    let x_offset = (EDGE - scaled.width()) / 2;
    let y_offset = (EDGE - scaled.height()) / 2;
    let mut square = vec![0u8; (EDGE * EDGE * 4) as usize];
    for (x, y, pixel) in scaled.enumerate_pixels() {
        let i = (((y + y_offset) * EDGE + x + x_offset) * 4) as usize;
        let [red, green, blue, alpha] = pixel.0;
        square[i..i + 4].copy_from_slice(&[blue, green, red, alpha]);
    }
    Some(STANDARD.encode(square))
}
