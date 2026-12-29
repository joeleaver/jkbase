//! The RFC 2136 (TSIG-signed dynamic UPDATE) DNS-01 backend.

use super::dns_provider::DnsProvider;
use anyhow::{Context, Result};
use async_trait::async_trait;
use base64::Engine as _;
use hickory_client::client::{AsyncClient, ClientHandle};
use hickory_client::proto::op::ResponseCode;
use hickory_client::proto::rr::dnssec::rdata::tsig::TsigAlgorithm;
use hickory_client::proto::rr::dnssec::tsig::TSigner;
use hickory_client::proto::rr::rdata::TXT;
use hickory_client::proto::rr::{Name, RData, Record};
use hickory_client::proto::udp::UdpClientStream;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;

/// RFC 2136 (dynamic DNS UPDATE) backend with TSIG auth — vendor-neutral: works against any
/// compliant authoritative server (BIND/Knot/PowerDNS/…), no proprietary API. Each call opens
/// a short-lived TSIG-signed UDP client to the nameserver and `append`s / `delete_by_rdata`s
/// the `_acme-challenge` TXT (append, not create, so the wildcard + apex challenges can share
/// the name with two distinct values).
pub struct Rfc2136Provider {
    /// `host:port` — resolved at connect time (so a hostname works, not just an IP literal).
    nameserver: String,
    zone: String,
    tsig_name: String,
    tsig_secret: Vec<u8>,
    tsig_alg: TsigAlgorithm,
}

impl Rfc2136Provider {
    /// `nameserver` is `host:port` (hostname or IP); `tsig_secret` is base64 (as in a BIND key
    /// file); `tsig_alg` is `hmac-sha256` (default) / `hmac-sha384` / `hmac-sha512`.
    pub fn new(
        nameserver: &str,
        zone: &str,
        tsig_name: &str,
        tsig_secret_b64: &str,
        tsig_alg: &str,
    ) -> Result<Self> {
        // Validate the host:port shape now; the host is resolved at connect time so a hostname
        // (ns1.example.com:53) works — std::net::SocketAddr's parser only accepts IP:port.
        let nameserver = nameserver.trim().to_string();
        let shape_ok = nameserver.rsplit_once(':').is_some_and(|(host, port)| {
            !host.is_empty() && port.parse::<u16>().is_ok_and(|p| p != 0)
        });
        if !shape_ok {
            anyhow::bail!(
                "RFC2136_NAMESERVER must be host:port (e.g. ns1.example.com:53 or 192.0.2.1:53), got {nameserver:?}"
            );
        }
        let zone = zone.trim();
        if zone.is_empty() {
            anyhow::bail!("RFC2136_ZONE must not be empty");
        }
        if tsig_name.trim().is_empty() {
            anyhow::bail!("RFC2136_TSIG_NAME must not be empty");
        }
        let tsig_secret = base64::engine::general_purpose::STANDARD
            .decode(tsig_secret_b64.trim())
            // Not the cause: it names a byte of the secret.
            .map_err(|_| anyhow::anyhow!("RFC2136_TSIG_SECRET must be base64"))?;
        if tsig_secret.is_empty() {
            anyhow::bail!("RFC2136_TSIG_SECRET must not be empty");
        }
        let tsig_alg = match tsig_alg.trim().to_ascii_lowercase().as_str() {
            "" | "hmac-sha256" => TsigAlgorithm::HmacSha256,
            "hmac-sha384" => TsigAlgorithm::HmacSha384,
            "hmac-sha512" => TsigAlgorithm::HmacSha512,
            other => anyhow::bail!(
                "unsupported RFC2136_TSIG_ALGORITHM {other:?} (hmac-sha256 | hmac-sha384 | hmac-sha512)"
            ),
        };
        Ok(Self {
            nameserver,
            zone: zone.to_string(),
            tsig_name: tsig_name.to_string(),
            tsig_secret,
            tsig_alg,
        })
    }

    fn signer(&self) -> Result<TSigner> {
        TSigner::new(
            self.tsig_secret.clone(),
            self.tsig_alg.clone(),
            fqdn(&self.tsig_name)?,
            300,
        )
        .context("invalid TSIG signer (key name / secret / algorithm)")
    }

