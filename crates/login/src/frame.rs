//! The handoff frame: what Umbriel and the Hyprland plugin show between the
//! greeter and the desktop. Records of a 64-byte connector name (empty for the
//! fallback), u32 width and height and native XRGB8888 pixels; the compositor
//! crops each to its output

use std::{
  collections::BTreeMap,
  io::Write,
  path::{Path, PathBuf},
};

use anyhow::Result;
use image::{RgbaImage, imageops::FilterType};

/// What the compositors accept in all
pub const MAX_FRAME: usize = 128 << 20;
/// Bigger wallpapers are scaled down, the compositor scales anyway
const MAX_SIDE: u32 = 4096;
const NAME: usize = 64;

/// The fallback record first, then one per output with its own wallpaper
pub fn write(
  out: &mut impl Write,
  fallback: Option<&Path>,
  outputs: &BTreeMap<String, PathBuf>,
  background: u32,
) -> Result<()> {
  let mut left = MAX_FRAME;
  record(out, "", fallback.and_then(load), background, &mut left)?;
  for (name, path) in outputs {
    if !name.is_empty() && name.len() < NAME {
      record(out, name, load(path), background, &mut left)?;
    }
  }
  Ok(out.flush()?)
}

fn load(path: &Path) -> Option<RgbaImage> {
  let image = image::open(path)
    .inspect_err(|e| tracing::warn!("wallpaper {}: {e}", path.display()))
    .ok()?;
  let image = if image.width() > MAX_SIDE || image.height() > MAX_SIDE {
    image.resize(MAX_SIDE, MAX_SIDE, FilterType::Triangle)
  } else {
    image
  };
  Some(image.into_rgba8())
}

/// `image` over `background`; no image is one pixel of `background`
fn record(
  out: &mut impl Write,
  name: &str,
  image: Option<RgbaImage>,
  background: u32,
  left: &mut usize,
) -> Result<()> {
  let image = image.unwrap_or_else(|| RgbaImage::new(1, 1));
  let size = NAME + 8 + image.as_raw().len();
  if size > *left {
    return Ok(());
  }
  *left -= size;
  let mut header = [0u8; NAME + 8];
  header[..name.len()].copy_from_slice(name.as_bytes());
  header[NAME..NAME + 4].copy_from_slice(&image.width().to_ne_bytes());
  header[NAME + 4..].copy_from_slice(&image.height().to_ne_bytes());
  out.write_all(&header)?;
  let [_, r, g, b] = background.to_be_bytes();
  let mut row = Vec::with_capacity(image.width() as usize * 4);
  for line in image.rows() {
    row.clear();
    for pixel in line {
      let [pr, pg, pb, a] = pixel.0;
      let blend = |c: u8, base: u8| {
        ((c as u32 * a as u32 + base as u32 * (255 - a as u32) + 127) / 255) as u8
      };
      let xrgb = 0xff00_0000
        | (blend(pr, r) as u32) << 16
        | (blend(pg, g) as u32) << 8
        | blend(pb, b) as u32;
      row.extend_from_slice(&xrgb.to_ne_bytes());
    }
    out.write_all(&row)?;
  }
  Ok(())
}

#[cfg(test)]
mod tests {
  use super::*;

  /// (name, width, height, pixels) as the compositor parses them
  fn parse(mut bytes: &[u8]) -> Vec<(String, u32, u32, Vec<u32>)> {
    let mut records = Vec::new();
    while !bytes.is_empty() {
      let name = &bytes[..NAME];
      let name = String::from_utf8(name.iter().copied().take_while(|&b| b != 0).collect()).unwrap();
      let width = u32::from_ne_bytes(bytes[NAME..NAME + 4].try_into().unwrap());
      let height = u32::from_ne_bytes(bytes[NAME + 4..NAME + 8].try_into().unwrap());
      let len = (width * height * 4) as usize;
      let pixels = bytes[NAME + 8..NAME + 8 + len]
        .chunks(4)
        .map(|p| u32::from_ne_bytes(p.try_into().unwrap()))
        .collect();
      records.push((name, width, height, pixels));
      bytes = &bytes[NAME + 8 + len..];
    }
    records
  }

  #[test]
  fn writes_fallback_and_outputs() {
    let dir = tempfile::tempdir().unwrap();
    let wall = dir.path().join("w.png");
    let mut image = RgbaImage::new(2, 1);
    image.put_pixel(0, 0, image::Rgba([255, 0, 0, 255]));
    // half transparent over the background
    image.put_pixel(1, 0, image::Rgba([0, 0, 255, 128]));
    image.save(&wall).unwrap();
    let outputs = BTreeMap::from([
      ("DP-1".to_string(), wall.clone()),
      ("HDMI-A-1".to_string(), dir.path().join("missing.png")),
    ]);

    let mut out = Vec::new();
    write(&mut out, None, &outputs, 0x204060).unwrap();
    let records = parse(&out);
    assert_eq!(records.len(), 3);
    assert_eq!(records[0], ("".into(), 1, 1, vec![0xff204060]));
    assert_eq!(records[1].0, "DP-1");
    assert_eq!(records[1].3, vec![0xffff0000, 0xff1020b0]);
    // a broken wallpaper falls back to the background color
    assert_eq!(records[2], ("HDMI-A-1".into(), 1, 1, vec![0xff204060]));
  }
}
