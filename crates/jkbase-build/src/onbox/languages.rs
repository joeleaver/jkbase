//! Language buildpacks (node, rust, python, go, trunk) built and served, plus the
//! Rust image's native-build contract (openssl via pkg-config, aws-lc via CMake).

use super::*;

/// Build a tiny Express (Node) app through the pipeline: `npm install express`
/// MUST fetch through the proxy, then the node runtime layer serves it.
async fn node_express_build(build_id: u64) -> Option<BuildFixture> {
    let data = std::env::var("JKB_DATA").ok()?;
    let src = PathBuf::from(data).join("node-fixture-src");
    let _ = std::fs::remove_dir_all(&src);
    write_lang_manifest(&src, "nodefix", "node");
    write(
        src.join("server/package.json"),
        "{\n  \"name\": \"nodefix\",\n  \"private\": true,\n  \"dependencies\": { \"express\": \"^4.21.0\" },\n  \"scripts\": { \"start\": \"node server.js\" }\n}\n",
    );
    write(
        src.join("server/server.js"),
        "const express = require(\"express\");\nconst app = express();\nconst port = Number(process.env.PORT) || 3000;\napp.get(\"/\", (_req, res) => res.send(\"ok\\n\"));\napp.listen(port, () => console.log(\"listening on \" + port));\n",
    );
    networked_lang_build(
        "nodefix",
        "onbox-node.redb",
        "node.ext4",
        &src,
        BuildTuning {
            vcpu: 2,
            guest_mem_mib: 1024,
            cgroup_mem_mib: 1536,
            cgroup_cpu_max: "200000 100000",
            scratch_mib: 512,
            output_mib: 64,
            timeout_secs: 180,
            fetch_deadline_secs: 180,
        },
        build_id,
    )
    .await
}

/// Build a tiny tiny_http (Rust) app through the pipeline: `cargo fetch` MUST
/// pull tiny_http + deps through the proxy, the offline release build links
/// glibc(base)+libgcc_s(rust runtime), and the layered runtime serves it.
async fn rust_tiny_http_build(build_id: u64) -> Option<BuildFixture> {
    let data = std::env::var("JKB_DATA").ok()?;
    let src = PathBuf::from(data).join("rust-fixture-src");
    let _ = std::fs::remove_dir_all(&src);
    write_lang_manifest(&src, "rustfix", "rust");
    write(
        src.join("server/Cargo.toml"),
        "[package]\nname = \"rustfix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ntiny_http = \"0.12\"\n",
    );
    write(
        src.join("server/src/main.rs"),
        "fn main() {\n    let port: u16 = std::env::var(\"PORT\").ok().and_then(|p| p.parse().ok()).unwrap_or(3000);\n    let server = tiny_http::Server::http((\"0.0.0.0\", port)).unwrap();\n    println!(\"listening on {port}\");\n    for req in server.incoming_requests() {\n        let _ = req.respond(tiny_http::Response::from_string(\"ok\\n\"));\n    }\n}\n",
    );
    networked_lang_build(
        "rustfix",
        "onbox-rust.redb",
        "rust.ext4",
        &src,
        BuildTuning {
            vcpu: 4,
            guest_mem_mib: 2048,
            cgroup_mem_mib: 2560,
            cgroup_cpu_max: "400000 100000",
            // cargo release build of tiny_http + deps writes a big target/ dir.
            scratch_mib: 2048,
            output_mib: 128,
            timeout_secs: 600,
            fetch_deadline_secs: 240,
        },
        build_id,
    )
    .await
}

/// Node acceptance: build → layered collection → metadata image → real agent
/// runtime (node runtime layer over base) → HTTP 200. Same env as the bun
/// pipeline test PLUS the `node.ext4` toolchain + the `node` runtime layer in
/// the baselayers store, and the provisioned build bridge (express is fetched).
///
///   cargo test -p jkbase-server --no-run
///   sudo tools/setup-build-net.sh   # once: jkbuild0 + firewall
///   sudo env JKB_DATA=… JKB_FC_RELEASE=… JKB_BASELAYERS=… JKB_AGENT=… \
///       <test-bin> --ignored --nocapture node_pipeline_to_http_200
#[tokio::test]
#[ignore = "node pipeline: needs KVM + root + node.ext4 + node runtime layer + agent + build bridge"]
async fn node_pipeline_to_http_200() {
    let Some(fx) = node_express_build(1).await else {
        return;
    };
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let body = boot_layered_and_curl(
        &fx,
        &store_dir,
        &agent_bin,
        "nodep",
        "172.27.0.1",
        "172.27.0.2",
        "AA:FC:00:00:27:02",
    )
    .await
    .expect("agent should serve HTTP 200 from the layered express/node server");
    assert_eq!(body, "ok");
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: node(express) build -> layered collection -> node runtime layer -> HTTP 200 ({body:?})"
    );
}

