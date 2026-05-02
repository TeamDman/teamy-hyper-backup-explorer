#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cr2Orientation {
    Horizontal,
    Rotate90,
    Rotate180,
    Rotate270,
}

#[derive(Debug, Clone, Copy)]
pub struct Cr2EmbeddedPreview<'a> {
    pub jpeg_bytes: &'a [u8],
    pub orientation: Cr2Orientation,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ByteOrder {
    LittleEndian,
    BigEndian,
}

const TIFF_TAG_MARKER: u16 = 42;
const TAG_ORIENTATION: u16 = 0x0112;
const TAG_COMPRESSION: u16 = 0x0103;
const TAG_JPEG_IF_OFFSET: u16 = 0x0201;
const TAG_JPEG_IF_BYTE_COUNT: u16 = 0x0202;
const COMPRESSION_JPEG: u16 = 6;

/// # Errors
///
/// This function will return an error if the bytes are not a CR2-like TIFF file
/// or if a JPEG embedded preview cannot be located safely.
pub fn extract_cr2_embedded_preview(bytes: &[u8]) -> eyre::Result<Cr2EmbeddedPreview<'_>> {
    eyre::ensure!(bytes.len() >= 16, "CR2 file is too small to contain a TIFF header");

    let byte_order = parse_byte_order(bytes)?;
    let tiff_marker = read_u16(bytes, 2, byte_order)?;
    eyre::ensure!(
        tiff_marker == TIFF_TAG_MARKER,
        "CR2 file has an invalid TIFF marker {tiff_marker}"
    );
    eyre::ensure!(
        bytes.get(8..10) == Some(b"CR"),
        "File does not contain a CR2 header marker"
    );

    let ifd0_offset = read_u32(bytes, 4, byte_order)? as usize;
    let ifd0 = parse_ifd(bytes, ifd0_offset, byte_order)?;
    let orientation = ifd0
        .entry_value_u16(TAG_ORIENTATION)
        .map(Cr2Orientation::from_tiff_orientation)
        .unwrap_or(Cr2Orientation::Horizontal);

    let ifd1_offset = ifd0.next_ifd_offset as usize;
    eyre::ensure!(ifd1_offset != 0, "CR2 file does not contain a thumbnail IFD");
    let ifd1 = parse_ifd(bytes, ifd1_offset, byte_order)?;

    let compression = ifd1.entry_value_u16(TAG_COMPRESSION).unwrap_or(COMPRESSION_JPEG);
    eyre::ensure!(
        compression == COMPRESSION_JPEG,
        "CR2 embedded preview is not a JPEG thumbnail"
    );

    let jpeg_offset = ifd1
        .entry_value_u32(TAG_JPEG_IF_OFFSET)
        .ok_or_else(|| eyre::eyre!("CR2 thumbnail is missing JpegIFOffset"))?
        as usize;
    let jpeg_len = ifd1
        .entry_value_u32(TAG_JPEG_IF_BYTE_COUNT)
        .ok_or_else(|| eyre::eyre!("CR2 thumbnail is missing JpegIFByteCount"))?
        as usize;
    let jpeg_end = jpeg_offset
        .checked_add(jpeg_len)
        .ok_or_else(|| eyre::eyre!("CR2 thumbnail length overflowed"))?;
    eyre::ensure!(
        jpeg_end <= bytes.len(),
        "CR2 thumbnail points outside the file bounds"
    );

    let jpeg_bytes = &bytes[jpeg_offset..jpeg_end];
    eyre::ensure!(
        jpeg_bytes.starts_with(&[0xFF, 0xD8]),
        "CR2 embedded preview is not a JPEG stream"
    );

    Ok(Cr2EmbeddedPreview {
        jpeg_bytes,
        orientation,
    })
}

impl Cr2Orientation {
    fn from_tiff_orientation(value: u16) -> Self {
        match value {
            3 => Self::Rotate180,
            6 => Self::Rotate90,
            8 => Self::Rotate270,
            _ => Self::Horizontal,
        }
    }
}

#[derive(Debug)]
struct ParsedIfd {
    entries: Vec<IfdEntry>,
    next_ifd_offset: u32,
}

#[derive(Debug)]
struct IfdEntry {
    tag: u16,
    field_type: u16,
    count: u32,
    value_or_offset: u32,
}

