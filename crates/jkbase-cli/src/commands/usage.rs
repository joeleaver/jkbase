//! `jkbase usage`: the project's metered storage, bandwidth and build time.

use super::resolve_project_id;

pub(super) fn fmt_bytes(b: u64) -> String {
    const U: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < U.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} B")
    } else {
        format!("{v:.2} {}", U[i])
    }
}

pub(super) const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

pub(super) async fn run_usage(project: Option<String>, api: String) -> anyhow::Result<()> {
    let project_id = resolve_project_id(project)?;
    let token =
        crate::credentials::load_token()?.ok_or_else(|| anyhow::anyhow!("not authenticated"))?;
    let client = crate::credentials::authenticated_client(&token);

    let resp = client
        .get(format!("{api}/projects/{project_id}/usage"))
        .send()
        .await?;
    if !resp.status().is_success() {
        anyhow::bail!("failed to fetch usage ({})", resp.status());
    }
    let v: serde_json::Value = resp.json().await?;
    let cpu = v["cpu_seconds"].as_f64().unwrap_or(0.0);
    let rx = v["rx_bytes"].as_u64().unwrap_or(0);
    let tx = v["tx_bytes"].as_u64().unwrap_or(0);
    let storage = v["storage_bytes"].as_u64().unwrap_or(0);
    // What the storage quota checks count: data disks at their full size (older servers: absent).
    let storage_reserved = v["storage_reserved_bytes"].as_u64();
    // Server-side build-VM WALL time, metered on build exit — one VM per build target,
    // so a fan-out build sums its targets. Distinct from `cpu_seconds` (runtime-VM CPU);
    // it's the field the build-minute quota gate counts against.
    let build_seconds = v["build_seconds"].as_u64().unwrap_or(0);

    println!("Usage for '{project_id}' (month-to-date):");
    println!("  CPU:       {cpu:.1} cpu-seconds");
    println!(
        "  Bandwidth: {} (rx {} + tx {})",
        fmt_bytes(rx + tx),
        fmt_bytes(rx),
        fmt_bytes(tx)
    );
    match storage_reserved {
        Some(r) => println!(
            "  Storage:   {} toward quota (data disks at full size; {} in use, billed)",
            fmt_bytes(r),
            fmt_bytes(storage)
        ),
        None => println!("  Storage:   {}", fmt_bytes(storage)),
    }
    println!(
        "  Build:     {:.1} build-minutes ({build_seconds} build-seconds)",
        build_seconds as f64 / 60.0
    );
    println!("  Slow tier: see `jkbase slow-tier` (stored, budget, reads, estimated cost)");
    Ok(())
}