/// Rust acceptance: build → layered collection → metadata image → real agent
/// runtime (rust runtime layer = libgcc_s, over base = glibc) → HTTP 200. Proves
/// `cargo fetch` through the proxy, the glibc-dynamic binary, and that
/// app:rust-runtime:base composes + serves.
///
///   cargo test -p jkbase-server --no-run
///   sudo tools/setup-build-net.sh   # once
///   sudo env JKB_DATA=… JKB_FC_RELEASE=… JKB_BASELAYERS=… JKB_AGENT=… \
///       <test-bin> --ignored --nocapture rust_pipeline_to_http_200
#[tokio::test]
#[ignore = "rust pipeline: needs KVM + root + rust.ext4 + rust runtime layer + agent + build bridge"]
async fn rust_pipeline_to_http_200() {
    let Some(fx) = rust_tiny_http_build(1).await else {
        return;
    };
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let body = boot_layered_and_curl(
        &fx,
        &store_dir,
        &agent_bin,
        "rustp",
        "172.26.0.1",
        "172.26.0.2",
        "AA:FC:00:00:26:02",
    )
    .await
    .expect("agent should serve HTTP 200 from the layered tiny_http/rust server");
    assert_eq!(body, "ok");
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: rust(tiny_http) build -> layered collection -> rust runtime layer -> HTTP 200 ({body:?})"
    );
}

/// Build a tiny Python app through the pipeline: `pip install` MUST fetch the dep
/// through the proxy into `.jkbase-deps`, then the python runtime layer imports it
/// (PYTHONPATH=/app/.jkbase-deps) and serves. The server imports `six` (a vendored
/// dep) AND serves "ok"; if pip didn't vendor it or PYTHONPATH is wrong, the import
/// fails and there is no 200 — so a clean body proves the full fetch→vendor→import
/// path.
async fn python_build(build_id: u64) -> Option<BuildFixture> {
    let data = std::env::var("JKB_DATA").ok()?;
    let src = PathBuf::from(data).join("python-fixture-src");
    let _ = std::fs::remove_dir_all(&src);
    write_lang_manifest(&src, "pyfix", "python");
    write(src.join("server/requirements.txt"), "six==1.16.0\n");
    write(
        src.join("server/server.py"),
        "import os, six  # six is a vendored dep — import proves PYTHONPATH + pip\nfrom http.server import BaseHTTPRequestHandler, HTTPServer\nport = int(os.environ.get(\"PORT\", \"3000\"))\nassert six.PY3\nclass H(BaseHTTPRequestHandler):\n    def do_GET(self):\n        self.send_response(200); self.end_headers(); self.wfile.write(b\"ok\\n\")\n    def log_message(self, *a):\n        pass\nprint(\"listening on\", port)\nHTTPServer((\"0.0.0.0\", port), H).serve_forever()\n",
    );
    networked_lang_build(
        "pyfix",
        "onbox-python.redb",
        "python.ext4",
        &src,
        BuildTuning {
            vcpu: 2,
            guest_mem_mib: 1024,
            cgroup_mem_mib: 1536,
            cgroup_cpu_max: "200000 100000",
            scratch_mib: 768,
            output_mib: 128,
            timeout_secs: 240,
            fetch_deadline_secs: 180,
        },
        build_id,
    )
    .await
}

