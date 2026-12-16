//! The shared bun build half every runtime on-box test drives.

use super::*;

/// Shared build half: resolve the env, write a fixture, and drive it through
/// `run_project_build`. Networked workloads wire the isolated build network +
/// egress proxy so `bun install` must fetch through the proxy (fetch-then-seal).
/// Returns `None` (with an explanatory eprintln) when the env isn't provisioned.
pub(super) async fn bun_pipeline_build(
    project_id: &str,
    build_id: u64,
    workload: Workload,
) -> Option<BuildFixture> {
    let Ok(data) = std::env::var("JKB_DATA").map(PathBuf::from) else {
        eprintln!("skip: set JKB_DATA");
        return None;
    };
    let Ok(fc_release) = std::env::var("JKB_FC_RELEASE").map(PathBuf::from) else {
        eprintln!("skip: set JKB_FC_RELEASE");
        return None;
    };
    let toolchain_dir = data.join("toolchains");
    if !toolchain_dir.join("bun.ext4").exists() {
        eprintln!("skip: {}/bun.ext4 not baked", toolchain_dir.display());
        return None;
    }
    // Layered runtime needs the 6.12 LTS kernel (erofs/overlay/pivot_root).
    let kernel = fixture_kernel(&data);

    // Fixture: a single Bun server, no Dockerfile, no deps. `language="bun"`
    // is the authoritative detect hint (forwarded as `jkbase.lang=bun`).
    let src = data.join(format!("bun-fixture-src-{project_id}"));
    let _ = std::fs::remove_dir_all(&src);
    write(
        src.join("jkbase.toml"),
        r#"
[project]
name = "bunfix"
[servers.api]
source = "./server"
language = "bun"
port = 3000
[routes."/"]
service = "server"
name = "api"
"#,
    );
    // Per-workload fixture under `server/` (all are a single `[servers.api]`,
    // language=bun; they differ in what the build must do):
    match workload {
        // Offline rung: a plain no-dep Bun server, no build script.
        Workload::OfflineNoDep => {
            write(
                src.join("server/server.ts"),
                "const port = Number(process.env.PORT) || 3000;\nBun.serve({ port, fetch() { return new Response(\"ok\\n\"); } });\nconsole.log(\"listening on \" + port);\n",
            );
            write(
                src.join("server/package.json"),
                "{\n  \"name\": \"bunfix\",\n  \"module\": \"server.ts\",\n  \"packageManager\": \"bun@1.3.14\",\n  \"scripts\": { \"start\": \"bun run server.ts\" }\n}\n",
            );
        }
        // The managed-DB rung: a no-dep Bun server that talks to the co-located
        // RhypeDB over loopback (127.0.0.1:4200) at RUNTIME (the query is a `fetch`,
        // so no build network is needed). On each request it reads all `User` rows;
        // when none exist it seeds one ("alpha") and re-reads, echoing the round-trip
        // in the body. A 200 proves the DB booted in-VM, is reachable on loopback, and
        // create+read work. Until the DB has opened + bound (cold open) the `fetch`
        // throws and the handler returns 503 (caught) so the poll keeps retrying.
        // Seeding only-when-empty makes it idempotent against poll retries AND lets a
        // post-reboot request read "alpha" back WITHOUT re-seeding — proving persistence.
        // The cold-start rung: like `OfflineNoDep`, but the app sleeps 5 s before it binds its
        // port, so the agent's :80 is up long before the app is (the 2026-12-10 incident shape).
        Workload::LateListen => {
            write(
                src.join("server/server.ts"),
                "const port = Number(process.env.PORT) || 3000;\nconsole.log(\"sleeping before listen\");\nawait Bun.sleep(5000);\nBun.serve({ port, fetch() { return new Response(\"ok\\n\"); } });\nconsole.log(\"listening on \" + port);\n",
            );
            write(
                src.join("server/package.json"),
                "{\n  \"name\": \"bunfix\",\n  \"module\": \"server.ts\",\n  \"packageManager\": \"bun@1.3.14\",\n  \"scripts\": { \"start\": \"bun run server.ts\" }\n}\n",
            );
        }
        // The M3 submission rung: the guest's own SMTP client. Each command is sent once the
        // previous reply is complete (continuation lines skipped); a 4xx/5xx or the last reply
        // ends the session. `DATA`'s body is one "command" ending in `\r\n.`.
        Workload::SmtpClient => {
            write(
                src.join("server/server.ts"),
                r#"import net from "node:net";
const port = Number(process.env.PORT) || 3000;
function smtp(cmds) {
  return new Promise((resolve) => {
    const out = [];
    let buf = "", next = 0, done = false;
    const s = net.connect({ host: "172.16.0.1", port: 587 });
    const finish = (why) => {
      if (done) return;
      done = true;
      if (why) out.push(why);
      s.destroy();
      resolve(out);
    };
    s.setTimeout(15000, () => finish("timeout"));
    s.on("error", (e) => finish("error " + e.message));
    s.on("close", () => finish());
    s.on("data", (d) => {
      buf += d.toString("latin1");
      let i;
      while ((i = buf.indexOf("\r\n")) >= 0) {
        const line = buf.slice(0, i);
        buf = buf.slice(i + 2);
        if (line[3] === "-") continue;
        out.push(line);
        if (line[0] === "4" || line[0] === "5" || next >= cmds.length) {
          s.write("QUIT\r\n");
          finish();
          return;
        }
        s.write(cmds[next++] + "\r\n");
      }
    });
  });
}
Bun.serve({ port, async fetch(req) {
  if (new URL(req.url).pathname !== "/smtp") return new Response("ok\n");
  return Response.json(await smtp(await req.json()));
} });
console.log("listening on " + port);
"#,
            );
            write(
                src.join("server/package.json"),
                "{\n  \"name\": \"bunfix\",\n  \"module\": \"server.ts\",\n  \"packageManager\": \"bun@1.3.14\",\n  \"scripts\": { \"start\": \"bun run server.ts\" }\n}\n",
            );
        }
        Workload::OfflineDatabase => {
            write(
                src.join("server/server.ts"),
                r#"const port = Number(process.env.PORT) || 3000;
const DB = "http://127.0.0.1:4200/query";
async function q(query) {
  const r = await fetch(DB, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ query }) });
  if (!r.ok) throw new Error("db status " + r.status);
  return await r.json();
}
Bun.serve({ port, async fetch() {
  try {
    let res = await q("User");
    let objs = res.objects || [];
    if (objs.length === 0) {
      await q('User.create({ name: "alpha" })');
      res = await q("User");
      objs = res.objects || [];
    }
    const names = objs.map((o) => o.fields.name).sort();
    return new Response("users=" + names.join(",") + " count=" + objs.length + "\n");
  } catch (e) {
    return new Response("db-not-ready: " + e + "\n", { status: 503 });
  }
} });
console.log("listening on " + port);
"#,
            );
            write(
                src.join("server/package.json"),
                "{\n  \"name\": \"bunfix\",\n  \"module\": \"server.ts\",\n  \"packageManager\": \"bun@1.3.14\",\n  \"scripts\": { \"start\": \"bun run server.ts\" }\n}\n",
            );
        }
        // The P4 data-plane-authz rung: like OfflineDatabase, but the app FORWARDS the
        // incoming request's `Authorization` header to the DB `/query`. `GET /` reads all
        // `User`s (echoing `count=<n> status=<s>`); `GET /seed` creates one. So the test
        // presents / omits an end-user JWT per request and observes the rules engine:
        // authenticated ⇒ create/read allowed (count>0), anonymous ⇒ read filtered to 0 /
        // create refused (403; 500 before rhypedb 0.3.0). A failed fetch (DB cold-opening) ⇒
        // 503 so the poll retries.
        Workload::AuthDatabase => {
            write(
                src.join("server/server.ts"),
                r#"const port = Number(process.env.PORT) || 3000;
const DB = "http://127.0.0.1:4200/query";
async function q(query, auth) {
  const headers = { "content-type": "application/json" };
  if (auth) headers["authorization"] = auth;
  const r = await fetch(DB, { method: "POST", headers, body: JSON.stringify({ query }) });
  return { status: r.status, text: await r.text() };
}
Bun.serve({ port, async fetch(req) {
  const auth = req.headers.get("authorization") || "";
  const path = new URL(req.url).pathname;
  try {
    if (path === "/seed") {
      const c = await q('User.create({ name: "alpha" })', auth);
      return new Response("seed status=" + c.status + "\n");
    }
    if (path === "/q") {
      // Generic relay: the POST body is the query; reply "<status>\n<engine body>".
      const r = await q(await req.text(), auth);
      return new Response(r.status + "\n" + r.text);
    }
    const r = await q("User", auth);
    let n = 0;
    try { n = (JSON.parse(r.text).objects || []).length; } catch {}
    return new Response("count=" + n + " status=" + r.status + "\n");
  } catch (e) {
    return new Response("db-not-ready: " + e + "\n", { status: 503 });
  }
} });
console.log("listening on " + port);
"#,
            );
            write(
                src.join("server/package.json"),
                "{\n  \"name\": \"bunfix\",\n  \"module\": \"server.ts\",\n  \"packageManager\": \"bun@1.3.14\",\n  \"scripts\": { \"start\": \"bun run server.ts\" }\n}\n",
            );
        }
        // A WORKSPACE monorepo (root `workspaces` + a member) with a real transitive
        // dep tree (debug → ms) AND root devDeps (typescript) — the exact shape that
        // broke the production-prune staging (`Workspace not found`). The server
        // imports ms+debug at runtime so a 200 proves the tree installed through the
        // proxy and runs; the prune must drop typescript from the app layer.
        Workload::NetworkedMonorepo => {
            write(
                src.join("server/server.ts"),
                "import ms from \"ms\";\nimport createDebug from \"debug\";\nconst log = createDebug(\"app\");\nconst port = Number(process.env.PORT) || 3000;\nBun.serve({ port, fetch() { log(\"req\"); return new Response(\"ok \" + ms(60000) + \"\\n\"); } });\nconsole.log(\"listening on \" + port);\n",
            );
            write(
                src.join("server/package.json"),
                "{\n  \"name\": \"bunfix\",\n  \"module\": \"server.ts\",\n  \"packageManager\": \"bun@1.3.14\",\n  \"workspaces\": [\"packages/*\"],\n  \"dependencies\": { \"ms\": \"^2.1.3\", \"debug\": \"^4.3.4\" },\n  \"devDependencies\": { \"typescript\": \"^5.6.0\" },\n  \"scripts\": { \"start\": \"bun run server.ts\" }\n}\n",
            );
            // A trivial workspace member so the root manifest's `workspaces` glob
            // resolves — the production-prune staging must handle this in-place.
            write(
                src.join("server/packages/lib/package.json"),
                "{ \"name\": \"@bunfix/lib\", \"version\": \"1.0.0\" }\n",
            );
        }
        // A minimal Solid SPA: `solid()` in the vite config STATICALLY imports
        // `solid-refresh/babel` at plugin-load (every build, dev or prod), so even
        // this trivial `vite build` trips bun's resolver bug UNLESS real `node` runs
        // vite. `bun run build` honours vite's `#!/usr/bin/env node` shebang and
        // delegates to the toolchain node; the build then completes fully offline
        // (post-seal). Asserted by `assert_app_layer_has_dist`.
        Workload::NetworkedSolidVite => {
            write(
                src.join("server/package.json"),
                "{\n  \"name\": \"solidfix\",\n  \"private\": true,\n  \"type\": \"module\",\n  \"packageManager\": \"bun@1.3.14\",\n  \"dependencies\": { \"solid-js\": \"^1.9.4\" },\n  \"devDependencies\": { \"vite\": \"^6.0.11\", \"vite-plugin-solid\": \"^2.11.1\" },\n  \"scripts\": { \"build\": \"vite build\", \"start\": \"bun run server.ts\" }\n}\n",
            );
            write(
                src.join("server/vite.config.ts"),
                "import solid from \"vite-plugin-solid\";\nimport { defineConfig } from \"vite\";\nexport default defineConfig({ plugins: [solid()] });\n",
            );
            write(
                src.join("server/index.html"),
                "<!doctype html>\n<html><head><meta charset=\"utf-8\"><title>solidfix</title></head>\n<body><div id=\"root\"></div><script type=\"module\" src=\"/src/index.tsx\"></script></body></html>\n",
            );
            write(
                src.join("server/src/index.tsx"),
                "import { render } from \"solid-js/web\";\nfunction App() {\n  return <div>hello solid</div>;\n}\nconst root = document.getElementById(\"root\");\nif (root) render(() => <App />, root);\n",
            );
            write(
                src.join("server/server.ts"),
                "const port = Number(process.env.PORT) || 3000;\nBun.serve({ port, fetch() { return new Response(\"ok\\n\"); } });\nconsole.log(\"listening on \" + port);\n",
            );
        }
        // L4 UDP: an HTTP server (readiness) + a loopback UDP echo (the L4 tenant service).
        // The app binds 127.0.0.1:9999/udp in its OWN code (loopback only), so there is no
        // manifest bind to synchronize on — the agent's /proc/net/udp readiness poll is what
        // gates forwarding. Generic: no jkbase bytes, the app speaks only its own echo wire.
        Workload::UdpEcho => {
            write(
                src.join("server/server.ts"),
                r#"const port = Number(process.env.PORT) || 3000;
Bun.serve({ port, fetch() { return new Response("ok\n"); } });
Bun.udpSocket({
  port: 9999,
  hostname: "127.0.0.1",
  socket: { data(socket, buf, p, addr) { socket.send(buf, p, addr); } },
}).then(() => console.log("udp echo on 127.0.0.1:9999")).catch((e) => console.error("udp bind failed", e));
console.log("listening on " + port);
"#,
            );
            write(
                src.join("server/package.json"),
                "{\n  \"name\": \"bunfix\",\n  \"module\": \"server.ts\",\n  \"packageManager\": \"bun@1.3.14\",\n  \"scripts\": { \"start\": \"bun run server.ts\" }\n}\n",
            );
        }
        // #87 repro: a faithful minimal model of mediasoup's `WebRtcServer` topology — ONE
        // shared loopback socket for every peer, so flows are distinguished ONLY by their
        // remote tuple, and a two-class protocol that splits the way STUN and DTLS split:
        //   PROBE -> answer on the tuple it ARRIVED on   (RFC 5389 binding response)
        //   PIN   -> remember that tuple as SELECTED     (USE-CANDIDATE nomination)
        //   DATA  -> answer on the SELECTED tuple        (DTLS, which never re-reads arrival)
        // If anything decouples "selected tuple" from "the tuple the host still maps", DATA
        // blackholes while PROBE keeps working — issue #87's exact signature.
        Workload::UdpTuplePin => {
            write(
                src.join("server/server.ts"),
                r#"const port = Number(process.env.PORT) || 3000;
Bun.serve({ port, fetch() { return new Response("ok\n"); } });
const pinned = new Map();
Bun.udpSocket({
  port: 9999,
  hostname: "127.0.0.1",
  socket: {
    data(socket, buf, p, addr) {
      const [verb, id] = buf.toString().trim().split(" ");
      if (verb === "PROBE") {
        socket.send(`PROBED ${id}`, p, addr);
      } else if (verb === "PIN") {
        pinned.set(id, { p, addr });
        console.log(`pinned ${id} -> ${addr}:${p}`);
        socket.send(`PINNED ${id}`, p, addr);
      } else if (verb === "WHO") {
        // Report the remote tuple's port as the app sees it — the thing a pinning app latches
        // onto, and the thing that must not move when the agent re-creates its socket.
        socket.send(`WHO ${p}`, p, addr);
      } else if (verb === "DATA") {
        const t = pinned.get(id);
        if (t) { socket.send(`REPLY ${id}`, t.p, t.addr); }
        else { console.log(`DATA for unpinned ${id}`); }
      }
    },
  },
}).then(() => console.log("udp tuple-pin on 127.0.0.1:9999")).catch((e) => console.error("udp bind failed", e));
console.log("listening on " + port);
"#,
            );
            write(
                src.join("server/package.json"),
                "{\n  \"name\": \"tuplepin\",\n  \"module\": \"server.ts\",\n  \"packageManager\": \"bun@1.3.14\",\n  \"scripts\": { \"start\": \"bun run server.ts\" }\n}\n",
            );
        }
        // Long-lived connections: a `/ws` echo + a `/events` SSE tick stream + HTTP
        // readiness. `sendPings: false` so an idle-but-open WS emits NO byte traffic — the
        // e2e relies on that to prove an open socket alone does not keep the VM warm.
        Workload::WebSocket => {
            write(
                src.join("server/server.ts"),
                r#"const port = Number(process.env.PORT) || 3000;
Bun.serve({
  port,
  fetch(req, server) {
    const url = new URL(req.url);
    if (url.pathname === "/ws") {
      if (server.upgrade(req)) return undefined;
      return new Response("expected websocket", { status: 426 });
    }
    if (url.pathname === "/events") {
      const enc = new TextEncoder();
      let n = 0;
      const stream = new ReadableStream({
        start(controller) {
          const iv = setInterval(() => {
            try { controller.enqueue(enc.encode(`data: tick ${n++}\n\n`)); }
            catch { clearInterval(iv); }
          }, 200);
        },
      });
      return new Response(stream, {
        headers: { "Content-Type": "text/event-stream", "Cache-Control": "no-cache" },
      });
    }
    return new Response("ok\n");
  },
  websocket: { sendPings: false, message(ws, msg) { ws.send(msg); } },
});
console.log("listening on " + port);
"#,
            );
            write(
                src.join("server/package.json"),
                "{\n  \"name\": \"bunfix\",\n  \"module\": \"server.ts\",\n  \"packageManager\": \"bun@1.3.14\",\n  \"scripts\": { \"start\": \"bun run server.ts\" }\n}\n",
            );
        }
    }

    let mut tarbuf = Vec::new();
    {
        let enc = flate2::write::GzEncoder::new(&mut tarbuf, flate2::Compression::fast());
        let mut tb = tar::Builder::new(enc);
        tb.append_dir_all(".", &src).unwrap();
        tb.into_inner().unwrap().finish().unwrap();
    }

    let store = Store::open(&data.join("onbox-bun.redb")).unwrap();
    register_project(&store, project_id);
    store
        .save_build(&BuildRecord {
            project_id: project_id.into(),
            build_id,
            phase: BuildPhase::Building,
            targets: vec![],
            log_tail: String::new(),
            phase_timings_ms: Default::default(),
            deployed_version: None,
            error: None,
            source_commit: None,
            build_timeout_secs: None,
            notes: Vec::new(),
            created_at: now(),
            updated_at: now(),
        })
        .unwrap();

    // Networked builds need the isolated build bridge + the egress proxy: build
    // VMs can reach ONLY 172.31.0.1:3128 (JKBUILD firewall). The orchestrator
    // leases a TAP off `net` and wires the proxy + seal per target. Provision
    // first: sudo tools/setup-build-net.sh.
    let net = if workload.networked() {
        match tokio::net::TcpListener::bind("172.31.0.1:3128").await {
            Ok(listener) => {
                // The proxy serves only the pool's leased peers, as in production.
                let peers = crate::egress_peers::PeerRegistry::new();
                tokio::spawn(crate::egress::serve(
                    listener,
                    Arc::new(
                        crate::egress::EgressConfig::with_default_allowlist()
                            .with_peers(peers.clone()),
                    ),
                ));
                Some(Arc::new(BuildNet::new(
                    "jkbuild0".into(),
                    "172.31.0.1".into(),
                    3128,
                    None,
                    100_000,
                    8,
                    peers,
                )))
            }
            Err(e) => {
                eprintln!(
                    "skip: cannot bind egress proxy 172.31.0.1:3128 ({e}); run `sudo tools/setup-build-net.sh`"
                );
                return None;
            }
        }
    } else {
        None
    };

    let deps = Arc::new(BuildDeps {
        jailer_bin: fc_release.join("jailer-v1.15.1-x86_64"),
        firecracker_bin: fc_release.join("firecracker-v1.15.1-x86_64"),
        kernel_path: kernel.clone(),
        data_dir: data.clone(),
        deploy_dir: data.join("hosting"),
        toolchain_dir,
        store: store.clone(),
        chroot_base: data.join("bj-bun"),
        cgroup_mount: PathBuf::from("/sys/fs/cgroup"),
        parent_cgroup: "jkbase-build".into(),
        uid: 100_000,
        gid: 100_000,
        timeout: Duration::from_secs(120),
        vcpu_count: 2,
        mem_size_mib: 1024,
        cgroup_pids_max: 512,
        // Headroom above the 1 GiB guest so the bun build is not host-OOM-killed.
        cgroup_mem_max_bytes: 1536 * 1024 * 1024,
        cgroup_cpu_max: "200000 100000".into(),
        scratch_size_bytes: 256 * 1024 * 1024,
        output_size_bytes: 64 * 1024 * 1024,
        console_log_max_bytes: 1024 * 1024,
        max_concurrent: 1,
        mem_budget: Arc::new(crate::build_mem_budget::BuildMemBudget::unlimited()),
        disk_budget: Arc::new(crate::build_disk_budget::BuildDiskBudget::unlimited()),
        net: net.map_or(BuildNetwork::Offline, BuildNetwork::On),
        // Real `bun install` over the network needs more headroom than the
        // offline rung's compile; the seal fires on FETCH-COMPLETE before this.
        fetch_deadline: Duration::from_secs(if workload.networked() { 180 } else { 120 }),
        cache_locks: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        cache_size_bytes: 1024 * 1024 * 1024,
        agent_bin: None,
    });
    std::fs::create_dir_all(&deps.chroot_base).unwrap();

    // A test job: held for the call, as the control API's deploy lock would be.

    let (_lock_held, lock) = jkbase_control::api::DeployLockWitness::standalone();

    let staged = run_project_build(project_id.into(), build_id, tarbuf, BuildOptions::default(), deps.clone(), lock)
        .await
        .expect("bun server build should succeed");

    Some(BuildFixture {
        data,
        fc_release,
        kernel,
        store,
        staged,
    })
}
