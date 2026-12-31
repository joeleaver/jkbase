# Raw UDP services

Not everything is HTTP. jkbase can expose a **raw UDP port** straight to your app — game servers,
voice servers (TeamSpeak, Mumble), or any custom binary protocol — with the same **scale-to-zero**
story as everything else: an idle service hibernates to nothing, and the **first incoming datagram
wakes it** (~125ms) before being delivered.

Declare an `[l4.<name>]` table. You choose the protocol and the **loopback** port your service binds
inside the VM; the platform allocates the public port:

```toml
[l4.voice]
proto      = "udp"       # REQUIRED ("tcp" is not served yet — UDP only)
guest_port = 9987        # REQUIRED: your service binds 127.0.0.1:9987 (loopback ONLY)
# idle_timeout = 60      # seconds of silence before scale-to-zero (clamped 15–600)
# amp_k = 0             # anti-reflection clamp: 0=off (default); 1..=3 opts in (reply ≤ k× the client's bytes)
```

Deploy, then discover the **platform-assigned public port** (there's no way to know it beforehand):

```bash
jkbase deploy
jkbase l4 ls
# NAME    PROTO  PUBLIC   GUEST    PINNED
# voice   udp    24817    9987
# → clients connect to  <your-host-ip>:24817  (UDP)
```

Things to know:

- **No subdomain routing.** UDP has no `Host`/SNI — clients connect to the **raw host IP + the
  allocated port**, not `*.jkbase.app`. The public port is **sticky** across redeploys and rollbacks.
- Your service **must bind `127.0.0.1:<guest_port>` only** (never `0.0.0.0`/`eth0`) — the only path
  in is the platform's authenticated forward.
- Up to **5** L4 ports per project.
- The public port is auto-allocated from **20000–30000**. A platform operator can pin a fixed port
  (e.g. `9987` so existing client bookmarks keep working) with `jkbase l4 pin <name> <port>` — an
  admin-only command.
- Self-hosting: your cloud/edge firewall must allow inbound **UDP 20000–30000** (jkbase opens its
  own host firewall, but not your provider's). See [Self-hosting](../self-hosting.md#remote-production-server).