/// Build a tiny Go app through the pipeline: `go mod download` MUST pull a module
/// through the proxy (proxy.golang.org / sum.golang.org allowlisted), the offline
/// `CGO_ENABLED=0` build links a static binary, and the near-empty go runtime layer
/// over base serves it. The app uses `github.com/google/uuid` (a fetched dep) +
/// net/http, so a 200 proves the module fetch + static build + runtime compose.
async fn go_build(build_id: u64) -> Option<BuildFixture> {
    let data = std::env::var("JKB_DATA").ok()?;
    let src = PathBuf::from(data).join("go-fixture-src");
    let _ = std::fs::remove_dir_all(&src);
    write_lang_manifest(&src, "gofix", "go");
    write(
        src.join("server/go.mod"),
        "module gofix\n\ngo 1.22\n\nrequire github.com/google/uuid v1.6.0\n",
    );
    write(
        src.join("server/main.go"),
        "package main\n\nimport (\n\t\"fmt\"\n\t\"net/http\"\n\t\"os\"\n\n\t\"github.com/google/uuid\"\n)\n\nfunc main() {\n\t_ = uuid.New() // exercise the fetched dep\n\tport := os.Getenv(\"PORT\")\n\tif port == \"\" {\n\t\tport = \"3000\"\n\t}\n\thttp.HandleFunc(\"/\", func(w http.ResponseWriter, r *http.Request) {\n\t\tfmt.Fprintln(w, \"ok\")\n\t})\n\tfmt.Println(\"listening on\", port)\n\thttp.ListenAndServe(\"0.0.0.0:\"+port, nil)\n}\n",
    );
    networked_lang_build(
        "gofix",
        "onbox-go.redb",
        "go.ext4",
        &src,
        BuildTuning {
            vcpu: 4,
            guest_mem_mib: 2048,
            cgroup_mem_mib: 2560,
            cgroup_cpu_max: "400000 100000",
            scratch_mib: 1536,
            output_mib: 128,
            timeout_secs: 600,
            fetch_deadline_secs: 240,
        },
        build_id,
    )
    .await
}

/// Python acceptance: build → layered collection → metadata image → real agent
/// runtime (python runtime layer = CPython, over base = glibc) → HTTP 200. Needs
/// `python.ext4` + the `python` runtime layer in the baselayers store.
///
///   cargo test -p jkbase-server --no-run
///   sudo tools/setup-build-net.sh   # once
///   sudo env JKB_DATA=… JKB_FC_RELEASE=… JKB_BASELAYERS=… JKB_AGENT=… \
///       <test-bin> --ignored --nocapture python_pipeline_to_http_200
#[tokio::test]
#[ignore = "python pipeline: needs KVM + root + python.ext4 + python runtime layer + agent + build bridge"]
async fn python_pipeline_to_http_200() {
    let Some(fx) = python_build(1).await else {
        return;
    };
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let body = boot_layered_and_curl(
        &fx,
        &store_dir,
        &agent_bin,
        "pyp",
        "172.25.0.1",
        "172.25.0.2",
        "AA:FC:00:00:25:02",
    )
    .await
    .expect("agent should serve HTTP 200 from the layered python server");
    assert_eq!(body, "ok");
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: python(pip+six) build -> layered collection -> python runtime layer -> HTTP 200 ({body:?})"
    );
}

/// Go acceptance: build → layered collection → metadata image → real agent runtime
/// (near-empty go runtime layer over base) → HTTP 200. Proves `go mod download`
/// through the proxy, the CGO_ENABLED=0 static binary, and that app:go-runtime:base
/// composes + serves. Needs `go.ext4` + the `go` runtime layer in the baselayers
/// store.
///
///   cargo test -p jkbase-server --no-run
///   sudo tools/setup-build-net.sh   # once
///   sudo env JKB_DATA=… JKB_FC_RELEASE=… JKB_BASELAYERS=… JKB_AGENT=… \
///       <test-bin> --ignored --nocapture go_pipeline_to_http_200
#[tokio::test]
#[ignore = "go pipeline: needs KVM + root + go.ext4 + go runtime layer + agent + build bridge"]
async fn go_pipeline_to_http_200() {
    let Some(fx) = go_build(1).await else { return };
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let body = boot_layered_and_curl(
        &fx,
        &store_dir,
        &agent_bin,
        "gop",
        "172.24.0.1",
        "172.24.0.2",
        "AA:FC:00:00:24:02",
    )
    .await
    .expect("agent should serve HTTP 200 from the layered go server");
    assert_eq!(body, "ok");
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: go(static+uuid) build -> layered collection -> go runtime layer -> HTTP 200 ({body:?})"
    );
}

