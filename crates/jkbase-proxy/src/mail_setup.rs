//! `autoconfig.{domain}` and `autodiscover.{domain}`: where Thunderbird and Outlook ask for a
//! customer's mail servers (docs/managed-mailboxes-design.md §8.6). The control API answers, and of
//! it **only the one path each program asks for** can be reached here. No tenant's site is behind
//! these names and nothing is woken.

use crate::body::ProxyBody;
use crate::forward::{bad_gateway, forward_to_api, not_found_plain};
use crate::headers::ClientInfo;
use crate::{SharedState, error};
use hyper::body::Incoming;
use hyper::header;
use hyper::{Method, Request, Response};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SetupHost {
    /// Thunderbird, and others that do as it does.
    Autoconfig,
    /// Outlook.
    Autodiscover,
}

/// Which of the two `hostname` is, if either.
pub(crate) fn setup_host(hostname: &str, domain: &str) -> Option<SetupHost> {
    match hostname.strip_suffix(domain)? {
        "autoconfig." => Some(SetupHost::Autoconfig),
        "autodiscover." => Some(SetupHost::Autodiscover),
        _ => None,
    }
}

/// The API's path for a request at `host`; `None`: nothing is there.
fn api_path(host: SetupHost, method: &Method, path: &str) -> Option<&'static str> {
    match host {
        SetupHost::Autoconfig => (method == Method::GET
            && matches!(
                path,
                "/mail/config-v1.1.xml" | "/.well-known/autoconfig/mail/config-v1.1.xml"
            ))
        .then_some("/mail/config-v1.1.xml"),
        // Programs differ in how they write it.
        SetupHost::Autodiscover => (method == Method::POST
            && path.eq_ignore_ascii_case("/autodiscover/autodiscover.xml"))
        .then_some("/mail/autodiscover.xml"),
    }
}

pub(crate) async fn answer(
    shared: &SharedState,
    api_addr: &str,
    host: SetupHost,
    client: ClientInfo,
    mut req: Request<Incoming>,
) -> Response<ProxyBody> {
    let Some(path) = api_path(host, req.method(), req.uri().path()) else {
        return not_found_plain();
    };
    let to = match (host, req.uri().query()) {
        (SetupHost::Autoconfig, Some(query)) => format!("{path}?{query}").parse(),
        _ => path.parse(),
    };
    let Ok(to) = to else {
        return not_found_plain();
    };
    *req.uri_mut() = to;
    // Nobody signs in here, but a program may send the password all the same: it goes no further.
    for name in [header::AUTHORIZATION, header::COOKIE] {
        req.headers_mut().remove(name);
    }
    match forward_to_api(shared, api_addr, client, req).await {
        Ok(resp) => resp,
        Err(e) => {
            error!(error = %e, "mail setup forward failed");
            bad_gateway()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_platforms_two_names() {
        let of = |h: &str| setup_host(h, "test.local");
        assert_eq!(of("autoconfig.test.local"), Some(SetupHost::Autoconfig));
        assert_eq!(of("autodiscover.test.local"), Some(SetupHost::Autodiscover));
        for other in [
            "test.local",
            "autoconfig",
            "autoconfig.a.example",
            "autodiscover.a.example",
            "x.autoconfig.test.local",
            "xautoconfig.test.local",
            "autoconfig.eviltest.local",
        ] {
            assert_eq!(of(other), None, "{other}");
        }
    }

    #[test]
    fn one_path_each() {
        use SetupHost::{Autoconfig, Autodiscover};
        let (get, post) = (Method::GET, Method::POST);
        let config = Some("/mail/config-v1.1.xml");
        assert_eq!(api_path(Autoconfig, &get, "/mail/config-v1.1.xml"), config);
        let known = "/.well-known/autoconfig/mail/config-v1.1.xml";
        assert_eq!(api_path(Autoconfig, &get, known), config);
        for path in [
            "/autodiscover/autodiscover.xml",
            "/Autodiscover/Autodiscover.xml",
        ] {
            let to = Some("/mail/autodiscover.xml");
            assert_eq!(api_path(Autodiscover, &post, path), to);
            assert_eq!(api_path(Autodiscover, &get, path), None);
            assert_eq!(api_path(Autoconfig, &post, path), None);
        }
        for path in ["/", "/login", "/projects", "/mail/config-v1.1.xml/../login"] {
            for host in [Autoconfig, Autodiscover] {
                assert_eq!(api_path(host, &get, path), None);
                assert_eq!(api_path(host, &post, path), None);
            }
        }
    }
}
