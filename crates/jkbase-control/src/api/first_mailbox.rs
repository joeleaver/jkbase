//! The first mailbox of all (docs/managed-mailboxes-design.md §3.1). With it the store comes to
//! need `mailboxes`: from then on no build of the server or the mail edge without them starts on
//! this machine, and nothing takes that back. So it is an operator's to make, however many projects
//! have mail approved, and only while the mail edge **that runs** can do mailboxes: otherwise the
//! need would refuse that edge's own next start.
//!
//! The need is written with the mailbox, in one transaction ([`Store::add_mailbox`]): a mailbox that
//! is refused for any reason leaves none behind.

use super::mailboxes::answer;
use super::*;
use jkbase_common::needs::{MAILBOXES, PATH_CAPABILITIES, can_do};
use std::time::Duration;

const ASK_FOR: Duration = Duration::from_secs(5);
/// Far more than the names of all there is.
const MAX_ANSWER: usize = 4096;

/// For [`crate::store::By::first`]. `None`: it isn't asked for by an operator, and refused if it
/// would be the first; or the first is long made.
pub(super) async fn may_be<'a>(
    state: &'a AppState,
    headers: &HeaderMap,
) -> Result<Option<&'a std::path::Path>, Box<Response>> {
    match state.store.has_need(&MAILBOXES) {
        Ok(true) => return Ok(None),
        Ok(false) => {}
        Err(e) => return Err(Box::new(internal_error(e))),
    }
    if !state.is_admin_request(headers) {
        return Ok(None);
    }
    let no = |why: String| {
        let why = format!("the first mailbox can't be made: {why}");
        Err(Box::new(answer(StatusCode::SERVICE_UNAVAILABLE, why)))
    };
    let Some(file) = &state.needs_file else {
        return no("this server has no list of needs to record it in".into());
    };
    let Some(edge) = &state.mail_edge_addr else {
        return no("this server has no mail edge (JKBASE_MAIL_EDGE_ADDR)".into());
    };
    match ask(edge).await {
        Ok(text) => match can_do(&text, &MAILBOXES) {
            Some(true) => Ok(Some(file)),
            Some(false) => {
                no("the mail edge that runs can't do mailboxes; install a newer one".into())
            }
            None => no("the mail edge that runs doesn't say what it can do".into()),
        },
        Err(e) => no(format!(
            "the mail edge can't be asked what it can do: {e:#}"
        )),
    }
}

/// What the edge that runs says it can do. One from before the question has no such page.
async fn ask(edge: &str) -> anyhow::Result<String> {
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(ASK_FOR)
        .build()?;
    let url = format!("http://{edge}{PATH_CAPABILITIES}");
    let mut res = client.get(url).send().await?;
    anyhow::ensure!(
        res.status() == StatusCode::OK,
        "it answers {}, as one that is too old does",
        res.status()
    );
    let mut text = Vec::new();
    while let Some(piece) = res.chunk().await? {
        text.extend_from_slice(&piece);
        anyhow::ensure!(text.len() <= MAX_ANSWER, "its answer is too long");
    }
    Ok(String::from_utf8(text)?)
}

pub(super) fn operator_only() -> Response {
    answer(
        StatusCode::FORBIDDEN,
        "the first mailbox of this platform is an operator's to make (--as-operator): after it no \
         older version of jkbase starts here",
    )
}

/// For a customer that switches its project's mailboxes on before there is a first one. The console
/// shows it as it is.
pub(super) fn operator_enables() -> Response {
    answer(
        StatusCode::FORBIDDEN,
        "mailboxes aren't open to every project here yet: until this platform has its first \
         mailbox, an operator switches them on (--as-operator)",
    )
}

#[cfg(test)]
#[path = "first_mailbox_tests.rs"]
mod tests;