/// Build a Rust app that ships a DATA ASSET + an ENTRYPOINT script (the
/// real-world shape the buildpack must support — e.g. an app baking ML models /
/// seed data and seeding a volume on first boot). The binary reads
/// `/app/data/greeting.txt` (only present if the buildpack ships assets) + the
/// `SEED_MARKER` env (only set if the entrypoint ran), so a correct body proves
/// BOTH the asset shipped AND `command = ["/bin/sh", "/app/entrypoint.sh"]` ran
/// and exec'd the binary.
async fn rust_assets_build(build_id: u64) -> Option<BuildFixture> {
    let data = std::env::var("JKB_DATA").ok()?;
    let src = PathBuf::from(data).join("rust-assets-src");
    let _ = std::fs::remove_dir_all(&src);
    write(
        src.join("jkbase.toml"),
        "[project]\nname = \"rustassets\"\n\n[servers.api]\nsource = \"./server\"\nlanguage = \"rust\"\nport = 3000\ncommand = [\"/bin/sh\", \"/app/entrypoint.sh\"]\n\n[routes.\"/\"]\nservice = \"server\"\nname = \"api\"\n",
    );
    write(
        src.join("server/Cargo.toml"),
        "[package]\nname = \"assetfix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ntiny_http = \"0.12\"\n",
    );
    write(
        src.join("server/src/main.rs"),
        "fn main() {\n    let port: u16 = std::env::var(\"PORT\").ok().and_then(|p| p.parse().ok()).unwrap_or(3000);\n    let greeting = std::fs::read_to_string(\"/app/data/greeting.txt\").unwrap_or_else(|_| \"MISSING\".into());\n    let marker = std::env::var(\"SEED_MARKER\").unwrap_or_else(|_| \"NOENV\".into());\n    let body = format!(\"{}-{}\\n\", greeting.trim(), marker);\n    let server = tiny_http::Server::http((\"0.0.0.0\", port)).unwrap();\n    println!(\"listening on {port}\");\n    for req in server.incoming_requests() {\n        let _ = req.respond(tiny_http::Response::from_string(body.clone()));\n    }\n}\n",
    );
    // The baked asset the binary reads at runtime (only present if shipped).
    write(src.join("server/data/greeting.txt"), "asset-ok\n");
    // The entrypoint: seed env (a stand-in for the real seed-volume/export work),
    // then exec the binary. Ships as a normal file; run via `sh` (no +x needed).
    write(
        src.join("server/entrypoint.sh"),
        "#!/bin/sh\nexport SEED_MARKER=seeded\nexec /app/assetfix\n",
    );
    networked_lang_build(
        "rustassets",
        "onbox-rustassets.redb",
        "rust.ext4",
        &src,
        BuildTuning {
            vcpu: 4,
            guest_mem_mib: 2048,
            cgroup_mem_mib: 2560,
            cgroup_cpu_max: "400000 100000",
            scratch_mib: 2048,
            output_mib: 128,
            timeout_secs: 600,
            fetch_deadline_secs: 240,
        },
        build_id,
    )
    .await
}

/// Rust assets + entrypoint acceptance: build → ship the data asset + entrypoint
/// into the app layer → runtime → the entrypoint runs, sets env, exec's the
/// binary, which reads the baked asset → HTTP 200 "asset-ok-seeded". Proves the
/// fix for the binary-only app layer (assets now ship) AND that a `command=`
/// entrypoint can seed env + exec.
///
///   sudo env JKB_DATA=… JKB_FC_RELEASE=… JKB_BASELAYERS=… JKB_AGENT=… \
///       <test-bin> --ignored --nocapture rust_assets_pipeline_to_http_200
#[tokio::test]
#[ignore = "rust assets pipeline: needs KVM + root + rust.ext4 + rust runtime layer + agent + build bridge"]
async fn rust_assets_pipeline_to_http_200() {
    let Some(fx) = rust_assets_build(1).await else {
        return;
    };
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let body = boot_layered_and_curl(
        &fx, &store_dir, &agent_bin, "rusta", "172.25.0.1", "172.25.0.2", "AA:FC:00:00:25:02",
    )
    .await
    .expect("agent should serve HTTP 200 from the rust server reading a baked asset via its entrypoint");
    assert_eq!(
        body, "asset-ok-seeded",
        "asset must ship (asset-ok) AND entrypoint must run (seeded)"
    );
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: rust assets+entrypoint build -> app layer with assets -> entrypoint exec -> HTTP 200 ({body:?})"
    );
}

