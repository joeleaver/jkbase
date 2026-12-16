//! The fixed host upstream: discovered from `/etc/resolv.conf` (never our own bind IP), and the
//! verbatim UDP/TCP relay of one query to it.

use super::*;

/// The upstream resolver: the first usable `nameserver` in `/etc/resolv.conf` that is not our own
/// bind IP (loop guard) and not IPv6 (v4-only posture), else `127.0.0.53:53`.
pub(super) fn discover_upstream() -> SocketAddr {
    let self_ip: IpAddr = DB_GATEWAY_IP.parse().expect("DB_GATEWAY_IP is a valid IP");
    let content = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    upstream_from_resolv(&content, self_ip).unwrap_or_else(|| {
        FALLBACK_UPSTREAM
            .parse()
            .expect("FALLBACK_UPSTREAM is a valid addr")
    })
}

pub(super) fn upstream_from_resolv(content: &str, self_ip: IpAddr) -> Option<SocketAddr> {
    for line in content.lines() {
        let line = line.trim();
        let Some(rest) = line.strip_prefix("nameserver") else {
            continue;
        };
        let Ok(ip) = rest.trim().parse::<IpAddr>() else {
            continue;
        };
        if ip == self_ip || ip.is_ipv6() {
            continue;
        }
        return Some(SocketAddr::new(ip, DNS_PORT));
    }
    None
}

/// Relay one query to the upstream over UDP via a fresh ephemeral socket (upstream is loopback, so
/// this is cheap and isolates transaction-id demux). Returns the response bytes verbatim.
pub(super) async fn upstream_udp(upstream: SocketAddr, query: &[u8]) -> Option<Vec<u8>> {
    // Bind unspecified so the OS picks the right source for either a loopback or a real upstream.
    let up = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await.ok()?;
    up.connect(upstream).await.ok()?; // connected → only replies from `upstream` are received
    up.send(query).await.ok()?;
    let mut rbuf = vec![0u8; MAX_UDP];
    match tokio::time::timeout(UPSTREAM_TIMEOUT, up.recv(&mut rbuf)).await {
        Ok(Ok(m)) if m >= DNS_HDR_LEN => {
            rbuf.truncate(m);
            Some(rbuf)
        }
        _ => None,
    }
}

/// Relay one query to the upstream over TCP (used for the guest's TCP fallback on truncation).
pub(super) async fn upstream_tcp(upstream: SocketAddr, query: &[u8]) -> Option<Vec<u8>> {
    let fut = async {
        let mut up = TcpStream::connect(upstream).await?;
        let lenb = (query.len() as u16).to_be_bytes();
        up.write_all(&lenb).await?;
        up.write_all(query).await?;
        let mut rlen = [0u8; 2];
        up.read_exact(&mut rlen).await?;
        let rl = u16::from_be_bytes(rlen) as usize;
        let mut resp = vec![0u8; rl];
        up.read_exact(&mut resp).await?;
        Ok::<Vec<u8>, std::io::Error>(resp)
    };
    match tokio::time::timeout(UPSTREAM_TIMEOUT, fut).await {
        Ok(Ok(resp)) if resp.len() >= DNS_HDR_LEN => Some(resp),
        _ => None,
    }
}
