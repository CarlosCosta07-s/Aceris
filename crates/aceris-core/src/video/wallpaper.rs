//! Bounded decoding and normalization for user-selected Home wallpapers.
//!
//! Raster images are decoded once when a wallpaper folder is loaded, then
//! normalized to the shared 400x480 RGBA8 canvas used by both frontends.
//! Animated wallpapers are represented by folders of numbered image frames.

use std::path::Path;

use image::{GenericImageView, ImageReader, Limits, imageops::FilterType};

use super::library::{HEIGHT, WIDTH};

const MAX_SOURCE_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_SOURCE_DIMENSION: u32 = 4096;
const MAX_DECODE_ALLOCATION: u64 = 128 * 1024 * 1024;

/// Decodes a PNG, JPEG, BMP or WebP still image into a 400x480 RGBA8 frame.
///
/// The result uses the same dimensions as the legacy raw RGBA wallpaper format,
/// so it can be blended by either frontend without platform-specific logic.
pub fn load_image_frame(path: &Path) -> Result<Vec<u8>, String> {
    let metadata = std::fs::metadata(path)
        .map_err(|error| format!("could not inspect wallpaper {}: {error}", path.display()))?;
    if !metadata.is_file() {
        return Err(format!("wallpaper is not a file: {}", path.display()));
    }
    if metadata.len() > MAX_SOURCE_FILE_BYTES {
        return Err(format!(
            "wallpaper {} is larger than the {} MiB limit",
            path.display(),
            MAX_SOURCE_FILE_BYTES / (1024 * 1024)
        ));
    }

    let reader = ImageReader::open(path)
        .map_err(|error| format!("could not open wallpaper {}: {error}", path.display()))?;
    let mut reader = reader
        .with_guessed_format()
        .map_err(|error| format!("could not identify wallpaper {}: {error}", path.display()))?;

    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_DIMENSION);
    limits.max_image_height = Some(MAX_SOURCE_DIMENSION);
    limits.max_alloc = Some(MAX_DECODE_ALLOCATION);
    reader.limits(limits);

    let decoded = reader
        .decode()
        .map_err(|error| format!("could not decode wallpaper {}: {error}", path.display()))?;
    let (source_width, source_height) = decoded.dimensions();
    if source_width == 0 || source_height == 0 {
        return Err(format!("wallpaper {} has empty dimensions", path.display()));
    }

    let normalized = image::imageops::resize_to_fill(
        &decoded,
        WIDTH as u32,
        HEIGHT as u32,
        FilterType::Lanczos3,
    );
    let pixels = normalized.into_raw();
    let expected = WIDTH
        .checked_mul(HEIGHT)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| "wallpaper canvas dimensions overflow".to_string())?;
    if pixels.len() != expected {
        return Err(format!(
            "wallpaper decoder returned {} bytes, expected {expected}",
            pixels.len()
        ));
    }
    Ok(pixels)
}

/// Loads bounded cover art while preserving its original aspect ratio.
///
/// Returns an RGBA8 buffer only when the source fits the cover-art limits used
/// by the library cache.
pub fn load_cover_art(path: &Path) -> Option<(u16, u16, Vec<u8>)> {
    const MAX_COVER_FILE_BYTES: u64 = 32 * 1024 * 1024;
    const MAX_COVER_DIMENSION: u32 = 2048;
    const MAX_COVER_PIXELS: u64 = 4_194_304;

    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_COVER_FILE_BYTES {
        return None;
    }

    let mut reader = ImageReader::open(path).ok()?.with_guessed_format().ok()?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_COVER_DIMENSION);
    limits.max_image_height = Some(MAX_COVER_DIMENSION);
    limits.max_alloc = Some(MAX_COVER_PIXELS * 4);
    reader.limits(limits);
    let decoded = reader.decode().ok()?;

    let (width, height) = decoded.dimensions();
    if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_COVER_PIXELS {
        return None;
    }

    let width = u16::try_from(width).ok()?;
    let height = u16::try_from(height).ok()?;
    let pixels = decoded.into_rgba8().into_raw();
    let expected = usize::from(width)
        .checked_mul(usize::from(height))?
        .checked_mul(4)?;
    if pixels.len() != expected {
        return None;
    }
    Some((width, height, pixels))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn png_wallpaper_is_normalized_to_the_shared_rgba_canvas() {
        let directory = std::env::temp_dir().join(format!(
            "aceris-wallpaper-image-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();

        let rgba = [
            220, 40, 50, 255, 220, 40, 50, 255,
            220, 40, 50, 255, 220, 40, 50, 255,
        ];
        let png = super::png::encode_rgba8(2, 2, &rgba).unwrap();
        let path = directory.join("still.png");
        fs::write(&path, png).unwrap();

        let frame = load_image_frame(&path).unwrap();
        assert_eq!(frame.len(), WIDTH * HEIGHT * 4);
        assert_eq!(&frame[..4], &[220, 40, 50, 255]);

        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn wallpaper_rejects_files_over_the_input_size_limit() {
        let directory = std::env::temp_dir().join(format!(
            "aceris-wallpaper-large-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&directory);
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("too-large.png");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_SOURCE_FILE_BYTES + 1).unwrap();

        assert!(load_image_frame(&path)
            .unwrap_err()
            .contains("32 MiB limit"));

        fs::remove_dir_all(directory).unwrap();
    }
}
