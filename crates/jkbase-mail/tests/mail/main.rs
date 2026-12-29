//! Every integration test of the crate, as one program: one of their own for each file would link the
//! edge and the real server side once per file. A new file goes beside these, with its `mod` here.
//! One file's tests: `cargo nextest run -p jkbase-mail --test mail -E 'test(/^inbound::/)'`.

mod common;

mod admission;
mod capabilities;
mod capabilities_page;
mod copies;
mod e2e;
mod envelope_addresses;
mod event_shares;
mod events;
mod inbound;
mod letter_ids;
mod letters;
mod mailto_unsub;
mod marketing;
mod smtp_in;
mod submission;
mod submission_caps;