    /// Open a fresh TSIG-signed UDP client to the nameserver. The background driver is
    /// spawned for the lifetime of the returned client.
    async fn client(&self) -> Result<AsyncClient> {
        // Resolve here (accepts hostname:port and ip:port) rather than at construction.
        let addr = tokio::net::lookup_host(&self.nameserver)
            .await
            .with_context(|| format!("RFC2136_NAMESERVER {:?} failed to resolve", self.nameserver))?
            .next()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "RFC2136_NAMESERVER {:?} resolved to no addresses",
                    self.nameserver
                )
            })?;
        let stream = UdpClientStream::<UdpSocket, TSigner>::with_timeout_and_signer(
            addr,
            Duration::from_secs(10),
            Some(Arc::new(self.signer()?)),
        );
        let (client, bg) = AsyncClient::connect(stream)
            .await
            .context("rfc2136: TSIG client connect failed")?;
        tokio::spawn(bg);
        Ok(client)
    }

    /// Build the TXT record + zone for an UPDATE, guarding that the zone actually contains the
    /// record. hickory's `append`/`delete_by_rdata` `assert!(zone_of)` and would PANIC the
    /// process on a NOTZONE misconfig; bail with a clear error instead.
    pub(super) fn record_and_zone(&self, name: &str, value: &str) -> Result<(Record, Name)> {
        let rec_name = fqdn(name)?;
        let zone = fqdn(&self.zone)?;
        if !zone.zone_of(&rec_name) {
            anyhow::bail!(
                "RFC2136_ZONE {:?} does not contain the challenge record {name:?}; set RFC2136_ZONE to the zone that holds _acme-challenge.<domain>",
                self.zone
            );
        }
        let record =
            Record::from_rdata(rec_name, 120, RData::TXT(TXT::new(vec![value.to_string()])));
        Ok((record, zone))
    }
}

/// Parse a DNS name as an FQDN (exactly one trailing dot), so records/zones resolve absolutely.
fn fqdn(s: &str) -> Result<Name> {
    Name::from_ascii(format!("{}.", s.trim_end_matches('.')))
        .with_context(|| format!("invalid DNS name {s:?}"))
}

#[async_trait]
impl DnsProvider for Rfc2136Provider {
    async fn create_txt(&self, name: &str, value: &str) -> Result<String> {
        // append (must_exist=false): adds this TXT RR, creating the RRset if absent — so the
        // wildcard and apex challenges (same name, different values) both land.
        let (record, zone) = self.record_and_zone(name, value)?;
        let mut client = self.client().await?;
        let resp = client
            .append(record, zone, false)
            .await
            .context("rfc2136: TXT append (dynamic UPDATE) failed")?;
        if resp.response_code() != ResponseCode::NoError {
            anyhow::bail!(
                "rfc2136: nameserver rejected append: {}",
                resp.response_code()
            );
        }
        // Handle encodes name+value so delete_by_rdata can remove exactly this RR.
        Ok(format!("{name}\t{value}"))
    }

