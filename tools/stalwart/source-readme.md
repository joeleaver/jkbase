# jkbase mail server

A **modified version of [Stalwart](https://github.com/stalwartlabs/stalwart)** @VERSION@, the mail and
collaboration server by Stalwart Labs. jkbase runs it for its managed mailboxes. It is published
here so that everyone who uses those mailboxes can get the source of the server they talk to, as
section 13 of the GNU Affero General Public License asks.

This is not Stalwart's own repository, and it is not affiliated with or endorsed by Stalwart Labs.
If you want a mail server to run yourself, take
[theirs](https://github.com/stalwartlabs/stalwart). Please don't report anything about this version
to them.

## Versions

Each version is one commit and one tag, `v<Stalwart version>-<commit of our copy>`. This one is
`@COMMIT@`. [Releases](https://github.com/joeleaver/jkbase-mail-server/releases) has a complete
archive of each, with the source of every library, and its SHA-256. A version stays there for as
long as a server runs it.

## What was changed

Based on Stalwart @BASE@. Changed by Joe Leaver from December 2026; [CHANGES.md](CHANGES.md) has every
changed file with its date.

- Mail is stored in [rhypedb](https://github.com/joeleaver/rhypedb), and stored files are written
  so that they survive a crash or a full disk.
- The server names the address of its source to those who use it.
- A mailbox restored from a copy makes mail programs load it afresh.
- A start that needs no network.
- Smaller fixes and limits.
- Taken out, whole files and parts of others: everything under Stalwart's enterprise licence alone, and what only serves
  Stalwart's own repository (workflows, forms, installers, contribution and security pages).

## Building

See [BUILD.md](BUILD.md).

## Licence

The GNU Affero General Public License, version 3: [LICENSES/AGPL-3.0-only.txt](LICENSES/AGPL-3.0-only.txt).
There is no warranty. Source files say at the top whose they are and under which licence. Where one
names Stalwart's enterprise licence as a second choice, that choice is Stalwart Labs' to give, not
ours; its text is kept because those files name it.

Copyright (C) 2020 Stalwart Labs LLC
Copyright (C) 2026 Joe Leaver, for the changes

The libraries have their own licences: each one's `Cargo.toml` in the release archive names it, and
most have its text beside that. Stalwart's name and logo are Stalwart Labs'; where they are still in
the source, that is what their code came with, not a claim of ours.
