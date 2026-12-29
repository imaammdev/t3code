//! Reads the picture a browser can show out of a macOS `.icns` icon.

const ICNS_HEADER: usize = 8;

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    let four = bytes.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(four.try_into().ok()?))
}

/// The smallest PNG at least `least` pixels wide, or else the widest one.
pub fn png(bytes: &[u8], least: u32) -> Option<&[u8]> {
    if !bytes.starts_with(b"icns") {
        return None;
    }
    let end = (u32_at(bytes, 4)? as usize).min(bytes.len());
    let mut best: Option<(&[u8], u32)> = None;
    let mut offset = ICNS_HEADER;
    while offset + ICNS_HEADER <= end {
        let length = u32_at(bytes, offset + 4)? as usize;
        if length < ICNS_HEADER || offset + length > end {
            break;
        }
        let entry = &bytes[offset + ICNS_HEADER..offset + length];
        offset += length;
        let Some(width) = png_width(entry) else {
            continue;
        };
        let better = best.is_none_or(|(_, kept)| {
            if kept < least {
                width > kept
            } else {
                width >= least && width < kept
            }
        });
        if better {
            best = Some((entry, width));
        }
    }
    best.map(|(png, _)| png)
}

/// How wide a PNG shows, which its rotation can swap with its height.
fn png_width(bytes: &[u8]) -> Option<u32> {
    if !bytes.starts_with(b"\x89PNG") || bytes.get(12..16)? != b"IHDR" {
        return None;
    }
    let (width, height) = (u32_at(bytes, 16)?, u32_at(bytes, 20)?);
    if width == 0 || height == 0 {
        return None;
    }
    let mut offset = 8;
    while offset + 8 <= bytes.len() {
        let end = offset + 12 + u32_at(bytes, offset)? as usize;
        let kind = &bytes[offset + 4..offset + 8];
        if end > bytes.len() || kind == b"IDAT" {
            break;
        }
        if kind == b"eXIf" {
            let swapped = is_turned(&bytes[offset + 8..end - 4]).unwrap_or(false);
            return Some(if swapped { height } else { width });
        }
        offset = end;
    }
    Some(width)
}

/// Whether EXIF data says the picture is stored on its side.
fn is_turned(tiff: &[u8]) -> Option<bool> {
    let little = match tiff.get(..2)? {
        b"II" => true,
        b"MM" => false,
        _ => return Some(false),
    };
    let number = |at: usize, size: usize| -> Option<usize> {
        let bytes = tiff.get(at..at.checked_add(size)?)?;
        let join = |value: usize, byte: &u8| value << 8 | usize::from(*byte);
        Some(if little {
            bytes.iter().rev().fold(0, join)
        } else {
            bytes.iter().fold(0, join)
        })
    };
    let directory = number(4, 4)?;
    let entries = number(directory, 2)?;
    for index in 0..entries {
        let entry = directory + 2 + index * 12;
        number(entry + 8, 4)?;
        if number(entry, 2)? == 0x0112 {
            return Some((5..=8).contains(&number(entry + 8, 2)?));
        }
    }
    Some(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(kind: &[u8], data: &[u8]) -> Vec<u8> {
        let mut bytes = (data.len() as u32).to_be_bytes().to_vec();
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(data);
        bytes.extend_from_slice(&[0; 4]);
        bytes
    }

    fn image(width: u32, height: u32, more: &[u8]) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        let size = [width.to_be_bytes(), height.to_be_bytes()].concat();
        bytes.extend(chunk(b"IHDR", &[&size[..], &[8, 0, 0, 0, 0]].concat()));
        bytes.extend_from_slice(more);
        bytes
    }

    fn icon(images: &[Vec<u8>]) -> Vec<u8> {
        let mut body = Vec::new();
        for image in images {
            body.extend_from_slice(b"ic07");
            body.extend_from_slice(&(image.len() as u32 + 8).to_be_bytes());
            body.extend_from_slice(image);
        }
        let mut bytes = b"icns".to_vec();
        bytes.extend_from_slice(&(body.len() as u32 + 8).to_be_bytes());
        bytes.extend(body);
        bytes
    }

    #[test]
    fn the_smallest_picture_that_is_large_enough_wins() {
        let sizes = |sizes: &[u32]| {
            let images: Vec<_> = sizes.iter().map(|size| image(*size, *size, &[])).collect();
            let icon = icon(&images);
            png(&icon, 96).and_then(png_width)
        };
        assert_eq!(sizes(&[16, 512, 128, 256]), Some(128));
        assert_eq!(sizes(&[16, 64, 32]), Some(64));
        assert_eq!(sizes(&[]), None);
    }

    #[test]
    fn a_turned_picture_is_as_wide_as_it_is_tall() {
        let tiff = b"MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0";
        assert_eq!(png_width(&image(10, 20, &chunk(b"eXIf", tiff))), Some(20));
    }

    #[test]
    fn broken_icons_are_not_read_past_their_end() {
        let whole = icon(&[image(128, 128, &[])]);
        for length in 0..whole.len() {
            assert_eq!(png(&whole[..length], 96), None, "{length}");
        }
        assert_eq!(png(b"icns\0\0\0\xffic07\xff\xff\xff\xff", 96), None);
    }
}
