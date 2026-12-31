# Functions (WASI components)

Write a function in **Rust or JavaScript/TypeScript**; the platform builds it server-side (no local
toolchain) to a single **`wasi:http` component** and runs it in the project's microVM — on request
or on a cron schedule. One component ABI (`wasi:http/incoming-handler`) across every language,
executed via [wasmtime](https://wasmtime.dev/).

```toml
[functions.hello]
source   = "./functions/hello"   # source dir; built to a wasi:http component server-side
language = "rust"                # rust | javascript (auto-detected from the source if omitted)
# schedule = "*/5 * * * *"       # optional: also (or instead) run it on a 5-field cron
# egress   = ["api.stripe.com"]  # optional: enforce an outbound allowlist (see below)

# Reach it at /functions/hello, or route it explicitly:
[routes]
"/hello/*" = { service = "function", name = "hello" }
```

A Rust function exports a handler via the `wasi` crate's `proxy::export!`; a JS function is a
Service-Worker-style `addEventListener('fetch', …)` handler (ComponentizeJS / StarlingMonkey). See
`templates/function-rust` and `templates/function-js`. (Only **Rust** and **JavaScript/TypeScript**
build today.)

**What functions can do:** handle HTTP, compute, run on a schedule, read their project's
**secrets** (Rust via `std::env`, JS via `process.env`), make **outbound HTTP** with `fetch`, and
read/write their project's **own object store**. Each invocation is sandboxed and bounded (epoch +
30s wall-clock + 128 MiB memory; 10 MiB request/response bodies) and runs fresh — no state persists
between calls. A scheduled invocation arrives as a plain `POST /functions/<name>` with header
`x-jkbase-trigger: schedule`. Function routes are request/response only (a WebSocket/upgrade request
gets `426 Upgrade Required`).

## Outbound network & object store

Both are **host-mediated and default-deny SSRF-guarded** — the guest owns no kernel sockets; every
outbound request goes through one vetted door that pins DNS and IPs and refuses the platform's own
addresses, all private/metadata ranges, and IPv6, and never follows redirects.

**Public egress** is policed **per function** by `egress` in `jkbase.toml`:

| `egress =` | Behaviour |
|---|---|
| *(omitted)* | **Default** — public egress allowed and observed/metered. |
| `["api.stripe.com", "api.twilio.com"]` | **Allowlist** — only these exact hosts. |
| `false` | **Sandbox** — deny all public egress. |

Set a project-wide **ceiling** with `[hosting] function_egress = …` (same three shapes); a function
may narrow it but never widen past it. (`egress = []` / `function_egress = []` are rejected — use
`false` to sandbox.)

**Object store**: a typed capability (`jkbase:objectstore/store`) gives `get` / `put` / `delete` /
`list` over keys in your project's own `functions` bucket. The credential is minted per deploy and
injected host-side — it never appears in `process.env`, and it keeps working even under
`egress = false`. (Need other buckets? Hold your own [S3 access key](object-storage.md)
as a secret and `fetch` the storage host, subject to your egress policy.)

> The legacy WASI **preview1** path (`_start` + stdin/stdout JSON) still runs unchanged beside the
> component runtime, so older functions keep working; `runtime = "wasip1"` is a supported build path
> for Rust (compute + secrets only — no outbound, no object store).
