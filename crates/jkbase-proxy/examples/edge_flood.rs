//! `edge_flood` — does one tenant's flood of distinct large files hold up another tenant's
//! static site when the proxy serves both from a slow disk? (card 1d, "read limits")
//!
//! Stands up the REAL proxy and static edge in serve mode over two projects, `hostile` (many
//! large files) and `victim` (many small ones), with a stub VM that answers `vm` to anything
//! the edge leaves to it. Then:
//!
//! 1. **Baseline:** the victim's visitor fetches cold files one after another; each latency is
//!    recorded.
//! 2. **Flood:** `--clients` visitors of the hostile project fetch distinct cold large files
//!    as fast as they can, and the victim's visitor fetches more cold files meanwhile.
//!
//! It prints p50/p95/p99/max for both phases, how many victim answers came from the VM, and
//! the flood's throughput. Run it with `--limits on` (card 1d's defaults) and `--limits off`
//! (no budget, unbounded queue, a large pool: the edge before 1d) to compare.
//!
//! The disk matters: on an SSD the flood barely registers. `tools/edge-flood.sh` makes a slow
//! disk (a loop device with an `io.max` cap, standing in for prod's hard disks), drops caches
//! between the steps and runs both modes.
//!
//! ```text
//! cargo run -p jkbase-proxy --release --example edge_flood -- prepare --dir /mnt/edge
//! cargo run -p jkbase-proxy --release --example edge_flood -- run --dir /mnt/edge --limits on
//! ```

use jkbase_common::served_deployment::{ServedDeployment, ServedDeployments};
use jkbase_proxy::edge::{EdgeConfig, EdgeMode, ReadLimitsConfig, StaticEdge};
use jkbase_proxy::{DomainTarget, ProxyConfig, new_domain_map, new_routing_table, serve};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const HOSTILE: &str = "hostile";
const VICTIM: &str = "victim";

struct Args {
    cmd: String,
    dir: PathBuf,
    limits: bool,
    hostile_files: usize,
    hostile_mib: usize,
    victim_files: usize,
    victim_kib: usize,
    clients: usize,
    baseline: usize,
    flooded: usize,
}

fn args() -> Args {
    let mut a = Args {
        cmd: String::new(),
        dir: PathBuf::new(),
        limits: true,
        hostile_files: 400,
        hostile_mib: 16,
        victim_files: 400,
        victim_kib: 32,
        clients: 64,
        baseline: 60,
        flooded: 200,
    };
    let mut it = std::env::args().skip(1);
    a.cmd = it.next().expect("prepare | run");
    while let Some(flag) = it.next() {
        let v = it.next().unwrap_or_else(|| panic!("{flag} needs a value"));
        match flag.as_str() {
            "--dir" => a.dir = v.into(),
            "--limits" => a.limits = v == "on",
            "--hostile-files" => a.hostile_files = v.parse().unwrap(),
            "--hostile-mib" => a.hostile_mib = v.parse().unwrap(),
            "--victim-files" => a.victim_files = v.parse().unwrap(),
            "--victim-kib" => a.victim_kib = v.parse().unwrap(),
            "--clients" => a.clients = v.parse().unwrap(),
            "--baseline" => a.baseline = v.parse().unwrap(),
            "--flooded" => a.flooded = v.parse().unwrap(),
            _ => panic!("unknown flag {flag}"),
        }
    }
    assert!(!a.dir.as_os_str().is_empty(), "--dir is required");
    a
}

fn tree(dir: &Path, project: &str) -> PathBuf {
    dir.join(project).join("deployments").join("v1")
}

fn prepare(a: &Args) {
    let write = |project: &str, n: usize, len: usize| {
        let t = tree(&a.dir, project);
        std::fs::create_dir_all(&t).unwrap();
        // Distinct bytes per file, so nothing below the page cache can share them.
        for i in 0..n {
            let mut body = vec![0u8; len];
            for (j, b) in body.iter_mut().enumerate().step_by(4096) {
                *b = (i + j) as u8;
            }
            std::fs::write(t.join(format!("f{i}.bin")), &body).unwrap();
        }
    };
    write(HOSTILE, a.hostile_files, a.hostile_mib << 20);
    write(VICTIM, a.victim_files, a.victim_kib << 10);
    println!("prepared {}", a.dir.display());
}

/// GET `path` on `host`; `(latency, answered by the VM)`. Adds to `bytes` as they arrive: a large
/// file of a flood held to its budget may not finish while we measure.
async fn get(
    port: u16,
    host: &str,
    path: &str,
    bytes: &AtomicU64,
) -> std::io::Result<(Duration, bool)> {
    let started = Instant::now();
    let mut sock = TcpStream::connect(("127.0.0.1", port)).await?;
    sock.write_all(
        format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes(),
    )
    .await?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut head = Vec::new();
    loop {
        let n = sock.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        if head.len() < 4096 {
            head.extend_from_slice(&buf[..n.min(4096)]);
        }
        bytes.fetch_add(n as u64, Ordering::Relaxed);
    }
    let text = String::from_utf8_lossy(&head);
    let vm = text
        .split_once("\r\n\r\n")
        .is_some_and(|(_, b)| b.starts_with("vm"));
    Ok((started.elapsed(), vm))
}

fn report(label: &str, mut lat: Vec<Duration>, vm: usize) {
    lat.sort();
    let pct = |p: f64| lat[((lat.len() as f64 * p) as usize).min(lat.len() - 1)];
    println!(
        "{label:>9}: n={} p50={:?} p95={:?} p99={:?} max={:?} answered-by-vm={vm}",
        lat.len(),
        pct(0.50),
        pct(0.95),
        pct(0.99),
        lat[lat.len() - 1]
    );
}

