# UDP services

A UDP service is a raw UDP port that leads to your app: game servers, voice servers (TeamSpeak, Mumble) or your
own binary protocol. An idle project sleeps, and the **first datagram wakes it** before being delivered.

```toml
[project]
name = "my-app"

[servers.voice]
source = "./voice"
port = 8080                  # every server needs its HTTP port

[l4.voice]
proto      = "udp"           # REQUIRED ("tcp" is not served yet)
guest_port = 9987            # REQUIRED: your app listens on 127.0.0.1:9987
```

```bash
jkbase deploy
jkbase l4 ls                 # shows the public port the platform gave you
# NAME             PROTO  PUBLIC   GUEST    PINNED
# voice            udp    24817    9987
```

Clients connect to the server's IP address (`dig +short my-app.jkbase.app`) on port `24817`, UDP.

## How it behaves

- **Listen on `127.0.0.1:<guest_port>` only.** The only way in is the platform's forward.
- **No subdomain routing.** UDP has no `Host` header, so the port is what selects your project. It stays the
  same across deploys and rollbacks.
- **Fixed port:** a platform operator can pin one (so existing client bookmarks keep working) with
  `jkbase l4 pin <name> <port>`, an admin-only command.
- **Sleep and wake:** an active client flow keeps the project awake. After `idle_timeout` seconds of silence
  (default 60) the flow ends, and the project can sleep.
- **Replies are rate limited** (see below). Datagrams over a limit are dropped, not queued.
- **Traffic counts** against your project's monthly bandwidth, in and out. A project over it is stopped, UDP
  included.

```toml
[l4.voice]
proto        = "udp"
guest_port   = 9987
idle_timeout = 60            # seconds, kept between 15 and 600
# amp_k      = 0             # 0 = off (default); 1 to 3 limits replies to that many times the client's bytes
```

`amp_k` is an extra guard against your port being used to amplify traffic at a forged address. It is off by
default.

## Limits

| | |
|---|---|
| UDP ports per project | 5 |
| Public port range | 20000 to 30000 |
| Replies to one client address | 1 MiB/s, bursts of 64 KiB |
| Replies per project | 16 MiB/s |

The operator can raise the reply limits for a project. The platform also has shared limits to protect the host.

## Self-hosting

Your cloud or edge firewall must allow inbound **UDP 20000 to 30000**; jkbase opens its own host firewall, not
your provider's. See [Self-hosting](../self-hosting.md).

## What isn't there

- No raw TCP.
- No DNS name per port, and no TLS or DTLS done for you: your app handles its own encryption.
