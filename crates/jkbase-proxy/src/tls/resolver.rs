//! The SNI cert resolver: exact per-host cert, then the platform wildcards, then the one
//! tenant wildcard covering a single label.

use super::files::{FILES_LABEL, SIGNED_LABEL};
use jkbase_common::routing::{normalize_host, wildcard_key};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use tokio_rustls::rustls::server::{ClientHello, ResolvesServerCert};
use tokio_rustls::rustls::sign::CertifiedKey;

/// rustls cert resolver: picks a cert by SNI. Lives behind `Arc` and is shared
/// with the running `ServerConfig`; its certs are swapped in place on renewal.
#[derive(Debug)]
pub(super) struct Resolver {
    pub(super) platform_domain: String,
    pub(super) wildcard: RwLock<Option<Arc<CertifiedKey>>>,
    /// The `*.db.{domain}` wildcard for the managed-DB reach plane. A SEPARATE slot
    /// because `*.{domain}` (one label) can't validate a two-label `<proj>.db.{domain}`
    /// host — the resolver serves this more-specific cert for `.db.{domain}` SNIs
    /// (longest-zone-first). `None` until provisioned, so DB ingress fails closed.
    pub(super) db_wildcard: RwLock<Option<Arc<CertifiedKey>>>,
    /// The `*.mail.{domain}` wildcard of the managed mailboxes, a slot of its own for the same
    /// reason. `None` until provisioned, which only happens once the mail ports are on.
    pub(super) mail_wildcard: RwLock<Option<Arc<CertifiedKey>>>,
    /// The `*.files.{domain}` and `*.signed.{domain}` wildcards of the files addresses. `None`
    /// until provisioned, which only happens once the address is on.
    pub(super) files_wildcard: RwLock<Option<Arc<CertifiedKey>>>,
    pub(super) signed_wildcard: RwLock<Option<Arc<CertifiedKey>>>,
    pub(super) hosts: RwLock<HashMap<String, Arc<CertifiedKey>>>,
}

impl ResolvesServerCert for Resolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let Some(sni) = hello.server_name() else {
            // SNI-less clients get the apex wildcard. The DB demux additionally requires
            // a present `.db.{domain}` SNI + the `jkbase-db` ALPN and drops anything
            // else before it can wake a VM ([R6]/[R7]), so serving the apex here is safe.
            return self.wildcard.read().unwrap().clone();
        };
        self.select(&normalize_host(sni))
    }
}

impl Resolver {
    /// Cert for a normalized SNI, mirroring routing precedence: an exact per-host cert,
    /// then the platform wildcards, then — off-platform only — the ONE tenant wildcard
    /// covering exactly one label (`*.sub.example.com` for `abc.sub.example.com`).
    /// Every key is platform-held, so serving a tenant wildcard's cert for a host a
    /// different tenant registered exactly (before its own cert lands) discloses nothing;
    /// routing still sends that host to its exact owner.
    fn select(&self, sni: &str) -> Option<Arc<CertifiedKey>> {
        if sni.contains('*') {
            return None;
        }
        let hosts = self.hosts.read().unwrap();
        if let Some(ck) = hosts.get(sni).cloned() {
            return Some(ck);
        }
        let apex = || self.wildcard.read().unwrap().clone();
        match classify_wildcard(sni, &self.platform_domain) {
            WildcardKind::Db => self.db_wildcard.read().unwrap().clone(),
            WildcardKind::Mail => self.mail_wildcard.read().unwrap().clone(),
            // Without one, what these names always got: a certificate that doesn't cover them.
            WildcardKind::Files => self.files_wildcard.read().unwrap().clone().or_else(apex),
            WildcardKind::Signed => self.signed_wildcard.read().unwrap().clone().or_else(apex),
            WildcardKind::Apex => apex(),
            // A tenant wildcard, else a known-but-not-yet-issued custom domain (or an
            // unknown SNI): fail cleanly.
            WildcardKind::None => wildcard_key(sni).and_then(|k| hosts.get(&k).cloned()),
        }
    }
}

/// Which platform wildcard (if any) covers `sni`. The zones below `{domain}` (`.db.{domain}`, …)
/// are checked FIRST (longest-zone-first): `<proj>.db.{domain}` ends with both `.db.{domain}` and
/// `.{domain}`, but only the dedicated `*.db.{domain}` cert validates its two labels.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum WildcardKind {
    Apex,
    Db,
    Mail,
    Files,
    Signed,
    None,
}

