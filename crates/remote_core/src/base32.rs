use crate::error::RemoteCoreError;

const ALPHABET: &[u8; 32] = b"0123456789abcdefghjkmnpqrstvwxyz";

/// Encodes arbitrary bytes into lowercase Crockford Base32 without padding.
pub fn encode_crockford_lower(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }

    let mut out = String::with_capacity((bytes.len() * 8).div_ceil(5));
    let mut buffer: u32 = 0;
    let mut bits: u8 = 0;

    for &byte in bytes {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;

        while bits >= 5 {
            bits -= 5;

            let idx = ((buffer >> bits) & 0x1f) as usize;

            out.push(char::from(ALPHABET[idx]));
        }
    }

    if bits > 0 {
        let idx = ((buffer << (5 - bits)) & 0x1f) as usize;

        out.push(char::from(ALPHABET[idx]));
    }

    out
}

/// Decodes Crockford Base32 (case-insensitive, normalizing I/L to 1 and O to 0, ignoring `-`).
pub fn decode_crockford(input: &str) -> Result<Vec<u8>, RemoteCoreError> {
    let mut out = Vec::with_capacity((input.len() * 5) / 8);
    let mut buffer: u32 = 0;
    let mut bits: u8 = 0;

    for byte in input.bytes() {
        if byte == b'-' || byte == b' ' {
            continue;
        }

        let value =
            decode_symbol(byte).ok_or(RemoteCoreError::Malformed("crockford base32 char"))?;

        buffer = (buffer << 5) | u32::from(value);
        bits += 5;

        if bits >= 8 {
            bits -= 8;

            out.push(((buffer >> bits) & 0xff) as u8);
        }
    }

    if bits > 0 && (buffer & ((1u32 << bits) - 1)) != 0 {
        return Err(RemoteCoreError::Malformed("non-zero base32 trailing bits"));
    }

    Ok(out)
}

/// Formats a 16-character device ID into readable 4-character hyphen groups.
pub fn format_grouped_device_id(id: &str) -> String {
    let mut out = String::with_capacity(id.len() + 3);

    for (idx, chunk) in id.as_bytes().chunks(4).enumerate() {
        if idx > 0 {
            out.push('-');
        }

        if let Ok(segment) = str::from_utf8(chunk) {
            out.push_str(segment);
        }
    }

    out
}

fn decode_symbol(byte: u8) -> Option<u8> {
    match byte.to_ascii_lowercase() {
        b'0' | b'o' => Some(0),
        b'1' | b'i' | b'l' => Some(1),
        b'2' => Some(2),
        b'3' => Some(3),
        b'4' => Some(4),
        b'5' => Some(5),
        b'6' => Some(6),
        b'7' => Some(7),
        b'8' => Some(8),
        b'9' => Some(9),
        b'a' => Some(10),
        b'b' => Some(11),
        b'c' => Some(12),
        b'd' => Some(13),
        b'e' => Some(14),
        b'f' => Some(15),
        b'g' => Some(16),
        b'h' => Some(17),
        b'j' => Some(18),
        b'k' => Some(19),
        b'm' => Some(20),
        b'n' => Some(21),
        b'p' => Some(22),
        b'q' => Some(23),
        b'r' => Some(24),
        b's' => Some(25),
        b't' => Some(26),
        b'v' => Some(27),
        b'w' => Some(28),
        b'x' => Some(29),
        b'y' => Some(30),
        b'z' => Some(31),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crockford_roundtrip_and_formatting() {
        let bytes = [0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x10, 0x20];
        let encoded = encode_crockford_lower(&bytes);

        assert_eq!(encoded.len(), 16);
        assert_eq!(decode_crockford(&encoded).unwrap(), bytes);
        assert_eq!(
            decode_crockford(&encoded.to_ascii_uppercase()).unwrap(),
            bytes
        );

        let grouped = format_grouped_device_id(&encoded);

        assert_eq!(grouped.len(), 19);
        assert_eq!(decode_crockford(&grouped).unwrap(), bytes);
    }

    #[test]
    fn crockford_normalizes_ambiguous_letters() {
        let a = decode_crockford("0113-4567").unwrap();
        let b = decode_crockford("OIl3-4567").unwrap();

        assert_eq!(a, b);
    }
}
