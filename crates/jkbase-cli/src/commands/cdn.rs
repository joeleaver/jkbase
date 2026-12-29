//! `jkbase cdn`: what a project's files on the CDN used of the month's budget, and for the
//! platform admin the budget, the switch and the zone pool (docs/cdn-operations.md).
//!
//! Every dollar figure comes from the server; this only formats. Sizes are decimal, as the
//! provider's prices and limits are, and are typed with their unit: a bare number is refused.

use super::resolve_project_id;
use clap::{Args, Subcommand};
use jkbase_common::cdn::{
    AddCdnZones, CdnBudgetSet, CdnMonth, CdnPace, CdnPool, CdnState, CdnSummary, SetCdnBudget,
    SwitchCdn, fmt_bytes as b, fmt_usd as usd, parse_bytes, reached,
};
use serde::de::DeserializeOwned;

#[derive(Args)]
pub struct CdnArgs {
    #[command(subcommand)]
    command: Option<CdnCommand>,
    /// Project name (inferred from jkbase.toml if not specified)
    #[arg(long, global = true)]
    project: Option<String>,
    /// Platform API URL
    #[arg(long, global = true, default_value = "https://api.jkbase.app")]
    api: String,
}

#[derive(Subcommand)]
enum CdnCommand {
    /// Set the project's monthly budget, delivered and fetched bytes together (platform admin
    /// only). In force at once, without a pause in service
    Budget {
        /// Like 500GB or 2TB; 0 stops the CDN
        #[arg(long, value_parser = parse_bytes)]
        set: u64,
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
    },
    /// Put the project's files on the CDN (platform admin only)
    On {
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
    },
    /// Serve the project's files from jkbase again (platform admin only)
    Off {
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
    },
    /// Show the zone pool, or enter zones that tools/cdn-zones.py made (platform admin only)
    Zones {
        /// Zone ids to enter
        #[arg(long, value_delimiter = ',')]
        add: Vec<u64>,
        /// Put a zone shown as `damaged` out of use for good. Refused while it may still serve
        #[arg(long, conflicts_with = "add", value_name = "ID")]
        set_aside: Option<u64>,
        /// With --set-aside, on a server without the provider's key: you have seen in the provider's
        /// dashboard that the zone is blocked with a cap of 1 byte and has no hostname, or is gone
        #[arg(long, requires = "set_aside")]
        checked_by_hand: bool,
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
    },
    /// After a restore of the control store: go on with the CDN, once its zones and budgets were
    /// gone through. Refused, with what is missing, until then (platform admin only)
    Resume {
        #[arg(long, env = "JKBASE_ADMIN_TOKEN", hide_env_values = true)]
        admin_token: String,
    },
}

