# Operator and design documents

Using jkbase? Read the [guides](guide/README.md). This page lists what's for whoever runs a platform, and for
whoever changes the code.

## Running a platform

| Document | Read it to |
|---|---|
| [self-hosting.md](self-hosting.md) | Set up a development box or a server, and see which features are optional |
| [server-secret-files.md](server-secret-files.md) | Keep the server's tokens in files instead of its environment |
| [start-check.md](start-check.md) | Understand the check before each start of the server |
| [mail-activation-runbook.md](mail-activation-runbook.md) | Switch on mail for apps, with the record of how it was done on the hosted platform |
| [operating-mail.md](operating-mail.md) | Approve mail, set up a customer's mail for them, watch, pause |
| [mail-vm.md](mail-vm.md) | Run the VMs that hold mailboxes: limits, upgrades, restores |
| [mailbox-client-ports.md](mailbox-client-ports.md) | Open or close the ports mail programs use |
| [mail-layer.md](mail-layer.md), [mail-source.md](mail-source.md) | Bake the mail server layer; find the source of the mail server |
| [vm-launch-operations.md](vm-launch-operations.md) | Replace the VMs an earlier release started, put that off, or go back to that release |
| [static-edge-rollout.md](static-edge-rollout.md) | Serve static files without the VM, compressed; the off switches |
| [files-address.md](files-address.md) | Switch the public files address on or off |
| [cdn-operations.md](cdn-operations.md) | Set up the CDN, budgets, zones, what to do when it stops |
| [keeper.md](keeper.md) | Look after the off-server backups |
| [restore-control.md](restore-control.md) | Set up disk backups; get the platform, a disk or a mail disk back (`restore-disk`) |
| [restore-files.md](restore-files.md) | Restore one project's object store by hand |
| [backup-watch.md](backup-watch.md) | Watch the platform during a first round of backups |

## Working on the code

| Document | Read it before |
|---|---|
| [ci-tiers.md](ci-tiers.md) | Changing CI or branch rules, promoting, releasing |
| [cli-release-signing.md](cli-release-signing.md) | Releasing the CLI or touching its installers |
| [server-crates.md](server-crates.md) | Moving code between the server's crates |

## Designs

Why things are as they are. A design is written before the work, so its text may differ from what was built;
the status at its top says what is live.

| Design | Status |
|---|---|
| [build-subsystem-design.md](build-subsystem-design.md) | Live |
| [build-io-priority-design.md](build-io-priority-design.md) | Live |
| [dockerfile-long-builds-design.md](dockerfile-long-builds-design.md) | Live, except the checkpoint at the network window |
| [monorepo-build-context.md](monorepo-build-context.md) | Live |
| [rust-compile-cache-design.md](rust-compile-cache-design.md) | Live |
| [trunk-static-buildpack-design.md](trunk-static-buildpack-design.md) | Live |
| [function-outbound-io-design.md](function-outbound-io-design.md) | Live |
| [managed-l4-udp-ingress-design.md](managed-l4-udp-ingress-design.md) | Live for UDP; no TCP |
| [smarter-l4-limiting-design.md](smarter-l4-limiting-design.md) | Partly live; no pressure-adaptive limits |
| [wildcard-domains.md](wildcard-domains.md) | Live |
| [static-edge-cdn-design.md](static-edge-cdn-design.md) | Static files, public files and CDN live; no signed links |
| [managed-mail-design.md](managed-mail-design.md) | Live; no event webhooks |
| [managed-mailboxes-design.md](managed-mailboxes-design.md) | Live; no webmail |
| [managed-rhypedb-design.md](managed-rhypedb-design.md) | Live up to P4; no browser access (P5) |
| [managed-rhypedb-backups-design.md](managed-rhypedb-backups-design.md) (P1), [tcp-ingress](managed-rhypedb-tcp-ingress-design.md), [p2](managed-rhypedb-p2-design.md), [p3](managed-rhypedb-p3-design.md), [p4](managed-rhypedb-p4-design.md) | Live |
| [cold-storage-tier-design.md](cold-storage-tier-design.md) | Backups live; the slow tier is built but not offered on the hosted platform |
| [disk-backups-design.md](disk-backups-design.md) | Live, opt-in per project |
| [hung-guest-design.md](hung-guest-design.md) | Live, except restarting a hung app or database |
| [storage-scale-out-design.md](storage-scale-out-design.md) | Partly built |
| [rootfs-cas-snapshot-durability.md](rootfs-cas-snapshot-durability.md) | Live |
| [vm-readoption-design.md](vm-readoption-design.md), [zero-bounce-phase2-design.md](zero-bounce-phase2-design.md) | Live |
