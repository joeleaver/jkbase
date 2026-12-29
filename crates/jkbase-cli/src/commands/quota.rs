//! `jkbase quota`: show or set a project's resource quotas.
//!
//! Tenant sets are capped server-side at the platform default, or at the cap's current
//! value where an operator granted more; an operator's `--admin-token` may raise them.
//! A set that the server capped is reported, so a refused raise never reads as a success.
//! The build-VM size and length (`--set-build-mem-mib`, `--set-build-timeout`,
//! `--set-build-vcpus`) are operator-only — they spend shared-host build capacity — so a
//! tenant attempt is refused by the server, and the server's reason is printed rather than
//! a bare status. The slow storage tier's limits (`--set-slow-storage-gib`,
//! `--set-slow-read-gib-per-month`) are operator-only for the same reason: they spend our
//! provider bill. So are the public files address's (`--set-files-requests-per-sec`,
//! `--set-files-downloads`), which spend what every project's visitors share.

use super::resolve_project_id;
use super::usage::{GIB, fmt_bytes};

/// The caps a `jkbase quota` invocation asked to set. Only the passed ones are sent.
#[derive(Default)]
pub(super) struct QuotaSet {
    pub storage_gib: Option<f64>,
    pub bandwidth_gib: Option<f64>,
    pub build_minutes: Option<f64>,
    pub build_mem_mib: Option<u32>,
    pub build_timeout_secs: Option<u32>,
    pub build_vcpus: Option<u32>,
    pub mail_per_day: Option<u64>,
    pub mail_spool_mib: Option<u64>,
    pub mail_received_per_day: Option<u64>,
    pub slow_storage_gib: Option<f64>,
    pub slow_read_gib_per_month: Option<f64>,
    pub files_requests_per_sec: Option<u32>,
    pub files_downloads: Option<u32>,
}

impl QuotaSet {
    /// The partial JSON body: ONLY the caps the operator actually passed. The server merges
    /// them onto the project's current values (an omitted cap is preserved, never zeroed).
    /// Sending a full body with defaulted-to-0 caps used to silently zero an untouched cap
    /// under --admin-token (the clamp that would have masked it is skipped for admins).
    /// Errs on a GiB flag that isn't a finite size in `0..=MAX_GIB` (see [`gib_bytes`]).
    fn body(&self) -> anyhow::Result<serde_json::Map<String, serde_json::Value>> {
        let mut body = serde_json::Map::new();
        if let Some(g) = self.storage_gib {
            body.insert(
                "storage_bytes_max".into(),
                gib_bytes("--set-storage-gib", g)?.into(),
            );
        }
        if let Some(g) = self.bandwidth_gib {
            body.insert(
                "bandwidth_bytes_per_month".into(),
                gib_bytes("--set-bandwidth-gib", g)?.into(),
            );
        }
        if let Some(m) = self.build_minutes {
            // Quota is stored in build-SECONDS; the CLI takes minutes, the unit the default
            // (1000 build-minutes) is stated in. Non-admin sets are capped server-side.
            body.insert("build_seconds_per_month".into(), ((m * 60.0) as u64).into());
        }
        if let Some(mib) = self.build_mem_mib {
            body.insert("build_mem_mib".into(), mib.into());
        }
        if let Some(secs) = self.build_timeout_secs {
            body.insert("build_timeout_secs".into(), secs.into());
        }
        if let Some(n) = self.build_vcpus {
            body.insert("build_vcpus".into(), n.into());
        }
        if let Some(n) = self.mail_per_day {
            body.insert("mail_sent_per_day".into(), n.into());
        }
        if let Some(mib) = self.mail_spool_mib {
            body.insert("mail_queued_bytes_max".into(), (mib * 1024 * 1024).into());
        }
        if let Some(n) = self.mail_received_per_day {
            body.insert("mail_received_per_day".into(), n.into());
        }
        if let Some(g) = self.slow_storage_gib {
            body.insert(
                "slow_storage_bytes_max".into(),
                gib_bytes("--set-slow-storage-gib", g)?.into(),
            );
        }
        if let Some(g) = self.slow_read_gib_per_month {
            body.insert(
                "slow_read_bytes_per_month".into(),
                gib_bytes("--set-slow-read-gib-per-month", g)?.into(),
            );
        }
        if let Some(n) = self.files_requests_per_sec {
            body.insert("files_requests_per_sec".into(), n.into());
        }
        if let Some(n) = self.files_downloads {
            body.insert("files_downloads".into(), n.into());
        }
        Ok(body)
    }
}

