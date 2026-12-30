//! The parts of a visitor's request the edge reads, copied out of it so the request itself can
//! still go to the VM while the edge works on the blocking pool.

use hyper::HeaderMap;
use hyper::header::ACCEPT_ENCODING;
use jkbase_routing::Method;
use jkbase_routing::encoding::AcceptEncoding;
use jkbase_routing::policy::Conditionals;

/// The conditional and range headers, owned.
#[derive(Clone, Debug, Default)]
pub(crate) struct OwnedConds {
    pub(crate) range: Option<String>,
    pub(crate) if_none_match: Option<String>,
    pub(crate) if_modified_since: Option<String>,
    pub(crate) if_range: Option<String>,
}

impl OwnedConds {
    fn from_headers(h: &HeaderMap) -> Self {
        let get = |name: &str| {
            h.get(name)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        };
        Self {
            range: get("range"),
            if_none_match: get("if-none-match"),
            if_modified_since: get("if-modified-since"),
            if_range: get("if-range"),
        }
    }

    pub(crate) fn borrowed(&self) -> Conditionals<'_> {
        Conditionals {
            range: self.range.as_deref(),
            if_none_match: self.if_none_match.as_deref(),
            if_modified_since: self.if_modified_since.as_deref(),
            if_range: self.if_range.as_deref(),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct EdgeRequest {
    pub(crate) method: Method,
    /// HEAD: the answer carries the length a GET would send, and no body.
    pub(crate) head: bool,
    /// The URI path, still percent-encoded.
    pub(crate) path: String,
    pub(crate) query: Option<String>,
    pub(crate) upgrade: bool,
    /// The site the request's host is bound to (what the proxy sends the VM as
    /// `X-Jkbase-Site`).
    pub(crate) host_site: Option<String>,
    pub(crate) conds: OwnedConds,
    pub(crate) accept: AcceptEncoding,
}

impl EdgeRequest {
    pub(crate) fn from_request<B>(req: &hyper::Request<B>, host_site: Option<&str>) -> Self {
        let method = match *req.method() {
            hyper::Method::GET => Method::Get,
            hyper::Method::HEAD => Method::Head,
            _ => Method::Other,
        };
        Self {
            method,
            head: method == Method::Head,
            path: req.uri().path().to_string(),
            query: req.uri().query().map(str::to_string),
            upgrade: jkbase_wsproxy::is_upgrade_request(req.headers()),
            host_site: host_site.map(str::to_string),
            conds: OwnedConds::from_headers(req.headers()),
            accept: AcceptEncoding::parse(
                (req.headers().get_all(ACCEPT_ENCODING).iter()).filter_map(|v| v.to_str().ok()),
            ),
        }
    }

    /// Only GET and HEAD without an upgrade can ever get a static answer.
    pub(crate) fn may_be_static(&self) -> bool {
        matches!(self.method, Method::Get | Method::Head) && !self.upgrade
    }

    /// This request as the comparison resolves it: without the headers that depend on
    /// validators. The edge's `ETag` and `Last-Modified` differ from the VM's by design, so a VM
    /// 304 (or an `If-Range` it honoured) would otherwise always look like a difference.
    ///
    /// And as if it accepted no compressed copy: the VM sends files as they are.
    ///
    /// `vm_confirmed`: the VM answered 304. A validator that matches wins over a `Range` (RFC
    /// 9110 §13.2.2), so the VM never looked at the range, and what it confirmed is the whole
    /// file. (A 304 to a request with no validator confirms nothing: its range stays, and the
    /// answers differ.)
    pub(crate) fn for_comparison(&self, vm_confirmed: bool) -> Self {
        let mut r = self.clone();
        let asked = r.conds.if_none_match.is_some() || r.conds.if_modified_since.is_some();
        r.accept = AcceptEncoding::default();
        r.conds.if_none_match = None;
        r.conds.if_modified_since = None;
        r.conds.if_range = None;
        if vm_confirmed && asked {
            r.conds.range = None;
        }
        r
    }
}
