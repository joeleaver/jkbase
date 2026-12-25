//! The PROXY protocol v2 header the VM gets before the session: the client's address and that it
//! came over TLS. Binary, built from values the host holds itself.

use std::net::{IpAddr, SocketAddr};

const SIGNATURE: [u8; 12] = *b"\r\n\r\n\0\r\nQUIT\n";
const V2_PROXY: u8 = 0x21;
const TCP_V4: u8 = 0x11;
const TCP_V6: u8 = 0x21;
const TLV_SSL: u8 = 0x20;
const TLV_SSL_VERSION: u8 = 0x21;
const TLV_SSL_CIPHER: u8 = 0x23;
const CLIENT_SSL: u8 = 0x01;

/// `tls`: the client's protocol version and cipher suite, by name.
pub(crate) fn header(client: SocketAddr, server: SocketAddr, tls: (&str, &str)) -> Vec<u8> {
    let mut body = Vec::with_capacity(96);
    let family = match (client.ip().to_canonical(), server.ip().to_canonical()) {
        (IpAddr::V4(c), IpAddr::V4(s)) => {
            body.extend(c.octets());
            body.extend(s.octets());
            TCP_V4
        }
        (c, s) => {
            body.extend(v6(c));
            body.extend(v6(s));
            TCP_V6
        }
    };
    body.extend(client.port().to_be_bytes());
    body.extend(server.port().to_be_bytes());

    // `verify` isn't 0: the client showed no certificate.
    let mut ssl = vec![CLIENT_SSL, 0, 0, 0, 1];
    tlv(&mut ssl, TLV_SSL_VERSION, tls.0.as_bytes());
    tlv(&mut ssl, TLV_SSL_CIPHER, tls.1.as_bytes());
    tlv(&mut body, TLV_SSL, &ssl);

    let mut out = Vec::with_capacity(16 + body.len());
    out.extend(SIGNATURE);
    out.extend([V2_PROXY, family]);
    out.extend((body.len() as u16).to_be_bytes());
    out.extend(body);
    out
}

fn v6(ip: IpAddr) -> [u8; 16] {
    match ip {
        IpAddr::V4(v4) => v4.to_ipv6_mapped().octets(),
        IpAddr::V6(v6) => v6.octets(),
    }
}

/// Values here are short names; none comes near the length field's 64 KiB.
fn tlv(out: &mut Vec<u8>, kind: u8, value: &[u8]) {
    out.push(kind);
    out.extend((value.len() as u16).to_be_bytes());
    out.extend(value);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn an_ipv4_client_byte_for_byte() {
        let h = header(
            at("198.51.100.7:5000"),
            at("203.0.113.1:993"),
            ("TLSv1.3", "X"),
        );
        let mut want = b"\r\n\r\n\0\r\nQUIT\n\x21\x11".to_vec();
        want.extend([0, 34]);
        want.extend([198, 51, 100, 7, 203, 0, 113, 1, 0x13, 0x88, 0x03, 0xe1]);
        want.extend([0x20, 0, 19, 1, 0, 0, 0, 1]);
        want.extend(b"\x21\0\x07TLSv1.3");
        want.extend(b"\x23\0\x01X");
        assert_eq!(h, want);
    }

    #[test]
    fn both_addresses_are_of_one_family() {
        let len = |h: &[u8]| u16::from_be_bytes([h[14], h[15]]) as usize;
        let v6 = header(at("[2001:db8::7]:5000"), at("[2001:db8::1]:993"), ("", ""));
        assert_eq!((v6[13], v6[31], v6[47]), (0x21, 7, 1));
        // A mapped IPv4 address is IPv4; a mixed pair is IPv6.
        let mapped = header(
            at("[::ffff:198.51.100.7]:1"),
            at("203.0.113.1:993"),
            ("", ""),
        );
        assert_eq!(
            (mapped[13], &mapped[16..20]),
            (0x11, &[198, 51, 100, 7][..])
        );
        let mixed = header(at("[2001:db8::7]:1"), at("203.0.113.1:993"), ("", ""));
        assert_eq!((mixed[13], &mixed[44..48]), (0x21, &[203, 0, 113, 1][..]));
        for h in [v6, mapped, mixed] {
            assert_eq!(len(&h), h.len() - 16);
        }
    }
}
