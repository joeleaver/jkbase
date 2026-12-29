# Switching the static edge on, and off again

How the proxy starts answering static files itself (`static-edge-cdn-design.md`, Part A), project by
project. Every step on production needs Joe's yes. Project names are kept out of this file.

## The switch

`/static-edge` on the control API, for the operator only (`X-Admin-Token`, besides the usual login). It
takes hold at the next request, needs no restart, and is stored, so a restart keeps it.

```bash
curl -s https://api.jkbase.app/static-edge -H "Authorization: Bearer $TOKEN" -H "X-Admin-Token: $ADMIN"
```

`PUT` changes only what its JSON body names, all of it or nothing, and answers with the whole state:

| Body | Effect |
|---|---|
| `{"projects": {"shop": "edge"}}` | the proxy answers this project's static files |
| `{"projects": {"shop": "vm"}}` | its VM does, whatever everyone else gets |
| `{"projects": {"shop": "default"}}` | it goes with everyone again |
| `{"everyone": "edge"}` | the proxy answers for every project not named |
| `{"everyone": "default"}` | as the server's flags say (production: the VM, with comparisons) |
| `{"stopped": true}` | **off for all, at once**, comparisons too. The rest is kept for `{"stopped": false}` |

`available: false` in the answer means this server has no edge: `--static-edge off`, or it couldn't start
(the log says why).

## Going back

1. One project misbehaves: set it to `vm`. Anything wider, or unsure: `{"stopped": true}`. The next request
   takes the path it takes today, waking the VM if it sleeps. Downloads the proxy is already sending go on.
2. The API can't be reached: start the server with `--static-edge off` (`JKBASE_STATIC_EDGE=off`). That is a
   restart, which ends running builds.
3. Browsers need nothing. The proxy's `ETag`s are its own, so a file kept from the proxy is fetched again
   from the VM once. A redirect to a folder is cached for an hour either way, and is the same.

There is no data to undo: the edge writes nothing but the switch. That is kept in the table `mail_global`,
which older servers have too, so they start on this store and go on copying it off the host. They ignore the
switch; after the next upgrade it holds again, except for projects deleted in between.

## A sleeping site at the edge's limits is woken, not refused

The first plan was to answer 503 there, so that a flood at the edge can't become a flood of wakes. Waking won:

- The limit on open answers is partly shared: 512 per project, 8192 in all. With 503, sixteen projects full of
  slow downloads would take every other tenant's sleeping site down.
- It gives an attacker nothing new. Anyone can wake any site today, and still can with a request the edge leaves
  to the VM, such as a `POST`. Each project's VM boots once at a time, waits 5 s after a failed boot, and isn't
  woken over its bandwidth cap (402). There is no limit on wakes across the host, today or after this.
- One flooded project stays within its own share, so the others' sites are still served asleep.

## Steps

Each step waits for the one before to have run cleanly for the time given, busy hours included.

| Step | What | For |
|---|---|---|
| 0 | Release with the flags as they are (`compare`, nobody served). Switch untouched | a day |
| 1 | One or two of Joe's static-only projects with little traffic | a day |
| 2 | The rest of Joe's static-only projects, the console and landing page last | two days |
| 3 | Joe's projects with an app beside the files | three days |
| 4 | `everyone: edge` | |

Right after each switch, fetch a page, a script, a missing file and part of a large file, and see that
`served` goes up. For a project that sleeps, also see that a fetch starts no VM; if it has an app, that a
page does.

## What to watch

The log line `static edge counters (tick)`, each minute when there is something to count:

- `served`: answers sent by the proxy.
- `limited`: left to the VM at a limit, or because the lookup took over a second (five if the VM sleeps).
  A few are normal on hard disks. A steady stream means the edge is too small or the disks too slow.
- `too_slow`: visitors cut off for taking less than 64 KiB a minute. Should be rare.
- `mismatched`: only for requests still compared. **Any one that isn't explained stops the rollout.**
- `declined_no_tree`, `declined_tables`: a deployment the proxy can't read. Should be 0.

Besides: the server's memory (its chunks are capped at 128 MiB, the tables at 64 MiB), the disks' wait,
errors from the uptime checks, and each switched project's bandwidth, which should go on as before: what
the proxy sends counts like what the VM sent.

Stop, and go back, when a served page is wrong, stale after a deploy, or an error; when the server's memory
grows without levelling off; or when a project's bandwidth is off by more than its traffic explains.

## What changes for visitors and tenants

- A static page of a sleeping project comes at once, without a wake. If the project has an app, the page
  wakes it in the background.
- `ETag` and `Last-Modified` differ from the VM's: the first visit after a switch downloads files again.
- A visitor who takes less than 64 KiB a minute, a paused download for instance, is cut off. The browser
  can resume it.
- Nothing is compressed, as today: the VM doesn't compress either. Compression comes later.
- A deploy with a site or route prefix over 256 characters is refused.
