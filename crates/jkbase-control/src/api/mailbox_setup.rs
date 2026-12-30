//! The setup link's page (docs/managed-mailboxes-design.md §4.4): whoever has the link gets one app
//! password for one mailbox, once. Nobody is signed in here, so anyone can ask.
//!
//! - **Looking spends nothing**, since mail scanners and previews open links: only the button does.
//! - **The link is spent first**, in one write transaction, and the password made then: two clicks at
//!   once get one password. If none could be made, the link works again; if the host stops in
//!   between, it stays spent, and a new one is needed.
//! - A link that is wrong, spent, expired or withdrawn gets one answer.
//! - Its secret is 256 random bits, so nobody guesses it. The limits are for the load.

use super::mailbox_access::{mail_server_away, make_password, unkept};
use super::mailboxes::{answer, not_available};
use super::*;
use crate::store::{MailboxRefusal, SpentLink};
use axum::http::header;
use std::collections::HashMap;
use std::hash::Hash;
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);
/// Tries in a window from one address (IPv6: one /64).
const PER_IP: u32 = 20;
/// Links taken in a window for one project's mail server. Only right ones count, so that nobody
/// else can use it up.
const PER_PLANE: u32 = 10;
/// Questions for a mail program's settings in a window from one address: an office may be behind it.
const ASKS_PER_IP: u32 = 60;
/// More are not kept track of: then all start anew.
const TRACKED: usize = 20_000;

/// How often each key came in the current window.
struct Often<K>(Mutex<(Option<Instant>, HashMap<K, u32>)>);

impl<K> Default for Often<K> {
    fn default() -> Self {
        Self(Mutex::new((None, HashMap::new())))
    }
}

impl<K: Hash + Eq> Often<K> {
    /// Count one more; whether it is within `most`.
    fn allows(&self, key: K, most: u32, now: Instant) -> bool {
        let mut seen = self.0.lock().unwrap();
        let (since, counts) = &mut *seen;
        if since.is_none_or(|s| now.duration_since(s) >= WINDOW) || counts.len() >= TRACKED {
            *since = Some(now);
            counts.clear();
        }
        let n = counts.entry(key).or_default();
        *n = n.saturating_add(1);
        *n <= most
    }
}

#[derive(Default)]
pub struct Limits {
    by_ip: Often<Option<IpAddr>>,
    by_plane: Often<String>,
    asks: Often<Option<IpAddr>>,
}

impl Limits {
    /// Whether one more question for a mail program's settings may come from the caller.
    pub(super) fn asks(&self, headers: &HeaderMap, now: Instant) -> bool {
        self.asks.allows(caller(headers), ASKS_PER_IP, now)
    }
}

/// The caller's address as our own proxy names it, which takes off what a client says: the API and
/// the object store listen on loopback alone. Those without share one count.
pub(crate) fn caller(headers: &HeaderMap) -> Option<IpAddr> {
    let ip = headers.get("x-real-ip")?.to_str().ok()?.parse().ok()?;
    Some(match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => v4.into(),
            None => {
                let [a, b, c, d, ..] = v6.segments();
                Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0).into()
            }
        },
        v4 => v4,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TakeBody {
    plane: String,
    mailbox: String,
    secret: String,
}

pub(super) fn routes() -> Router<Arc<AppState>> {
    Router::new()
        .route("/mail/setup", get(page).post(take))
        .route("/mail/setup.js", get(script))
        .route("/mail/setup.css", get(style))
        .layer(DefaultBodyLimit::max(1024))
}

const PAGE_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
                           connect-src 'self'; base-uri 'none'; form-action 'self'; \
                           frame-ancestors 'none'";

/// Nothing from elsewhere, in no frame, kept nowhere, and the address is told to nobody.
pub(super) fn guarded(kind: &'static str, body: impl Into<Body>) -> Response {
    const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
                          connect-src 'self'; base-uri 'none'; form-action 'none'; \
                          frame-ancestors 'none'";
    let headers = [
        (header::CONTENT_TYPE, kind),
        (header::CONTENT_SECURITY_POLICY, POLICY),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::CACHE_CONTROL, "no-store"),
    ];
    (headers, body.into()).into_response()
}

/// The mail server is a changed Stalwart under the AGPL: its users are told where its source is.
/// `address` is a plain https URL ([`AppState::mail_source_page`]), so nothing in it needs escaping.
fn source_offer(address: &str) -> String {
    format!(
        r#"<p id="source">
        The mail server is a modified version of Stalwart, free software under the GNU AGPL,
        version 3. You can get the complete source of the version you use, free of charge:
        <a href="{address}" target="_blank" rel="noopener noreferrer">{address}</a>
      </p>"#
    )
}