/// Build a Rust app with a real NATIVE dynamic dependency (`openssl` →
/// openssl-sys, system/dynamic → links `libssl.so.3`/`libcrypto.so.3`). The
/// rust runtime layer + base ship NEITHER, so the only way this serves is if the
/// buildpack shipped the binary's native-lib closure into the app layer's
/// /usr/lib — the per-app fix for native FFI deps (vs polluting the shared layer).
async fn rust_native_lib_build(build_id: u64) -> Option<BuildFixture> {
    let data = std::env::var("JKB_DATA").ok()?;
    let src = PathBuf::from(data).join("rust-native-src");
    let _ = std::fs::remove_dir_all(&src);
    write_lang_manifest(&src, "rustnative", "rust");
    write(
        src.join("server/Cargo.toml"),
        "[package]\nname = \"rustnative\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ntiny_http = \"0.12\"\nopenssl = \"0.10\"\n",
    );
    // openssl::version::version() forces libssl/libcrypto to be LINKED and CALLED
    // at runtime — so a missing native-lib closure fails the binary on startup.
    write(
        src.join("server/src/main.rs"),
        "fn main() {\n    let port: u16 = std::env::var(\"PORT\").ok().and_then(|p| p.parse().ok()).unwrap_or(3000);\n    let v = openssl::version::version();\n    let tag = v.split(' ').next().unwrap_or(\"?\");\n    let body = format!(\"native-ok {}\\n\", tag);\n    let server = tiny_http::Server::http((\"0.0.0.0\", port)).unwrap();\n    println!(\"listening on {port}\");\n    for req in server.incoming_requests() {\n        let _ = req.respond(tiny_http::Response::from_string(body.clone()));\n    }\n}\n",
    );
    networked_lang_build(
        "rustnative",
        "onbox-rustnative.redb",
        "rust.ext4",
        &src,
        BuildTuning {
            vcpu: 4,
            guest_mem_mib: 2048,
            cgroup_mem_mib: 2560,
            cgroup_cpu_max: "400000 100000",
            scratch_mib: 2048,
            output_mib: 128,
            timeout_secs: 600,
            fetch_deadline_secs: 240,
        },
        build_id,
    )
    .await
}

/// Native-FFI acceptance: a Rust app linking openssl (libssl/libcrypto) builds →
/// the buildpack ships its native-lib closure into the app layer's /usr/lib →
/// the layered runtime (whose rust runtime layer + base carry NO openssl) serves
/// it → HTTP 200 "native-ok OpenSSL". Proves native deps ride the app layer, NOT
/// the shared rust runtime layer.
///
///   sudo env JKB_DATA=… JKB_FC_RELEASE=… JKB_BASELAYERS=… JKB_AGENT=… \
///       <test-bin> --ignored --nocapture rust_native_lib_pipeline_to_http_200
#[tokio::test]
#[ignore = "rust native-lib pipeline: needs KVM + root + rust.ext4 + rust runtime layer + agent + build bridge"]
async fn rust_native_lib_pipeline_to_http_200() {
    let Some(fx) = rust_native_lib_build(1).await else {
        return;
    };
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let body = boot_layered_and_curl(
        &fx, &store_dir, &agent_bin, "rustn", "172.24.0.1", "172.24.0.2", "AA:FC:00:00:24:02",
    )
    .await
    .expect("agent should serve HTTP 200 from a rust server linking openssl via the per-app native-lib closure");
    assert_eq!(
        body, "native-ok OpenSSL",
        "openssl (libssl/libcrypto) must be shipped into the app layer and resolve at runtime"
    );
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: rust native-FFI (openssl) build -> app-layer /usr/lib closure -> runtime -> HTTP 200 ({body:?})"
    );
}