impl ParsedIfd {
    fn entry_value_u16(&self, tag: u16) -> Option<u16> {
        self.entries.iter().find(|entry| entry.tag == tag).and_then(|entry| {
            if entry.count != 1 {
                return None;
            }
            match entry.field_type {
                3 => Some(entry.value_or_offset as u16),
                4 => u16::try_from(entry.value_or_offset).ok(),
                _ => None,
            }
        })
    }

    fn entry_value_u32(&self, tag: u16) -> Option<u32> {
        self.entries.iter().find(|entry| entry.tag == tag).and_then(|entry| {
            if entry.count != 1 {
                return None;
            }
            match entry.field_type {
                3 | 4 => Some(entry.value_or_offset),
                _ => None,
            }
        })
    }
}

fn parse_ifd(bytes: &[u8], offset: usize, byte_order: ByteOrder) -> eyre::Result<ParsedIfd> {
    eyre::ensure!(offset + 2 <= bytes.len(), "IFD header extends past file bounds");
    let entry_count = read_u16(bytes, offset, byte_order)? as usize;
    let entries_offset = offset + 2;
    let next_ifd_offset_pos = entries_offset + (entry_count * 12);
    eyre::ensure!(
        next_ifd_offset_pos + 4 <= bytes.len(),
        "IFD entries extend past file bounds"
    );

    let mut entries = Vec::with_capacity(entry_count);
    for index in 0..entry_count {
        let entry_offset = entries_offset + (index * 12);
        entries.push(IfdEntry {
            tag: read_u16(bytes, entry_offset, byte_order)?,
            field_type: read_u16(bytes, entry_offset + 2, byte_order)?,
            count: read_u32(bytes, entry_offset + 4, byte_order)?,
            value_or_offset: read_u32(bytes, entry_offset + 8, byte_order)?,
        });
    }

    Ok(ParsedIfd {
        entries,
        next_ifd_offset: read_u32(bytes, next_ifd_offset_pos, byte_order)?,
    })
}

fn parse_byte_order(bytes: &[u8]) -> eyre::Result<ByteOrder> {
    match bytes.get(0..2) {
        Some(b"II") => Ok(ByteOrder::LittleEndian),
        Some(b"MM") => Ok(ByteOrder::BigEndian),
        _ => Err(eyre::eyre!("CR2 file has an unsupported byte order header")),
    }
}

fn read_u16(bytes: &[u8], offset: usize, byte_order: ByteOrder) -> eyre::Result<u16> {
    let raw = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| eyre::eyre!("u16 read extends past file bounds"))?;
    Ok(match byte_order {
        ByteOrder::LittleEndian => u16::from_le_bytes([raw[0], raw[1]]),
        ByteOrder::BigEndian => u16::from_be_bytes([raw[0], raw[1]]),
    })
}

fn read_u32(bytes: &[u8], offset: usize, byte_order: ByteOrder) -> eyre::Result<u32> {
    let raw = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| eyre::eyre!("u32 read extends past file bounds"))?;
    Ok(match byte_order {
        ByteOrder::LittleEndian => u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]),
        ByteOrder::BigEndian => u32::from_be_bytes([raw[0], raw[1], raw[2], raw[3]]),
    })
}

#[cfg(test)]
mod tests {
    use super::Cr2Orientation;
    use super::extract_cr2_embedded_preview;

    #[test]
    fn extracts_embedded_preview_from_minimal_little_endian_cr2() {
        let mut bytes = vec![
            0x49, 0x49, 0x2A, 0x00, 0x10, 0x00, 0x00, 0x00, b'C', b'R', 0x02, 0x00, 0x00, 0x00,
            0x00, 0x00,
        ];
        bytes.extend_from_slice(&[
            0x01, 0x00,
            0x12, 0x01, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00,
            0x22, 0x00, 0x00, 0x00,
            0x03, 0x00,
            0x03, 0x01, 0x03, 0x00, 0x01, 0x00, 0x00, 0x00, 0x06, 0x00, 0x00, 0x00,
            0x01, 0x02, 0x04, 0x00, 0x01, 0x00, 0x00, 0x00, 0x4C, 0x00, 0x00, 0x00,
            0x02, 0x02, 0x04, 0x00, 0x01, 0x00, 0x00, 0x00, 0x04, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00,
            0xFF, 0xD8, 0xFF, 0xD9,
        ]);

        let preview = extract_cr2_embedded_preview(&bytes).expect("preview should parse");

        assert_eq!(preview.orientation, Cr2Orientation::Rotate90);
        assert_eq!(preview.jpeg_bytes, [0xFF, 0xD8, 0xFF, 0xD9]);
    }
}