async fn page(State(state): State<Arc<AppState>>) -> Response {
    if !state.mailboxes {
        return StatusCode::NOT_FOUND.into_response();
    }
    let source = state.mail_source_page.as_deref().map(source_offer);
    let page = include_str!("setup_page/setup.html");
    let page = page.replace("<!-- source -->", source.as_deref().unwrap_or_default());
    let mut page = guarded("text/html; charset=utf-8", page);
    // Its one form asks for the Apple profile.
    let policy = HeaderValue::from_static(PAGE_POLICY);
    let headers = page.headers_mut();
    headers.insert(header::CONTENT_SECURITY_POLICY, policy);
    page
}

async fn script() -> Response {
    guarded(
        "text/javascript; charset=utf-8",
        include_str!("setup_page/setup.js"),
    )
}

async fn style() -> Response {
    guarded(
        "text/css; charset=utf-8",
        include_str!("setup_page/setup.css"),
    )
}

pub(super) fn too_often() -> Response {
    let wait = [(header::RETRY_AFTER, "60")];
    let why = answer(
        StatusCode::TOO_MANY_REQUESTS,
        "too many tries; wait a minute",
    );
    (wait, why).into_response()
}

/// `POST /mail/setup`
async fn take(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(b): Json<TakeBody>,
) -> Response {
    if !state.mailboxes {
        return not_available();
    }
    let limits = &state.setup_limits;
    if !limits
        .by_ip
        .allows(caller(&headers), PER_IP, Instant::now())
    {
        return too_often();
    }
    // To its end without the client: one that leaves doesn't cost the link.
    match tokio::spawn(async move { spend(&state, b).await }).await {
        Ok(response) => unkept(response),
        Err(e) => internal_error(e),
    }
}

fn no_link() -> Response {
    answer(
        StatusCode::NOT_FOUND,
        "this link doesn't work: it was used, has expired or was withdrawn",
    )
}

fn no_password_now() -> Response {
    answer(
        StatusCode::CONFLICT,
        "this mailbox can't get a password now; ask whoever sent you the link",
    )
}

async fn spend(state: &Arc<AppState>, b: TakeBody) -> Response {
    let (store, now) = (&state.store, crate::auth::timestamp());
    // All here that can say no does before anything is written: a link can be tried for as long as it
    // works, and each spending is a line in the project's record.
    match store.mailbox_setup_waits(&b.plane, &b.mailbox, &b.secret, now) {
        Ok(Some(Ok(()))) => {}
        // Its mail server hasn't made the mailbox yet: that takes a moment.
        Ok(Some(Err(MailboxRefusal::NotReady))) => return mail_server_away(),
        Ok(Some(Err(_))) => return no_password_now(),
        Ok(None) => return no_link(),
        Err(e) => return internal_error(e),
    }
    let within = &state.setup_limits.by_plane;
    if !within.allows(b.plane.clone(), PER_PLANE, Instant::now()) {
        return too_often();
    }
    let spent = match store.spend_mailbox_setup(&b.plane, &b.mailbox, &b.secret, now) {
        Ok(Some(spent)) => spent,
        Ok(None) => return no_link(),
        Err(e) => return internal_error(e),
    };
    let SpentLink {
        project_id,
        tenant_id,
        link,
    } = spent;
    let what = PasswordRequest {
        project_id,
        tenant_id,
        operator: false,
        mailbox_id: b.mailbox.clone(),
        name: "setup link".into(),
    };
    let why = match make_password(state, &b.plane, what).await {
        Ok(made) => return Json(made).into_response(),
        Err(why) => why,
    };
    if let Err(e) = store.unspend_mailbox_setup(&b.plane, &b.mailbox, &link) {
        tracing::warn!(error = %e, "a setup link stays spent, and gave no password");
    }
    match why {
        PasswordError::Unavailable | PasswordError::Refused(MailboxRefusal::NotReady) => {
            mail_server_away()
        }
        PasswordError::Refused(_) => no_password_now(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_window_ends_and_one_key_uses_up_no_other() {
        let (often, now) = (Often::default(), Instant::now());
        assert!((0..3).all(|_| often.allows(1, 3, now)));
        assert!(!often.allows(1, 3, now) && often.allows(2, 3, now));
        assert!(often.allows(1, 3, now + WINDOW));
        for key in 0..2 * TRACKED {
            often.allows(key, 3, now + WINDOW);
        }
        assert!(often.0.lock().unwrap().1.len() <= TRACKED);
    }

    #[test]
    fn an_ipv6_caller_is_its_network() {
        let of = |ip: &str| {
            let mut h = HeaderMap::new();
            h.insert("x-real-ip", ip.parse().unwrap());
            caller(&h)
        };
        assert_eq!(of("2001:db8:1:2::3"), of("2001:db8:1:2:ffff::9"));
        assert_ne!(of("2001:db8:1:2::3"), of("2001:db8:1:3::3"));
        assert_eq!(of("::ffff:192.0.2.1"), of("192.0.2.1"));
        assert_ne!(of("192.0.2.1"), of("192.0.2.2"));
        assert_eq!(of("nobody"), None);
    }
}