    async fn delete_txt(&self, handle: &str) -> Result<()> {
        let (name, value) = handle
            .split_once('\t')
            .ok_or_else(|| anyhow::anyhow!("malformed rfc2136 record handle"))?;
        let (record, zone) = self.record_and_zone(name, value)?;
        let mut client = self.client().await?;
        let resp = client
            .delete_by_rdata(record, zone)
            .await
            .context("rfc2136: TXT delete (dynamic UPDATE) failed")?;
        if resp.response_code() != ResponseCode::NoError {
            anyhow::bail!(
                "rfc2136: nameserver rejected delete: {}",
                resp.response_code()
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bad_secret_is_not_quoted() {
        let err = Rfc2136Provider::new("192.0.2.1:53", "example.com", "k", "c2Vj!mV0", "")
            .err()
            .unwrap();
        assert_eq!(format!("{err:?}"), "RFC2136_TSIG_SECRET must be base64");
    }

    #[test]
    fn rfc2136_config_validation() {
        // Valid config parses (IP:port).
        assert!(
            Rfc2136Provider::new(
                "192.0.2.1:53",
                "example.com",
                "acme-key",
                "c2VjcmV0",
                "hmac-sha256"
            )
            .is_ok()
        );
        // A HOSTNAME:port is accepted at construction (resolved later, not via SocketAddr parse).
        assert!(
            Rfc2136Provider::new(
                "ns1.example.com:53",
                "example.com",
                "k",
                "c2VjcmV0",
                "hmac-sha256"
            )
            .is_ok()
        );
        // Empty algorithm string defaults to hmac-sha256.
        assert!(Rfc2136Provider::new("192.0.2.1:53", "example.com", "k", "c2VjcmV0", "").is_ok());
        // Bad nameserver (no port).
        assert!(
            Rfc2136Provider::new(
                "ns1.example.com",
                "example.com",
                "k",
                "c2VjcmV0",
                "hmac-sha256"
            )
            .is_err()
        );
        assert!(
            Rfc2136Provider::new(
                "not-a-nameserver",
                "example.com",
                "k",
                "c2VjcmV0",
                "hmac-sha256"
            )
            .is_err()
        );
        // Empty zone / key name rejected.
        assert!(Rfc2136Provider::new("192.0.2.1:53", "", "k", "c2VjcmV0", "hmac-sha256").is_err());
        assert!(
            Rfc2136Provider::new("192.0.2.1:53", "example.com", "", "c2VjcmV0", "hmac-sha256")
                .is_err()
        );
        // Port 0 rejected (cleaner than a late connect failure).
        assert!(
            Rfc2136Provider::new("192.0.2.1:0", "example.com", "k", "c2VjcmV0", "hmac-sha256")
                .is_err()
        );
        // Non-base64 secret, and empty secret, rejected.
        assert!(
            Rfc2136Provider::new(
                "192.0.2.1:53",
                "example.com",
                "k",
                "!!! not base64 !!!",
                "hmac-sha256"
            )
            .is_err()
        );
        assert!(
            Rfc2136Provider::new("192.0.2.1:53", "example.com", "k", "", "hmac-sha256").is_err()
        );
        // Unsupported algorithm.
        assert!(
            Rfc2136Provider::new("192.0.2.1:53", "example.com", "k", "c2VjcmV0", "hmac-md5")
                .is_err()
        );
    }

    #[test]
    pub(super) fn record_and_zone_rejects_record_outside_zone() {
        let p = Rfc2136Provider::new(
            "192.0.2.1:53",
            "example.com",
            "acme-key",
            "c2VjcmV0",
            "hmac-sha256",
        )
        .unwrap();
        // In-zone record is accepted (no panic, builds record+zone).
        assert!(
            p.record_and_zone("_acme-challenge.example.com", "v")
                .is_ok()
        );
        // Out-of-zone record is a clean error, NOT a hickory zone_of panic.
        let p2 = Rfc2136Provider::new(
            "192.0.2.1:53",
            "other.net",
            "acme-key",
            "c2VjcmV0",
            "hmac-sha256",
        )
        .unwrap();
        assert!(
            p2.record_and_zone("_acme-challenge.example.com", "v")
                .is_err()
        );
    }

    /// Execution-backed proof of the RFC2136 wire path: build the EXACT UPDATE messages
    /// `create_txt`/`delete_txt` send (the same `update_message::append`/`delete_by_rdata` the
    /// hickory client calls, from our `record_and_zone`, TSIG-signed with our `signer()`), then
    /// run the SERVER's own verification (`verify_message_byte` — the BADSIG check a real
    /// BIND/Knot/PowerDNS performs) and assert they're well-formed OpCode::Update messages
    /// carrying the `_acme-challenge` TXT. This proves the TSIG key/alg/name + message
    /// construction would be accepted by a real RFC2136 server, without one in the loop.
    #[test]
    fn rfc2136_update_messages_are_valid_signed_updates() {
        use hickory_client::proto::op::{Message, OpCode, update_message};
        use hickory_client::proto::rr::RecordType;
        use hickory_client::proto::serialize::binary::BinEncodable;

        let p = Rfc2136Provider::new(
            "ns1.example.com:53",
            "example.com",
            "acme-key",
            "c2VjcmV0",
            "hmac-sha256",
        )
        .unwrap();
        let (record, zone) = p
            .record_and_zone("_acme-challenge.example.com", "tok-base64url-value")
            .unwrap();
        let signer = p.signer().unwrap();
        let now = 1_700_000_000u32;

        // create_txt path: client.append(record, zone, false) == update_message::append + TSIG.
        let mut add = update_message::append(record.clone().into(), zone.clone(), false, true);
        add.finalize(&signer, now).expect("TSIG-sign append");
        let add_bytes = add.to_bytes().expect("encode append");
        signer
            .verify_message_byte(None, &add_bytes, true)
            .expect("a real server's TSIG verify accepts the append");
        let parsed = Message::from_vec(&add_bytes).unwrap();
        assert_eq!(parsed.op_code(), OpCode::Update);
        assert!(
            parsed.name_servers().iter().any(|r| {
                r.record_type() == RecordType::TXT
                    && r.name()
                        .to_ascii()
                        .starts_with("_acme-challenge.example.com")
            }),
            "append UPDATE must carry the _acme-challenge TXT in the update section: {parsed:?}"
        );

        // delete_txt path: client.delete_by_rdata(record, zone) == update_message::delete_by_rdata + TSIG.
        let mut del = update_message::delete_by_rdata(record.into(), zone, true);
        del.finalize(&signer, now).expect("TSIG-sign delete");
        let del_bytes = del.to_bytes().expect("encode delete");
        signer
            .verify_message_byte(None, &del_bytes, true)
            .expect("a real server's TSIG verify accepts the delete");
        assert_eq!(
            Message::from_vec(&del_bytes).unwrap().op_code(),
            OpCode::Update
        );

        // A DIFFERENT key must NOT verify our message (proves the check is real, not a no-op).
        let other = Rfc2136Provider::new(
            "ns1.example.com:53",
            "example.com",
            "acme-key",
            "ZGlmZmVyZW50",
            "hmac-sha256",
        )
        .unwrap()
        .signer()
        .unwrap();
        assert!(
            other.verify_message_byte(None, &add_bytes, true).is_err(),
            "wrong TSIG key must be rejected"
        );
    }

    #[test]
    fn fqdn_normalizes_to_single_trailing_dot() {
        assert_eq!(
            fqdn("_acme-challenge.example.com").unwrap().to_string(),
            "_acme-challenge.example.com."
        );
        assert_eq!(fqdn("example.com.").unwrap().to_string(), "example.com.");
    }

    #[test]
    fn signer_builds_for_valid_config() {
        let p = Rfc2136Provider::new(
            "192.0.2.1:53",
            "example.com",
            "acme-key",
            "c2VjcmV0",
            "hmac-sha512",
        )
        .unwrap();
        assert!(p.signer().is_ok());
    }
}
