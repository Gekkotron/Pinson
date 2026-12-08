//! TLV8, the tag-length-value encoding HomeKit pairing messages use.
//!
//! A value longer than 255 bytes is split into consecutive items with the same
//! tag, each at most 255 bytes long. The decoder joins them back together.

pub const METHOD: u8 = 0x00;
pub const SALT: u8 = 0x02;
pub const PUBLIC_KEY: u8 = 0x03;
pub const PROOF: u8 = 0x04;
pub const STATE: u8 = 0x06;
pub const ERROR: u8 = 0x07;
pub const FLAGS: u8 = 0x13;

/// Encode items in order, fragmenting values over 255 bytes.
pub fn encode(items: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for (tag, value) in items {
        if value.is_empty() {
            out.extend_from_slice(&[*tag, 0]);
            continue;
        }
        for chunk in value.chunks(255) {
            out.push(*tag);
            out.push(chunk.len() as u8);
            out.extend_from_slice(chunk);
        }
    }
    out
}

/// Decode a TLV8 buffer. Consecutive items with the same tag are joined when
/// the earlier one was a full 255-byte fragment.
pub fn decode(b: &[u8]) -> Result<Vec<(u8, Vec<u8>)>, String> {
    let mut items: Vec<(u8, Vec<u8>)> = Vec::new();
    let mut pos = 0;
    let mut last_len = 0usize;
    while pos < b.len() {
        if pos + 2 > b.len() {
            return Err("TLV8 item header is cut short".to_string());
        }
        let tag = b[pos];
        let len = b[pos + 1] as usize;
        pos += 2;
        if pos + len > b.len() {
            return Err("TLV8 item value is cut short".to_string());
        }
        let value = &b[pos..pos + len];
        pos += len;
        match items.last_mut() {
            Some((last_tag, data)) if *last_tag == tag && last_len == 255 => {
                data.extend_from_slice(value);
            }
            _ => items.push((tag, value.to_vec())),
        }
        last_len = len;
    }
    Ok(items)
}

/// The first value with this tag.
pub fn find(items: &[(u8, Vec<u8>)], tag: u8) -> Option<&[u8]> {
    items
        .iter()
        .find(|(t, _)| *t == tag)
        .map(|(_, v)| v.as_slice())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_short() {
        let enc = encode(&[(STATE, &[1]), (METHOD, &[0]), (FLAGS, &[0x10])]);
        assert_eq!(enc, vec![0x06, 1, 1, 0x00, 1, 0, 0x13, 1, 0x10]);
        let items = decode(&enc).unwrap();
        assert_eq!(find(&items, STATE), Some(&[1u8][..]));
        assert_eq!(find(&items, FLAGS), Some(&[0x10u8][..]));
        assert_eq!(find(&items, SALT), None);
    }

    #[test]
    fn value_over_255_is_fragmented() {
        let value: Vec<u8> = (0..384).map(|i| i as u8).collect();
        let enc = encode(&[(PUBLIC_KEY, &value)]);
        assert_eq!(enc.len(), 384 + 4);
        assert_eq!(&enc[..2], &[PUBLIC_KEY, 255]);
        assert_eq!(&enc[257..259], &[PUBLIC_KEY, 129]);
        let items = decode(&enc).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(find(&items, PUBLIC_KEY), Some(&value[..]));
    }

    #[test]
    fn empty_value() {
        assert_eq!(encode(&[(ERROR, &[])]), vec![ERROR, 0]);
        let items = decode(&[ERROR, 0]).unwrap();
        assert_eq!(find(&items, ERROR), Some(&[][..]));
    }

    #[test]
    fn truncated_is_error() {
        assert!(decode(&[STATE]).is_err());
        assert!(decode(&[STATE, 2, 1]).is_err());
    }
}