/// The largest GiB value a quota flag takes: 1 PiB. Far above any real grant, and it keeps the
/// byte count well inside `u64`.
const MAX_GIB: f64 = 1024.0 * 1024.0;

/// `gib` GiB in bytes. A float-to-int cast saturates (NaN and negatives to 0, huge values to
/// `u64::MAX`), which would silently zero a cap or make it unlimited, so anything that isn't a
/// finite size in `0..=MAX_GIB` is an error naming the flag.
fn gib_bytes(flag: &str, gib: f64) -> anyhow::Result<u64> {
    if !gib.is_finite() || gib < 0.0 {
        anyhow::bail!("{flag} must be a finite, non-negative number of GiB (got {gib})");
    }
    if gib > MAX_GIB {
        anyhow::bail!("{flag} must be at most {MAX_GIB} GiB (1 PiB) (got {gib})");
    }
    Ok((gib * GIB) as u64)
}

pub(super) async fn run_quota(
    project: Option<String>,
    set: QuotaSet,
    admin_token: Option<String>,
    api: String,
) -> anyhow::Result<()> {
    let project_id = resolve_project_id(project)?;
    let token =
        crate::credentials::load_token()?.ok_or_else(|| anyhow::anyhow!("not authenticated"))?;
    let client = crate::credentials::authenticated_client(&token);
    let url = format!("{api}/projects/{project_id}/quota");

    let body = set.body()?;
    if !body.is_empty() {
        let mut post = client.post(&url).json(&serde_json::Value::Object(body.clone()));
        if let Some(tok) = &admin_token {
            post = post.header("X-Admin-Token", tok);
        }
        let resp = post.send().await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let reason = resp
                .json::<serde_json::Value>()
                .await
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_owned));
            match reason {
                Some(r) => anyhow::bail!("failed to set quota ({status}): {r}"),
                None => anyhow::bail!("failed to set quota ({status})"),
            }
        }
        println!(
            "{}",
            if admin_token.is_some() {
                "Quota updated (admin override)."
            } else {
                "Quota updated (values are capped at the platform default or your current grant)."
            }
        );
    }

    // Pass the admin token on the read too, so an operator setting a quota on a tenant's
    // project sees the real values back (the GET is owner-scoped otherwise → 404→default).
    let mut get = client.get(&url);
    if let Some(tok) = &admin_token {
        get = get.header("X-Admin-Token", tok);
    }
    let resp = get.send().await?;
    if !resp.status().is_success() {
        // Don't parse an error body as a quota — its missing fields would print as an
        // all-zero "platform default" quota, hiding the not-found/authorization failure.
        anyhow::bail!("failed to read quota ({})", resp.status());
    }
    let v: serde_json::Value = resp.json().await?;
    for note in capped_notes(&body, &v) {
        println!("Note: {note}");
    }
    println!("Quota for '{project_id}':");
    println!(
        "  Storage cap:   {}",
        fmt_bytes(v["storage_bytes_max"].as_u64().unwrap_or(0))
    );
    println!(
        "  Bandwidth cap: {} / month",
        fmt_bytes(v["bandwidth_bytes_per_month"].as_u64().unwrap_or(0))
    );
    println!(
        "  Build cap:     {:.0} build-minutes / month",
        v["build_seconds_per_month"].as_u64().unwrap_or(0) as f64 / 60.0
    );
    println!("  Build memory:  {}", build_mem_line(&v["build_mem_mib"]));
    println!("  Build timeout: {}", build_timeout_line(&v["build_timeout_secs"]));
    println!("  Build vCPUs:   {}", build_vcpus_line(&v["build_vcpus"]));
    println!(
        "  Mail ceiling:  {} recipients / day (warm-up starts lower)",
        v["mail_sent_per_day"].as_u64().unwrap_or(0)
    );
    println!(
        "  Mail spool:    {}",
        fmt_bytes(v["mail_queued_bytes_max"].as_u64().unwrap_or(0))
    );
    println!(
        "  Mail inbound:  {} recipients / day",
        v["mail_received_per_day"].as_u64().unwrap_or(0)
    );
    println!(
        "  Slow storage:  {}",
        slow_storage_line(v["slow_storage_bytes_max"].as_u64().unwrap_or(0))
    );
    println!(
        "  Slow reads:    {} / month",
        fmt_bytes(v["slow_read_bytes_per_month"].as_u64().unwrap_or(0))
    );
    println!(
        "  Files address: {}",
        files_line(&v["files_requests_per_sec"], &v["files_downloads"])
    );
    println!(
        "  Source:        {}",
        if v["overridden"].as_bool().unwrap_or(false) {
            "per-project override"
        } else {
            "platform default"
        }
    );
    if v["bandwidth_blocked"].as_bool().unwrap_or(false) {
        let reason = v["blocked_reason"].as_str().unwrap_or("over quota");
        println!("  STATUS:        BLOCKED — {reason}");
    }
    Ok(())
}