/// Build a Rust app on `aws-lc-rs` (default features) with aws-lc-sys forced onto its
/// CMake builder (`AWS_LC_SYS_CMAKE_BUILDER=1` via the app's own `.cargo/config.toml`
/// `[env]`, the way a tenant sets build-script env). On x86_64 Linux aws-lc-sys
/// otherwise picks its cc builder, which needs no cmake; forcing CMake makes the build
/// fail outright on a toolchain without cmake, so this pins the image's cmake contract.
async fn rust_cmake_sys_build(build_id: u64) -> Option<BuildFixture> {
    let data = std::env::var("JKB_DATA").ok()?;
    let src = PathBuf::from(data).join("rust-cmake-src");
    let _ = std::fs::remove_dir_all(&src);
    write_lang_manifest(&src, "rustcmake", "rust");
    write(
        src.join("server/Cargo.toml"),
        "[package]\nname = \"rustcmake\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\ntiny_http = \"0.12\"\naws-lc-rs = \"1\"\n",
    );
    write(
        src.join("server/.cargo/config.toml"),
        "[env]\nAWS_LC_SYS_CMAKE_BUILDER = \"1\"\n",
    );
    // A SHA-256 through aws-lc's libcrypto at runtime: the body is the digest's first
    // 8 bytes in hex, so a stubbed or unlinked crypto library cannot produce it.
    write(
        src.join("server/src/main.rs"),
        "use aws_lc_rs::digest;\n\nfn main() {\n    let port: u16 = std::env::var(\"PORT\").ok().and_then(|p| p.parse().ok()).unwrap_or(3000);\n    let d = digest::digest(&digest::SHA256, b\"jkbase\");\n    let hex: String = d.as_ref()[..8].iter().map(|b| format!(\"{b:02x}\")).collect();\n    let body = format!(\"aws-lc-ok {hex}\\n\");\n    let server = tiny_http::Server::http((\"0.0.0.0\", port)).unwrap();\n    println!(\"listening on {port}\");\n    for req in server.incoming_requests() {\n        let _ = req.respond(tiny_http::Response::from_string(body.clone()));\n    }\n}\n",
    );
    networked_lang_build(
        "rustcmake",
        "onbox-rustcmake.redb",
        "rust.ext4",
        &src,
        BuildTuning {
            vcpu: 4,
            guest_mem_mib: 2048,
            cgroup_mem_mib: 2560,
            cgroup_cpu_max: "400000 100000",
            scratch_mib: 2048,
            output_mib: 128,
            timeout_secs: 900,
            fetch_deadline_secs: 240,
        },
        build_id,
    )
    .await
}

/// CMake acceptance: a Rust app whose `-sys` dependency (aws-lc-sys) builds its C
/// library with CMake builds in rust.ext4 → the layered runtime serves it → HTTP 200
/// with the SHA-256 of "jkbase" computed by aws-lc.
///
///   sudo env JKB_DATA=… JKB_FC_RELEASE=… JKB_BASELAYERS=… JKB_AGENT=… \
///       <test-bin> --ignored --nocapture rust_cmake_sys_pipeline_to_http_200
#[tokio::test]
#[ignore = "rust cmake-sys pipeline: needs KVM + root + rust.ext4 + rust runtime layer + agent + build bridge"]
async fn rust_cmake_sys_pipeline_to_http_200() {
    let Some(fx) = rust_cmake_sys_build(1).await else {
        return;
    };
    let Some((store_dir, agent_bin)) = resolve_runtime_env(&fx) else {
        return;
    };
    let body = boot_layered_and_curl(
        &fx, &store_dir, &agent_bin, "rustk", "172.20.0.1", "172.20.0.2", "AA:FC:00:00:20:02",
    )
    .await
    .expect("agent should serve HTTP 200 from a rust server built with aws-lc-sys's CMake builder");
    // sha256("jkbase")[..8]
    assert_eq!(body, "aws-lc-ok 15b14a3580f46819", "aws-lc must compute SHA-256 at runtime");
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!("PASS: rust aws-lc-sys (CMake builder) build -> runtime -> HTTP 200 ({body:?})");
}

