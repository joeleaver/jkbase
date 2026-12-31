# Functions

A function is a small WebAssembly program that runs on request or on a schedule. **Functions are
experimental**: they work, but expect rough edges and changes. You write one in **Rust or
JavaScript/TypeScript**, and the platform builds it to a `wasi:http` component (no local toolchain).

```toml
[project]
name = "my-app"

[hosting]
public = "./public"            # a folder with only what anyone may see

[functions.hello]
source = "./functions/hello"

[routes]
"/hello/*" = { service = "function", name = "hello" }
```

`functions/hello/package.json`:

```json
{ "name": "hello", "type": "module", "module": "index.js" }
```

`functions/hello/index.js`:

```js
addEventListener('fetch', (event) => {
  event.respondWith(new Response('hello\n', { headers: { 'content-type': 'text/plain' } }));
});
```

Paths no route or function answers get `404`. To serve files beside your functions, name their folder with
`[hosting] public` ([static sites](static-sites.md)).

`jkbase deploy`, then open `https://my-app.jkbase.app/hello/`. A function is also reachable at
`/functions/hello` without a route.

## Writing one

- **JavaScript/TypeScript:** a Service-Worker-style `addEventListener('fetch', …)` handler. The entry is
  `module` or `main` in `package.json`, else `index.ts`, `index.mjs` or `index.js`. Dependencies are installed
  with npm, without install scripts. Start from [`templates/function-js`](../../templates/function-js).
- **Rust:** a `cdylib` crate that exports a handler with the `wasi` crate's `proxy::export!`. Start from
  [`templates/function-rust`](../../templates/function-rust).

`language` is optional (`Cargo.toml` means Rust, `package.json` JavaScript) and takes `rust`, `javascript` or
`typescript`; other languages don't build. Leave `runtime` unset. `exclude` trims what the build sees, as for
[servers](servers.md).

A function can handle HTTP, compute, read your project's **[secrets](secrets.md)** (`process.env` in JS,
`std::env` in Rust), make **outbound HTTP** calls and, from Rust, use your project's object store. Each call
runs fresh: nothing is kept in memory between calls. Functions take requests and give responses only; a
WebSocket or other upgrade gets `426 Upgrade Required`.

## Running on a schedule

```toml
[functions.report]
source   = "./functions/report"
schedule = "0 6 * * mon-fri"   # 06:00 UTC, Monday to Friday
```

- Five fields: minute, hour, day of month, month, day of week. Times are **UTC**.
- **Write days of the week as names** (`mon`, `fri`). As numbers, `1` is Sunday and `7` Saturday, and `0` is
  not accepted.
- **Check your expression:** an invalid one never runs, and the deploy doesn't complain.
- A run arrives as `POST /functions/<name>` with the header `x-jkbase-trigger: schedule`. It wakes a sleeping
  project.
- The function's address is public, so check that header if only the schedule may run it. Nobody outside can send
  it: jkbase removes every `x-jkbase-*` header from requests that come in from the internet.
- Runs may start up to about 30 seconds late. After an outage, missed runs from the last hour become one run.

## Outbound calls

`egress` says where a function may connect:

| `egress =` | Behaviour |
|---|---|
| *(omitted)* | Public internet allowed, and logged |
| `["api.stripe.com", "api.twilio.com"]` | Only these exact host names |
| `false` | No public internet |

`[hosting] function_egress` sets the same three shapes as a ceiling for the whole project: a function may
narrow it, never widen it. An empty list (`[]`) is refused; use `false`.

Private, internal and platform addresses are always refused, as is IPv6, whatever `egress` says. The platform
doesn't follow redirects for you.

## Object store (Rust only)

A Rust function can `get`, `put`, `delete` and `list-objects` keys in your project's `functions` bucket by
importing `jkbase:objectstore/store`; the interface is
[`objectstore.wit`](../../crates/jkbase-agent/wit/objectstore.wit). The platform holds the credential, so your
code never sees one, and it works even with `egress = false`. JavaScript functions don't have this import. For
other buckets, keep an [S3 access key](object-storage.md) as a secret and call the storage host, within your
`egress`.

## Limits

| | |
|---|---|
| Time per call | 30 seconds |
| Memory per call | 128 MiB |
| Request and response body | 10 MiB each |
| Calls at once, per project | 32; more wait |
| Outbound connections at once | 16 |
| Outbound rate | 20 a second, bursts of 60 |
| Outbound bytes per call | 64 MiB |
| Outbound timeouts | 5 s to connect, 10 s to the first byte, 10 s between bytes |

## What isn't there

- No languages other than Rust and JavaScript/TypeScript.
- No WebSockets, no state between calls, no queue or retry for scheduled runs.
- No object store from JavaScript.
