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

/// The total is the server's: what the monthly cap is held against (older servers: absent).
fn bandwidth_line(usage: &serde_json::Value) -> String {
    let bytes = |field: &str| usage[field].as_u64().unwrap_or(0);
    let (rx, tx, mail) = (bytes("rx_bytes"), bytes("tx_bytes"), bytes("mail_bytes"));
    let total = usage["bandwidth_bytes"].as_u64();
    let total = total.unwrap_or_else(|| rx.saturating_add(tx).saturating_add(mail));
    let mail = match mail {
        0 => String::new(),
        sent => format!(" + mail {}", fmt_bytes(sent)),
    };
    format!(
        "  Bandwidth: {} (rx {} + tx {}{mail})",
        fmt_bytes(total),
        fmt_bytes(rx),
        fmt_bytes(tx)
    )
}

/// Its own line, never part of the bandwidth: the server doesn't hold the cap against it. An older
/// server has no such figure.
fn storage_downloads_line(usage: &serde_json::Value) -> Option<String> {
    let sent = usage["storage_download_bytes"].as_u64()?;
    Some(format!(
        "  Storage downloads: {} (shown only: not counted towards the bandwidth limit yet)",
        fmt_bytes(sent)
    ))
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
    let storage = v["storage_bytes"].as_u64().unwrap_or(0);
    // What the storage quota checks count: data disks at their full size (older servers: absent).
    let storage_reserved = v["storage_reserved_bytes"].as_u64();
    // Server-side build-VM WALL time, metered on build exit — one VM per build target,
    // so a fan-out build sums its targets. Distinct from `cpu_seconds` (runtime-VM CPU);
    // it's the field the build-minute quota gate counts against.
    let build_seconds = v["build_seconds"].as_u64().unwrap_or(0);

    println!("Usage for '{project_id}' (month-to-date):");
    println!("  CPU:       {cpu:.1} cpu-seconds");
    println!("{}", bandwidth_line(&v));
    if let Some(line) = storage_downloads_line(&v) {
        println!("{line}");
    }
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
    if let Some(line) = super::account::projects_line(&client, &api).await {
        println!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bandwidth_is_what_the_cap_counts() {
        let old = json!({"rx_bytes": 1024, "tx_bytes": 1024});
        assert_eq!(
            bandwidth_line(&old),
            "  Bandwidth: 2.00 KiB (rx 1.00 KiB + tx 1.00 KiB)"
        );
        assert_eq!(storage_downloads_line(&old), None);
        let new = json!({
            "rx_bytes": 1024, "tx_bytes": 1024, "mail_bytes": 2048, "bandwidth_bytes": 4096,
            "storage_download_bytes": 8192
        });
        assert_eq!(
            bandwidth_line(&new),
            "  Bandwidth: 4.00 KiB (rx 1.00 KiB + tx 1.00 KiB + mail 2.00 KiB)"
        );
        assert_eq!(
            storage_downloads_line(&new).unwrap(),
            "  Storage downloads: 8.00 KiB (shown only: not counted towards the bandwidth limit yet)"
        );
    }
}