/// One line per cap the invocation asked to set that the project doesn't now carry: the
/// server capped it (a tenant asked for more than the default or its current grant). An
/// admin write is never capped, so this only fires for a tenant. Shown in the units the
/// flag took (GiB, minutes), not the wire's bytes and seconds.
fn capped_notes(
    sent: &serde_json::Map<String, serde_json::Value>,
    got: &serde_json::Value,
) -> Vec<String> {
    let mut notes = Vec::new();
    for (key, want) in sent {
        let (Some(want), Some(have)) = (want.as_u64(), got[key.as_str()].as_u64()) else {
            continue;
        };
        if want == have {
            continue;
        }
        let (what, want, have) = match key.as_str() {
            "build_seconds_per_month" => (
                "build cap",
                format!("{:.0} build-minutes", want as f64 / 60.0),
                format!("{:.0}", have as f64 / 60.0),
            ),
            "storage_bytes_max" => ("storage cap", fmt_bytes(want), fmt_bytes(have)),
            "bandwidth_bytes_per_month" => ("bandwidth cap", fmt_bytes(want), fmt_bytes(have)),
            "mail_queued_bytes_max" => ("mail spool cap", fmt_bytes(want), fmt_bytes(have)),
            "mail_sent_per_day" => ("daily mail ceiling", format!("{want} recipients"), have.to_string()),
            "mail_received_per_day" => ("daily inbound ceiling", format!("{want} recipients"), have.to_string()),
            _ => (key.as_str(), want.to_string(), have.to_string()),
        };
        notes.push(format!(
            "the {what} was capped: you asked for {want}, the project has {have}. Only the \
             platform operator can raise a cap above the default or a current grant."
        ));
    }
    notes
}

/// The public files address's limits, each `null` (or absent, from a server predating it) when
/// the project has the default.
fn files_line(requests: &serde_json::Value, downloads: &serde_json::Value) -> String {
    let or_default = |v: &serde_json::Value| match v.as_u64() {
        Some(n) => n.to_string(),
        None => "server default".into(),
    };
    format!(
        "requests a second: {}; downloads at once: {}",
        or_default(requests),
        or_default(downloads)
    )
}

/// The slow-tier cap; `0` (or absent, from a server predating it) means the tier is off.
fn slow_storage_line(bytes: u64) -> String {
    if bytes == 0 {
        "off (the platform operator enables it)".into()
    } else {
        fmt_bytes(bytes)
    }
}

/// `build_mem_mib` is `null` (or absent, from a server predating it) when the project uses
/// the server's default build-VM size, which the control API doesn't know.
fn build_mem_line(v: &serde_json::Value) -> String {
    match v.as_u64() {
        Some(mib) => format!("{mib} MiB per build VM"),
        None => "server default per build VM".into(),
    }
}

/// As [`build_mem_line`], for the build-VM timeout.
fn build_timeout_line(v: &serde_json::Value) -> String {
    match v.as_u64() {
        Some(secs) => format!("{secs} s ({} min) per build VM", secs / 60),
        None => "server default per build VM".into(),
    }
}