async fn run(a: Args) {
    // The stub VM: answers anything the edge leaves to it at once.
    let vm = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let backend_port = vm.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = vm.accept().await {
            tokio::spawn(async move {
                let mut b = [0u8; 4096];
                let _ = s.read(&mut b).await;
                let _ = s
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nvm",
                    )
                    .await;
            });
        }
    });

    let served = ServedDeployments::default();
    for p in [HOSTILE, VICTIM] {
        served
            .sync::<()>(p, || {
                Ok(Some(ServedDeployment {
                    deployment_id: format!("{:032x}", 1),
                    version: 1,
                    activated_at: 1_700_000_000,
                }))
            })
            .unwrap();
    }
    let limits = if a.limits {
        ReadLimitsConfig::default()
    } else {
        // The edge before card 1d: tokio's shared blocking pool (512 threads), nothing per
        // project.
        ReadLimitsConfig {
            threads: 512,
            max_bodies: usize::MAX >> 4,
            bodies_per_project: usize::MAX >> 4,
            reads_per_project: usize::MAX >> 4,
            project_read_bps: 0,
            project_read_iops: 0,
            ..ReadLimitsConfig::default()
        }
    };
    let edge = StaticEdge::new(
        EdgeConfig {
            hosting_dir: a.dir.clone(),
            mode: EdgeMode::Serve,
            serve_projects: Default::default(),
            switch: Default::default(),
            sample_one_in: 0,
            max_compares: 1,
            limits,
        },
        served,
    )
    .unwrap();

    let proxy_port = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let domains = new_domain_map();
    let routes = new_routing_table();
    for p in [HOSTILE, VICTIM] {
        let host = format!("{p}.test");
        domains.write().await.insert(
            host.clone(),
            DomainTarget {
                project_id: p.to_string(),
                site: None,
                acme_delegation: None,
            },
        );
        routes.write().await.insert(host, "127.0.0.1".to_string());
    }
    let cfg = ProxyConfig {
        http_port: proxy_port,
        https_port: None,
        platform_domain: "test.local".to_string(),
        cert_manager: None,
        api_addr: None,
        storage_addr: None,
        auth_addr: None,
        mail_addr: None,
        domains: Some(domains),
        activity_tracker: None,
        wake_callback: None,
        db_wake_callback: None,
        backend_port,
        relay_idle_timeout: Duration::from_secs(600),
        max_concurrent_upgrades: 64,
        http_listener: None,
        https_listener: None,
        db_auth_callback: None,
        db_relay_registry: None,
        db_max_concurrent: 1024,
        db_preauth_max: 256,
        db_preauth_per_ip_max: 32,
        db_max_per_project: 64,
        static_edge: Some(edge.clone()),
        mail_setup: false,
        files: None,
        vm_ends: Default::default(),
        mail_dav: None,
    };
    tokio::spawn(async move {
        let _ = serve(cfg, routes, tokio_util::sync::CancellationToken::new()).await;
    });
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", proxy_port)).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let victim_host = format!("{VICTIM}.test");
    let mut next_victim = 0usize;
    let mut victim = |n: usize| {
        let range = next_victim..next_victim + n;
        next_victim += n;
        assert!(range.end <= a.victim_files, "not enough victim files");
        let host = victim_host.clone();
        async move {
            let (mut lat, mut vm) = (Vec::new(), 0);
            for i in range {
                let (d, by_vm) = get(proxy_port, &host, &format!("/f{i}.bin"), &AtomicU64::new(0))
                    .await
                    .unwrap();
                lat.push(d);
                vm += usize::from(by_vm);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            (lat, vm)
        }
    };

    let (lat, vm) = victim(a.baseline).await;
    report("baseline", lat, vm);

    let stop = Arc::new(AtomicBool::new(false));
    let next = Arc::new(AtomicU64::new(0));
    let bytes = Arc::new(AtomicU64::new(0));
    let mut flood = Vec::new();
    for _ in 0..a.clients {
        let (stop, next, bytes) = (stop.clone(), next.clone(), bytes.clone());
        let n = a.hostile_files as u64;
        flood.push(tokio::spawn(async move {
            while !stop.load(Ordering::Relaxed) {
                let i = next.fetch_add(1, Ordering::Relaxed);
                if i >= n {
                    break;
                }
                let host = format!("{HOSTILE}.test");
                let _ = get(proxy_port, &host, &format!("/f{i}.bin"), &bytes).await;
            }
        }));
    }
    tokio::time::sleep(Duration::from_secs(2)).await;
    let started = Instant::now();
    let (lat, vm) = victim(a.flooded).await;
    let secs = started.elapsed().as_secs_f64();
    stop.store(true, Ordering::Relaxed);
    report("flooded", lat, vm);
    println!(
        "    flood: {:.1} MiB/s since it began, {} files started; edge limited={}",
        bytes.load(Ordering::Relaxed) as f64 / (1 << 20) as f64 / (secs + 2.0),
        next.load(Ordering::Relaxed),
        edge.stats().snapshot().limited
    );
    for f in flood {
        f.abort();
    }
}

#[tokio::main]
async fn main() {
    let a = args();
    match a.cmd.as_str() {
        "prepare" => prepare(&a),
        "run" => run(a).await,
        other => panic!("unknown command {other}"),
    }
}
