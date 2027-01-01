# Replacing VMs that an earlier release started

For the operator. A server takes over the VMs that the release before left running, and restores the snapshots it left. The apps'
and databases' VMs among them are replaced by new ones, so that all are launched the same way, within three days of this release's
first start on the host. The time of that first start is kept in the control store: no restart, and no going
back and forth between releases, moves it.

| When | What happens to a VM that an earlier release started |
|---|---|
| In the first hour | Nothing, so that deferrals can be set |
| It is idle | It writes its files out and stops; the next request boots a new one. If its agent doesn't confirm that, it runs on and is asked again. After 3 tries, or 15 minutes after the first, it is asked once more, for 10 s, and stops. The log says so |
| After three days | It is asked to write its files out, for up to 10 s, stopped and started again, busy or not, one VM at a time. An app or a database is away for some seconds |
| It is restored from a snapshot after that | It runs for one hour, then the same |
| Its project is deferred | Nothing, idle or not, until the deferral ends. A restart or deploy by the owner, the quota and the watchdog still end it |

If a VM stopped this way doesn't start again, the server logs an error and replaces no other for an hour.
If the server is stopped in the middle of a replacement, that VM sleeps until its next request. On a host that can't launch a new VM
at all, none is stopped for it, and the log says why.

A VM that this release started sleeps with a snapshot, as ever. If its agent doesn't confirm the flush, it is asked again within
the same bounds. Then it sleeps all the same, and its snapshot counts as unconfirmed: what the guest hadn't written out is only in
there, and is lost if the next start is a cold one.

## Commands

All take the admin token, from `--admin-token` or `JKBASE_ADMIN_TOKEN`, and a login. `--json` prints the server's answer.

```bash
jkbase earlier-vms                          # what is left: VMs (busy or idle, tries, when), snapshots, deferrals
jkbase earlier-vms move <vm>                # replace this one now; <vm> as the list names it
jkbase earlier-vms defer <project> --days 14   # 1 to 30 days from now; again to renew
jkbase earlier-vms undefer <project>
```

`move` is refused, with the reason, for a VM that isn't one of these, in the first hour, and while its project is deferred. A
deferral that can't be read holds its own project's VMs, and the log says so once: end it or set it anew.

Before the first start of this release, check the host's clock (`timedatectl`): the hour and the three days count from what it says
then.

After the first start of this release: defer, within the hour, whoever can't have a restart now, and check with `jkbase
earlier-vms`. A UDP service whose players are away for a while is idle too.

At each start and once a day the server logs `VMs and snapshots that earlier releases left`, with their numbers. With no VMs
and no snapshots left it is over.

## If new VMs don't come up: `--earlier-launch`

Start the server with `--earlier-launch` (or `JKBASE_EARLIER_LAUNCH=true`), and it starts apps' and databases' VMs as earlier releases
did. Nothing is replaced while it is on, and `move` is refused. Such a VM leaves no snapshot when it falls asleep: every wake is a
boot. Without the switch again, the VMs are replaced as above, one at a time; the three days aren't counted anew.

## Going back to an earlier release

An earlier release can't take over the apps' and databases' VMs that this one started, so they have to be gone before it starts.
It restores none of their snapshots either. Mail VMs it takes over as they are. **Kill no VM that is left:** what it
hasn't written to its disk would be lost.

1. Going forward again more than three days after this release's first start replaces VMs at once. So set or renew the
   deferrals now, for as long as you may be away: `jkbase earlier-vms defer <project> --days <n>`.
2. Wake the apps that `jkbase earlier-vms` lists with an unconfirmed flush, by a request, and the databases by one that uses them.
3. Stop the server with its sockets, or the next visitor starts it again:

   ```bash
   sudo rm -f /var/jkbase/.upgrading     # a real stop, not an upgrade
   since=$(date '+%F %T')
   sudo systemctl stop $(systemctl show --value -p TriggeredBy jkbase) jkbase
   cat /sys/fs/cgroup/jkbase-{app,db}/*/cgroup.procs 2>/dev/null
   sudo journalctl -u jkbase --since "$since" | grep -E "VM left running by the stop|never confirmed a flush"
   ```

4. Both must print nothing. A line of the log names its VM after `project=`. With `never confirmed a flush` and
   `leaves_nothing=false`, its snapshot has what may not be on its disk; with `true` it had none, and that is lost. If anything else
   is left, start this release again (`sudo systemctl start jkbase` and the sockets), wake the VMs that were named, and begin again
   at 2. Otherwise install the earlier release and start it, with the sockets.

All VMs boot cold then. Such a stop leaves no snapshot of a VM that an earlier release started: it writes its files out and stops. So
does a plain `systemctl restart jkbase` without the upgrade flag.