pub(super) async fn run_cdn(args: CdnArgs) -> anyhow::Result<()> {
    let CdnArgs {
        command,
        project,
        api,
    } = args;
    let token =
        crate::credentials::load_token()?.ok_or_else(|| anyhow::anyhow!("not authenticated"))?;
    let client = crate::credentials::authenticated_client(&token);
    let url = |what: &str| {
        let id = resolve_project_id(project)?;
        anyhow::Ok(format!("{api}/projects/{id}/cdn{what}"))
    };
    let lines = match command {
        None => show(&send(client.get(url("")?), None).await?, now()),
        Some(CdnCommand::Budget { set, admin_token }) => {
            let body = SetCdnBudget {
                bytes_per_month: set,
            };
            let req = client.put(url("/budget")?).json(&body);
            budget_set(&send(req, Some(admin_token)).await?)?
        }
        Some(CdnCommand::On { admin_token }) => {
            let req = client.put(url("/switch")?).json(&SwitchCdn { on: true });
            show(&send(req, Some(admin_token)).await?, now())
        }
        Some(CdnCommand::Off { admin_token }) => {
            let req = client.put(url("/switch")?).json(&SwitchCdn { on: false });
            show(&send(req, Some(admin_token)).await?, now())
        }
        Some(CdnCommand::Zones {
            add,
            set_aside,
            checked_by_hand,
            admin_token,
        }) => {
            let url = format!("{api}/cdn/zones");
            let req = match (set_aside, add.is_empty()) {
                (Some(id), _) => client.post(format!(
                    "{url}/{id}/set-aside?checked_by_hand={checked_by_hand}"
                )),
                (None, true) => client.get(url),
                (None, false) => client.post(url).json(&AddCdnZones { zone_ids: add }),
            };
            pool(&send(req, Some(admin_token)).await?)
        }
        Some(CdnCommand::Resume { admin_token }) => {
            let req = client.post(format!("{api}/cdn/resume"));
            pool(&send(req, Some(admin_token)).await?)
        }
    };
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

fn now() -> u64 {
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    since.map_or(0, |d| d.as_secs())
}

/// `3h 20m`, `4 minutes`, for people.
fn span(secs: u64) -> String {
    match secs / 60 {
        m @ 0..=119 => format!("{m} minutes"),
        m @ 120..=2879 => format!("{}h {}m", m / 60, m % 60),
        m => format!("{} days", m / 1440),
    }
}

async fn send<T: DeserializeOwned>(
    req: reqwest::RequestBuilder,
    admin_token: Option<String>,
) -> anyhow::Result<T> {
    let req = match admin_token {
        Some(t) => req.header("X-Admin-Token", t),
        None => req,
    };
    let resp = req.send().await?;
    let status = resp.status();
    if !status.is_success() {
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        match body["error"].as_str() {
            Some(e) => anyhow::bail!("{e}"),
            None => anyhow::bail!("the server answered {status}; it may be older than the CDN"),
        }
    }
    Ok(resp.json().await?)
}

fn budget_set(s: &CdnBudgetSet) -> anyhow::Result<Vec<String>> {
    if let Some(p) = &s.problem {
        // An exit code: whoever raises it during a launch must not take this for done.
        anyhow::bail!(
            "the budget is recorded as {}, but isn't in force yet: {p}. jkbase tries again every \
             few minutes; run this again to try now",
            b(s.budget_bytes)
        );
    }
    Ok(vec![format!(
        "Budget: {} a month, in force now. Used this month: {}.",
        b(s.budget_bytes),
        b(s.used_bytes)
    )])
}

fn month(m: &CdnMonth) -> String {
    let least = if m.incomplete {
        "at least (a record of it can't be read) "
    } else {
        ""
    };
    format!(
        "{least}{} delivered, {} fetched from jkbase, about {}",
        b(m.delivered_bytes),
        b(m.origin_bytes),
        usd(m.cost_micro_usd)
    )
}

fn show(s: &CdnSummary, now: u64) -> Vec<String> {
    let state = match s.state {
        CdnState::Off if !s.offered => "not offered by this server",
        CdnState::Off => "off",
        CdnState::SettingUp if s.hostname.is_none() => {
            "being set up; files come from jkbase meanwhile"
        }
        CdnState::SettingUp => "being set up",
        CdnState::On => "on",
        CdnState::OverBudget => "STOPPED: the month's budget is used up",
        CdnState::Stopped => "STOPPED by the CDN provider: contact the platform operator",
        CdnState::SwitchingOff => "being switched off",
    };
    let mut out = vec![format!("CDN for '{}': {state}", s.project_id)];
    if let Some(w) = &s.waiting_for {
        out.push(format!("  Waiting for:  {w}"));
    }
    if let Some(h) = &s.hostname {
        out.push(format!("  Address:      {h}"));
    }
    let used = s.this_month.used_bytes();
    if s.budget_bytes == 0 {
        out.push("  Budget:       none; the platform operator sets one".into());
    } else {
        let percent = u128::from(used) * 100 / u128::from(s.budget_bytes);
        out.push(format!(
            "  Budget:       {} of {} used in {} ({percent}%)",
            b(used),
            b(s.budget_bytes),
            s.this_month.month
        ));
        if reached(used, s.budget_bytes, 50) && !reached(used, s.budget_bytes, 100) {
            out.push(
                "                At 100% files on the CDN stop being served until it is raised or \
                 the month ends."
                    .into(),
            );
        }
    }
    match &s.pace {
        Some(CdnPace::Measured {
            bytes_per_hour,
            ends_unix,
            as_of_unix,
        }) => {
            let ends = match ends_unix {
                Some(t) => format!("the budget ends in {}", span(t.saturating_sub(now))),
                None => "the budget lasts the month".into(),
            };
            let ago = span(now.saturating_sub(*as_of_unix));
            let speed = b(*bytes_per_hour);
            out.push(format!(
                "  Speed:        {speed} an hour, {ago} ago: at that, {ends}"
            ));
        }
        Some(CdnPace::NoFreshFigures { .. }) => out.push(
            "  Speed:        no fresh figures from the provider; that doesn't mean no traffic"
                .into(),
        ),
        None => {}
    }
    out.push(format!("  This month:   {}", month(&s.this_month)));
    for m in s.earlier.iter().take(12) {
        out.push(format!("  {}:      {}", m.month, month(m)));
    }
    for n in s.notices.iter().take(5) {
        out.push(format!("  Warning:      {}", n.text()));
    }
    if s.state != CdnState::Off {
        out.push(match s.usage_read_unix {
            Some(t) => format!(
                "  Figures read {} ago. {}",
                span(now.saturating_sub(t)),
                s.late
            ),
            None => format!("  No figures read yet. {}", s.late),
        });
    }
    out
}

fn pool(p: &CdnPool) -> Vec<String> {
    let mut out = vec![format!("{} of {} zones free", p.free, p.zones.len())];
    if p.held_since_unix.is_some() {
        out.push(
            "HELD: the control store was restored from a copy, and nothing is opened, given out or \
             let go. Go through docs/cdn-operations.md, \"After restoring the control store\", \
             then `jkbase cdn resume`"
                .into(),
        );
    }
    if let Some(why) = &p.mark_problem {
        out.push(format!(
            "HELD: the server can't write its mark beside the control store, and gives out nothing \
             new until it can: {why}"
        ));
    }
    for z in &p.zones {
        let of = z.project_id.as_deref().unwrap_or("-");
        let note = z.note.as_deref().unwrap_or_default();
        let line = format!("  {:<12} {:<9} {of}  {note}", z.zone_id, z.state);
        out.push(line.trim_end().into());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_common::cdn::{CdnNotice, GB, LATE, PRICING};

    const NOW: u64 = 1_790_000_000;

    fn summary(used_gb: u64) -> CdnSummary {
        CdnSummary {
            project_id: "game".into(),
            offered: true,
            state: CdnState::On,
            waiting_for: None,
            hostname: Some("game.files.example.com".into()),
            budget_bytes: 2000 * GB,
            this_month: CdnMonth {
                month: "2026-12".into(),
                delivered_bytes: used_gb * GB,
                ..Default::default()
            },
            usage_read_unix: Some(NOW - 300),
            pace: Some(CdnPace::Measured {
                bytes_per_hour: 100 * GB,
                as_of_unix: NOW - 600,
                ends_unix: Some(NOW + 4 * 3600),
            }),
            late: LATE.into(),
            earlier: vec![],
            notices: vec![CdnNotice {
                at_unix: 1,
                month: "2026-12".into(),
                percent: 80,
                used_bytes: used_gb * GB,
                budget_bytes: 2000 * GB,
                hours_left: None,
                figures_unix: Some(1),
            }],
            pricing: PRICING,
        }
    }

    #[test]
    fn an_owner_sees_the_use_the_warnings_and_what_happens_at_the_end() {
        let text = show(&summary(1600), NOW).join("\n");
        assert!(
            text.contains("1.60 TB of 2.00 TB used in 2026-12 (80%)"),
            "{text}"
        );
        assert!(text.contains("80% of the CDN budget"), "{text}");
        assert!(text.contains("stop being served"), "{text}");
        assert!(text.contains("100.00 GB an hour, 10 minutes ago"), "{text}");
        assert!(text.contains("ends in 4h 0m"), "{text}");
        assert!(
            text.contains("read 5 minutes ago") && text.contains("billed"),
            "{text}"
        );
        let mut s = summary(0);
        s.pace = Some(CdnPace::NoFreshFigures { since_unix: None });
        assert!(show(&s, NOW).join("\n").contains("doesn't mean no traffic"));
        (s.budget_bytes, s.offered, s.state) = (0, false, CdnState::Off);
        s.notices.clear();
        let text = show(&s, NOW).join("\n");
        assert!(
            text.contains("not offered") && text.contains("operator sets"),
            "{text}"
        );
    }

    #[test]
    fn a_budget_not_in_force_is_an_error() {
        let mut s = CdnBudgetSet {
            budget_bytes: 5000 * GB,
            used_bytes: GB,
            in_force: true,
            problem: None,
        };
        assert!(budget_set(&s).unwrap()[0].contains("5.00 TB"));
        (s.in_force, s.problem) = (false, Some("no answer".into()));
        assert!(
            budget_set(&s)
                .unwrap_err()
                .to_string()
                .contains("isn't in force")
        );
    }
}