pub(super) fn classify_wildcard(sni: &str, platform_domain: &str) -> WildcardKind {
    if sni.ends_with(&format!(".db.{platform_domain}")) {
        WildcardKind::Db
    } else if sni.ends_with(&format!(".mail.{platform_domain}")) {
        WildcardKind::Mail
    } else if sni.ends_with(&format!(".{FILES_LABEL}.{platform_domain}")) {
        WildcardKind::Files
    } else if sni.ends_with(&format!(".{SIGNED_LABEL}.{platform_domain}")) {
        WildcardKind::Signed
    } else if sni == platform_domain || sni.ends_with(&format!(".{platform_domain}")) {
        WildcardKind::Apex
    } else {
        WildcardKind::None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls::cert_files::certified_key_from_pem;
    use rcgen::{CertificateParams, KeyPair};

    #[test]
    fn classify_wildcard_prefers_the_db_zone() {
        let d = "jkbase.app";
        // `<proj>.db.{domain}` → the dedicated db wildcard (longest-zone-first), even
        // though it also ends with `.{domain}`.
        assert_eq!(
            classify_wildcard("myapp.db.jkbase.app", d),
            WildcardKind::Db
        );
        // Ordinary project + infra subdomains → apex wildcard.
        assert_eq!(classify_wildcard("myapp.jkbase.app", d), WildcardKind::Apex);
        assert_eq!(
            classify_wildcard("storage.jkbase.app", d),
            WildcardKind::Apex
        );
        assert_eq!(classify_wildcard("jkbase.app", d), WildcardKind::Apex);
        // A bare `db.jkbase.app` (no label before `.db`) is NOT a db-zone host — the
        // apex wildcard covers it; we never serve it anyway.
        assert_eq!(classify_wildcard("db.jkbase.app", d), WildcardKind::Apex);
        // The mail zone likewise; `mail.{domain}` itself is the mail edge's page.
        assert_eq!(
            classify_wildcard("mbx-0a.mail.jkbase.app", d),
            WildcardKind::Mail
        );
        assert_eq!(classify_wildcard("mail.jkbase.app", d), WildcardKind::Apex);
        assert_eq!(classify_wildcard("xmail.jkbase.app", d), WildcardKind::Apex);
        // The files addresses likewise; `files.{domain}` itself is a name like any other.
        let kind = |sni| classify_wildcard(sni, d);
        assert_eq!(kind("myapp.files.jkbase.app"), WildcardKind::Files);
        assert_eq!(kind("myapp.signed.jkbase.app"), WildcardKind::Signed);
        assert_eq!(kind("files.jkbase.app"), WildcardKind::Apex);
        assert_eq!(kind("myfiles.jkbase.app"), WildcardKind::Apex);
        // Off-platform SNI → no platform cert.
        assert_eq!(classify_wildcard("evil.com", d), WildcardKind::None);
    }

    /// A self-signed cert for `names`, as a resolver entry.
    fn ck(names: &[&str]) -> Arc<CertifiedKey> {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let key = KeyPair::generate().unwrap();
        let params =
            CertificateParams::new(names.iter().map(|n| n.to_string()).collect::<Vec<_>>())
                .unwrap();
        let cert = params.self_signed(&key).unwrap();
        Arc::new(
            certified_key_from_pem(cert.pem().as_bytes(), key.serialize_pem().as_bytes()).unwrap(),
        )
    }

    /// A resolver holding the platform certs; returns it + the apex wildcard.
    fn resolver() -> (Resolver, Arc<CertifiedKey>) {
        let (apex, db) = (ck(&["*.jkbase.app"]), ck(&["*.db.jkbase.app"]));
        let r = Resolver {
            platform_domain: "jkbase.app".into(),
            wildcard: RwLock::new(Some(apex.clone())),
            db_wildcard: RwLock::new(Some(db)),
            mail_wildcard: RwLock::new(None),
            files_wildcard: RwLock::new(None),
            signed_wildcard: RwLock::new(None),
            hosts: RwLock::new(HashMap::new()),
        };
        (r, apex)
    }

    #[test]
    fn sni_prefers_exact_then_platform_then_single_label_tenant_wildcard() {
        let (r, apex) = resolver();
        let wild = ck(&["*.sub.example.com"]);
        let exact = ck(&["special.sub.example.com"]);
        r.hosts
            .write()
            .unwrap()
            .insert("*.sub.example.com".into(), wild.clone());
        r.hosts
            .write()
            .unwrap()
            .insert("special.sub.example.com".into(), exact.clone());
        let pick = |sni: &str| r.select(&normalize_host(sni));

        // Any one label → the tenant wildcard (case- and root-dot-insensitive).
        assert!(Arc::ptr_eq(&pick("abc.sub.example.com").unwrap(), &wild));
        assert!(Arc::ptr_eq(&pick("ABC.Sub.Example.com.").unwrap(), &wild));
        // An exact per-host cert wins over the wildcard that also covers it.
        assert!(Arc::ptr_eq(
            &pick("special.sub.example.com").unwrap(),
            &exact
        ));
        // Single-level only (RFC 6125): neither the base nor a deeper name is covered.
        assert!(pick("a.b.sub.example.com").is_none());
        assert!(pick("sub.example.com").is_none());
        // A literal `*` SNI never selects a wildcard slot.
        assert!(pick("*.sub.example.com").is_none());
        // Platform names keep the platform wildcard.
        assert!(Arc::ptr_eq(&pick("app.jkbase.app").unwrap(), &apex));
    }

    #[test]
    fn a_tenant_wildcard_can_never_shadow_platform_names() {
        let (r, apex) = resolver();
        // Control never admits these, but even if a key slipped in, platform SNIs are
        // classified BEFORE the tenant-wildcard fallback.
        let rogue = ck(&["*.jkbase.app"]);
        r.hosts
            .write()
            .unwrap()
            .insert("*.jkbase.app".into(), rogue.clone());
        let got = r.select("api.jkbase.app").unwrap();
        assert!(Arc::ptr_eq(&got, &apex));
        assert!(!Arc::ptr_eq(&got, &rogue));
    }
}