/// As [`build_mem_line`], for the build-VM vCPUs.
fn build_vcpus_line(v: &serde_json::Value) -> String {
    match v.as_u64() {
        Some(n) => format!("{n} per build VM"),
        None => "server default per build VM".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn body_carries_only_the_passed_caps() {
        let set = QuotaSet {
            build_minutes: Some(3000.0),
            build_mem_mib: Some(8192),
            build_timeout_secs: Some(3600),
            build_vcpus: Some(0),
            ..Default::default()
        };
        let body = set.body().unwrap();
        assert_eq!(body.len(), 4);
        assert_eq!(body["build_seconds_per_month"], 180000);
        assert_eq!(body["build_mem_mib"], 8192);
        assert_eq!(body["build_timeout_secs"], 3600);
        assert_eq!(body["build_vcpus"], 0, "0 is sent: it clears the override");
        assert!(QuotaSet::default().body().unwrap().is_empty());
        let mail = QuotaSet {
            mail_per_day: Some(5000),
            mail_spool_mib: Some(512),
            mail_received_per_day: Some(300),
            ..Default::default()
        }
        .body()
        .unwrap();
        assert_eq!(mail["mail_sent_per_day"], 5000);
        assert_eq!(mail["mail_queued_bytes_max"], 512u64 << 20);
        assert_eq!(mail["mail_received_per_day"], 300);
    }

    #[test]
    fn slow_tier_caps_are_sent_in_bytes_and_shown_as_off_at_zero() {
        let body = QuotaSet {
            slow_storage_gib: Some(2.0),
            slow_read_gib_per_month: Some(0.5),
            ..Default::default()
        }
        .body()
        .unwrap();
        assert_eq!(body.len(), 2);
        assert_eq!(body["slow_storage_bytes_max"], 2u64 << 30);
        assert_eq!(body["slow_read_bytes_per_month"], 1u64 << 29);
        let off = QuotaSet {
            slow_storage_gib: Some(0.0),
            ..Default::default()
        }
        .body()
        .unwrap();
        assert_eq!(
            off["slow_storage_bytes_max"], 0,
            "0 is sent: it turns the tier off"
        );
        assert!(slow_storage_line(0).starts_with("off"));
        assert_eq!(slow_storage_line(2 << 30), fmt_bytes(2 << 30));
    }

    #[test]
    fn gib_flags_refuse_values_a_cast_would_saturate() {
        let flags: [fn(f64) -> QuotaSet; 4] = [
            |g| QuotaSet {
                storage_gib: Some(g),
                ..Default::default()
            },
            |g| QuotaSet {
                bandwidth_gib: Some(g),
                ..Default::default()
            },
            |g| QuotaSet {
                slow_storage_gib: Some(g),
                ..Default::default()
            },
            |g| QuotaSet {
                slow_read_gib_per_month: Some(g),
                ..Default::default()
            },
        ];
        let bad = [
            -1.0,
            -0.5,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            1e30,
            MAX_GIB + 1.0,
        ];
        for set in flags {
            for g in bad {
                let err = set(g).body().unwrap_err().to_string();
                assert!(err.contains("--set-"), "names the flag: {err}");
            }
            for g in [0.0, 0.5, MAX_GIB] {
                assert!(set(g).body().is_ok(), "{g}");
            }
        }
        assert_eq!(gib_bytes("f", MAX_GIB).unwrap(), 1u64 << 50);
        let nan = gib_bytes("f", f64::NAN).unwrap_err().to_string();
        assert!(nan.contains("finite"), "{nan}");
        let neg = gib_bytes("f", -1.0).unwrap_err().to_string();
        assert!(neg.contains("non-negative"), "{neg}");
        let huge = gib_bytes("f", 1e30).unwrap_err().to_string();
        assert!(huge.contains("at most"), "{huge}");
    }

    #[test]
    fn a_capped_set_is_reported_not_silent() {
        let sent = QuotaSet {
            build_minutes: Some(3000.0),
            ..Default::default()
        }
        .body()
        .unwrap();
        let capped = serde_json::json!({ "build_seconds_per_month": 60000 });
        let notes = capped_notes(&sent, &capped);
        assert_eq!(notes.len(), 1);
        assert!(
            notes[0].contains("build cap was capped: you asked for 3000 build-minutes, the project has 1000"),
            "{}",
            notes[0]
        );
        let granted = serde_json::json!({ "build_seconds_per_month": 180000 });
        assert!(capped_notes(&sent, &granted).is_empty());
        // `0` clears a build-VM override to `null`: that is the request honoured, not capped.
        let mut clear = serde_json::Map::new();
        clear.insert("build_vcpus".into(), 0.into());
        assert!(capped_notes(&clear, &serde_json::json!({ "build_vcpus": null })).is_empty());
    }

    #[test]
    fn build_mem_line_distinguishes_override_from_default() {
        assert_eq!(build_mem_line(&8192.into()), "8192 MiB per build VM");
        assert_eq!(
            build_mem_line(&serde_json::Value::Null),
            "server default per build VM"
        );
    }

    #[test]
    fn build_timeout_and_vcpus_lines_distinguish_override_from_default() {
        assert_eq!(build_timeout_line(&3600.into()), "3600 s (60 min) per build VM");
        assert_eq!(build_vcpus_line(&8.into()), "8 per build VM");
        // Null from a default project; absent (Null on index) from a server predating them.
        let old = serde_json::json!({ "build_mem_mib": null });
        for v in [&serde_json::Value::Null, &old["build_timeout_secs"]] {
            assert_eq!(build_timeout_line(v), "server default per build VM");
            assert_eq!(build_vcpus_line(v), "server default per build VM");
        }
    }
}