/// Build a minimal Trunk (Rust/WASM frontend) STATIC site through the pipeline:
/// `cargo fetch` pulls the crates through the proxy, then the buildpack downloads the
/// exact version-matched `wasm-bindgen` CLI release from github (allow-listed) onto
/// PATH — it deliberately does NOT run `trunk build` during fetch (that would run
/// untrusted build code with the network up). The offline `trunk build --release`
/// then produces a `dist/` the host collects into the served site slot. Unlike the
/// server fixtures this is a `[sites.*] build = "trunk"` target (`TargetKind::Static`)
/// → `/out/static.tar.gz` → staged `_site_<name>/`.
async fn trunk_static_build(build_id: u64) -> Option<BuildFixture> {
    let data = std::env::var("JKB_DATA").ok()?;
    let src = PathBuf::from(data).join("trunk-fixture-src");
    let _ = std::fs::remove_dir_all(&src);
    // A built site, not a server: the platform builds ./web with trunk and serves
    // the produced static tree as site `app` (→ staged `_site_app/`).
    write(
        src.join("jkbase.toml"),
        "[project]\nname = \"trunkfix\"\n\n[sites.app]\nsource = \"./web\"\nbuild = \"trunk\"\n",
    );
    // Canonical minimal trunk app: a wasm-bindgen crate + a Trunk.toml + an
    // index.html template carrying a marker we assert survives into the bundle.
    write(
        src.join("web/Cargo.toml"),
        "[package]\nname = \"trunkfix\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nwasm-bindgen = \"=0.2.95\"\n",
    );
    write(src.join("web/Trunk.toml"), "[build]\n");
    write(
        src.join("web/index.html"),
        "<!DOCTYPE html>\n<html>\n<head>\n  <meta charset=\"utf-8\"/>\n  <link data-trunk rel=\"rust\"/>\n</head>\n<body><div id=\"app\">trunk-onbox-marker</div></body>\n</html>\n",
    );
    write(
        src.join("web/src/main.rs"),
        "use wasm_bindgen::prelude::*;\n\nfn main() {\n    // Touch wasm-bindgen so the dep is real and trunk runs wasm-bindgen on the output.\n    let _ = JsValue::from_str(\"trunk-onbox\");\n}\n",
    );
    networked_lang_build(
        "trk",
        "onbox-trunk.redb",
        "trunk.ext4",
        &src,
        BuildTuning {
            vcpu: 4,
            guest_mem_mib: 2048,
            cgroup_mem_mib: 2560,
            cgroup_cpu_max: "400000 100000",
            // cargo + wasm build + wasm-bindgen + wasm-opt write a big target/ dir.
            scratch_mib: 2048,
            output_mib: 128,
            timeout_secs: 600,
            fetch_deadline_secs: 300,
        },
        build_id,
    )
    .await
}

/// Trunk static acceptance (build half): a `[sites.app] build = "trunk"` builds in a
/// real build VM and the host collects the produced `dist/` into the served site slot
/// `_site_app/`. Asserts the bundle landed — index.html (carrying the source marker)
/// plus the trunk-emitted `.wasm` + `.js`. The SERVE half is the committed-static path
/// (already proven by www/console), since `collect_static_site` lands content in the
/// identical staged location a committed site is copied into.
///
///   cargo test -p jkbase-server --no-run
///   sudo tools/setup-build-net.sh   # once
///   sudo env JKB_DATA=… JKB_FC_RELEASE=… \
///       <test-bin> --ignored --nocapture trunk_static_pipeline_emits_site_tree
#[tokio::test]
#[ignore = "trunk static pipeline: needs KVM + root + trunk.ext4 + build bridge"]
async fn trunk_static_pipeline_emits_site_tree() {
    let Some(fx) = trunk_static_build(1).await else {
        return;
    };
    let site = fx.staged.join("_site_app");
    let index = site.join("index.html");
    assert!(
        index.is_file(),
        "trunk build must land index.html in the served site slot {}",
        site.display()
    );
    let html = std::fs::read_to_string(&index).unwrap();
    assert!(
        html.contains("trunk-onbox-marker"),
        "served index.html must preserve the source template body; got:\n{html}"
    );
    // Trunk rewrites index.html to load the produced bundle: a hashed `.js` loader +
    // a `_bg.wasm`. Their presence proves trunk actually compiled (not just copied).
    let has_ext = |ext: &str| {
        std::fs::read_dir(&site)
            .unwrap()
            .filter_map(|e| e.ok())
            .any(|e| e.path().extension().and_then(|x| x.to_str()) == Some(ext))
    };
    assert!(
        has_ext("wasm"),
        "trunk must emit a .wasm into the site slot"
    );
    assert!(
        has_ext("js"),
        "trunk must emit a .js loader into the site slot"
    );
    let _ = std::fs::remove_dir_all(&fx.staged);
    println!(
        "PASS: trunk static build -> /static.tar.gz -> staged _site_app/ (index.html + wasm + js)"
    );
}
