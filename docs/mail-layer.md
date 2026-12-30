# The mail layer: bake, settings, first boot

What a managed mailbox VM runs (`docs/managed-mailboxes-design.md` §3.2, §3.3, §8.4). Read this
before touching `images/stalwart/`, `tools/stalwart/` or `crates/jkbase-agent/src/mailbox/`.

## Bake

```bash
tools/stalwart/source-archive.sh <stalwart-checkout> <commit> <dir>
tools/stalwart/build.sh <dir>/stalwart-source-<commit>.tar.zst .firecracker/assets/stalwart
ONLY=stalwart tools/build-base-layer.sh
tools/stalwart/publish-source.sh <dir>/stalwart-source-<commit>.tar.zst .firecracker/assets/stalwart/build.json
tools/ship-stalwart-layer.sh <host>
```

1. **Source archive:** our Stalwart without the code under its enterprise licence alone, every
   dependency's source, and how to build it. The same commit gives the same bytes. The checkout is
   the operator's; a clone of jkbase alone can't make a mail layer, and says so.
2. **Build:** from the archive only, offline, into a static program. `check-program.sh` refuses one
   with enterprise features, that isn't static, or whose memory allocator doesn't have our settings.
   `build.json` records the commit and the hashes of the archive and the program.
3. **Layer:** `/opt/stalwart` as `stage.sh` lays it out, put in the store as `runtimes.stalwart`.
   The entry also has `engine_version`, `source_commit` and `source_sha256`. A full bake keeps it.

4. **Ship:** refused until anyone can download the source the layer was built from, with the SHA-256 it names. The one
   exception, `--unpublished-for-operator`, ships one that isn't; the server starts it only on an offer to give the source on request: [mail-vm.md](mail-vm.md#the-address-of-the-source).

**Keep the archive that was built**, and never delete its release, for as long as any VM runs its layer: it is the source we
have to offer. One packed again with other tools here may have other bytes.

## Publish the source

Our mail server is a modified Stalwart, so its users must be offered the source of the version that runs (AGPL §13). It is
to be published at `github.com/joeleaver/jkbase-mail-server`: one commit, one tag `v<version>-<first 12 of the commit>` and one
release for each version. The repository has the source without the libraries; the release has the whole archive. The checkout's own
history is never pushed: upstream's has files under the enterprise licence alone.

**Nothing is published yet** (2026-12-30). Publishing isn't a condition for customers' mailboxes: until then any mailbox user
who asks gets the source, free ([mail-source.md](mail-source.md), [mail-vm.md](mail-vm.md#the-address-of-the-source)).

Each VM names the tag of the layer it has: [mail-vm.md](mail-vm.md#the-address-of-the-source).

Before each version is packed, by hand:

- **Read what changed since the last one,** and get the operator's yes to publishing it.
- Bring `tools/stalwart/source-readme.md` up to date: it says what we changed, and goes into the archive.

`publish-source.sh --dry-run` then runs every check without a login; without the flag it publishes. It refuses an archive that
`build.json` doesn't say was built, code under the enterprise licence alone, a library whose licence isn't on its list, what looks like a secret, and
any name on the operator's private list (`~/.config/jkbase/private-words`). It never changes a version that is there; run
again after an interruption, it finishes the same one. At the end it downloads the archive as a stranger would.

The repository has to be there first, made by hand once: public, with issues, wiki, projects and discussions off.

## Settings

`images/stalwart/settings.json` is a list of steps, applied in order over JMAP:

| Step | Does |
|---|---|
| `set` | the one object of a kind |
| `only` | exactly these objects of a kind, matched by `key`; any other is deleted |
| `ensure` | these objects, whatever else there is |
| `create` | made each time, as for a task |

`${layer}`, `${data}`, `${hostname}`, `${source_url}` and `${id:<kind>:<key>}` are filled in. Each step
says why it is there. Traps, all found by running it:

- **A kind left empty gets Stalwart's defaults back at the next normal start.** So does a single
  object that is set to exactly its built-in value, as that isn't stored (`x:Asn` as `Disabled`).
- A field dropped from the file keeps its last value on disks that had it. Name it once more, with
  its default.
- A wait of zero counts as none given.
- `X-Forwarded-For` is believed from any peer, whatever the trusted networks say. So it is off, and the client's address is
  the connection's.
- A refused command ends an IMAP session. What mail programs send unasked must be permitted.
- **The script `own-address`** lets a mail program send only as itself: one `From` with one address, the envelope sender's,
  and the same for `Sender` if there is one. It refuses first and accepts at the end, for a script that runs into its limit
  counts as accepted. In it `$${` stands for `${`. It can't see a bare CR within a header.

A changed settings file reaches a VM only in a layer: raise its `version`, bake and ship again.

## What the host has to do

- **Name the client on every connection**, on all four ports, with a PROXY header; itself for its own calls and deliveries.
  Without one the connection is closed. One connection never carries two clients. A header without an address (`LOCAL`,
  `UNKNOWN`) counts as the host itself, so never use one for a client.
- **Deliver as itself:** LMTP takes mail from the host's address only (else `550`, for good), and none from a sender at `jkbase.internal`. The host's
  probe uses the empty sender.

`host@` and `probe@jkbase.internal` don't exist for anyone else, invitations included.

## First boot

The host writes `_mailbox.json` (`MailboxFacts`: host name, source address, management secret,
time of a restore, and whether its hold lasts; in a hold the file is `_mailbox-held.json`, which an older agent doesn't find) into the metadata image and names the layer in `_layers.json` (`mail`). The agent
then, before it serves: applies the settings in a run bound to loopback with a random administrator;
makes the accounts `host` (management, from the host's address only) and `probe`; and after a restore
runs the server once with `--after-restore`. `/mnt/data/mailbox-state/applied.json` says what has been
applied, by hash. It all runs again when the settings, the program or the secret differ, and any part
of it can be cut short. Until it is done, the mail server isn't in the agent's health answer.

**While the facts say `hold_queue`** the server runs as the cluster role `queue-held` (`STALWART_ROLE`): it does everything but
work its queue. The health answer then has `queue_held`. Of a role it lacks Stalwart only logs an error, and sends, so the agent refuses
a layer whose settings don't make it (before version 5). Any other start names no role.

## Process test

```bash
tools/stalwart/stage.sh <build-dir> <layer-dir>
tools/stalwart/process-test.sh <layer-dir>
```

It runs the real program under the agent's own first boot, in a network namespace with the bridge's
addresses and no way out: no VM, no root, about 8 minutes; its files are in memory and nothing of it stays. It isn't in CI, which has no mail program.
Run it for every change to the settings, the first boot or the program, and before a layer ships.
