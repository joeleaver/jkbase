//! How the mail server names a body: by its BLAKE3 hash, in a base32 of its own.

pub type Hash = [u8; 32];

/// The letters of the server's base32.
const BASE32: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz792013";

pub fn base32(bytes: &[u8]) -> String {
    let (mut out, mut bits, mut have) = (String::new(), 0u32, 0);
    for b in bytes {
        bits = bits << 8 | *b as u32;
        have += 8;
        while have >= 5 {
            have -= 5;
            out.push(BASE32[(bits >> have & 31) as usize] as char);
        }
    }
    if have > 0 {
        out.push(BASE32[(bits << (5 - have) & 31) as usize] as char);
    }
    out
}

/// The hash in a blob id: after its first byte.
pub fn hash_of(id: &str) -> Option<Hash> {
    let (mut out, mut bits, mut have) = (Vec::new(), 0u32, 0);
    for c in id.bytes() {
        bits = bits << 5 | BASE32.iter().position(|b| *b == c)? as u32;
        have += 5;
        if have >= 8 {
            have -= 8;
            out.push((bits >> have) as u8);
        }
    }
    out.get(1..33)?.try_into().ok()
}

/// A blob id that belongs to no letter, for the bytes as they were stored: by a letter's own id
/// the server may put later headers in. Reserved, for nobody, for ever; only an admin may use it.
pub fn blob_id(hash: &Hash) -> String {
    let mut b = vec![0x20];
    b.extend(hash);
    b.extend([0xff, 0xff, 0xff, 0xff, 0x0f]);
    b.extend([0xff; 9]);
    b.push(1);
    base32(&b)
}
