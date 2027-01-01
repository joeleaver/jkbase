//! `jkbase earlier-vms`, for the platform's operator: which VMs and snapshots an earlier release left, one
//! of them replaced now, or a project's put off (docs/vm-launch-operations.md).

use clap::{Args, Subcommand};
use jkbase_common::earlier_vms::{DEFERRAL_MAX_DAYS, DeferEarlier, EarlierDeferred, EarlierVms};

#[derive(Args)]
pub struct EarlierVmsArgs {
    #[command(subcommand)]
    command: Option<EarlierVmsCommand>,
    /// Print the server's JSON
    #[arg(long, global = true)]
    json: bool,
    /// Platform admin token
    #[arg(
        long,
        global = true,
        env = "JKBASE_ADMIN_TOKEN",
        hide_env_values = true,
        default_value = ""
    )]
    admin_token: String,
    /// Platform API URL
    #[arg(long, global = true, default_value = "https://api.jkbase.app")]
    api: String,
}

#[derive(Subcommand)]
enum EarlierVmsCommand {
    /// Show the VMs and snapshots that are left, and what is deferred (the default)
    List,
    /// Replace one VM now: it is flushed, stopped and started again, busy or not
    Move {
        /// As the list names it
        vm: String,
    },
    /// Leave a project's VMs alone for some days from now, idle or not. Again to renew it
    Defer {
        project: String,
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=DEFERRAL_MAX_DAYS as i64))]
        days: u32,
    },
    /// End a project's deferral
    Undefer { project: String },
}

pub(super) async fn run_earlier_vms(args: EarlierVmsArgs) -> anyhow::Result<()> {
    let EarlierVmsArgs {
        command,
        json,
        admin_token,
        api,
    } = args;
    // The routes are behind the login as well as the admin token.
    let client = super::auth_client()?;
    let base = format!("{api}/earlier-vms");
    let deferral = |project: &str| format!("{base}/deferrals/{project}");
    let command = command.unwrap_or(EarlierVmsCommand::List);
    let req = match &command {
        EarlierVmsCommand::List => client.get(&base),
        EarlierVmsCommand::Move { vm } => client.post(format!("{base}/{vm}/move")),
        EarlierVmsCommand::Defer { project, days } => client
            .put(deferral(project))
            .json(&DeferEarlier { days: *days }),
        EarlierVmsCommand::Undefer { project } => client.delete(deferral(project)),
    };
    let resp = req.header("X-Admin-Token", admin_token).send().await?;
    let status = resp.status();
    let body = resp.bytes().await?;
    if !status.is_success() {
        let said: serde_json::Value = serde_json::from_slice(&body).unwrap_or_default();
        match said["error"].as_str() {
            Some(e) => anyhow::bail!("{e}"),
            None => anyhow::bail!(
                "the server answered {status}: not the admin token, or it is another release"
            ),
        }
    }
    if json {
        println!("{}", super::backup::ascii_json(&body)?);
        return Ok(());
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    match command {
        EarlierVmsCommand::List => {
            for line in render(&serde_json::from_slice(&body)?, now) {
                println!("{line}");
            }
        }
        EarlierVmsCommand::Move { vm } => println!("{vm} is replaced and runs."),
        EarlierVmsCommand::Defer { .. } => {
            let set: EarlierDeferred = serde_json::from_slice(&body)?;
            println!("{}", deferred(&set, now));
        }
        EarlierVmsCommand::Undefer { project } => println!("{project} is no longer deferred."),
    }
    Ok(())
}

/// A time to come, or that it has.
fn until(t: u64, now: u64) -> String {
    match t.saturating_sub(now) {
        0 => "now".into(),
        s if s < 2 * 3_600 => format!("in {} min", s.div_ceil(60)),
        s if s < 2 * 86_400 => format!("in {} h", s / 3_600),
        s => format!("in {} days", s / 86_400),
    }
}

fn deferred(d: &EarlierDeferred, now: u64) -> String {
    match d.until_unix {
        Some(t) => format!("{} is deferred; that ends {}.", d.project, until(t, now)),
        None => format!(
            "{} has a deferral that can't be read. It holds until you end it or set it anew.",
            d.project
        ),
    }
}

fn render(all: &EarlierVms, now: u64) -> Vec<String> {
    use super::backup::ago;
    let mut out = vec![match (all.switch_on, all.end_unix) {
        (true, _) => "The server runs with --earlier-launch: nothing is replaced.".into(),
        (_, Some(end)) => format!("All are replaced by the end, {}.", until(end, now)),
        (_, None) => {
            "Since when they are replaced can't be read, so none is: see the server's log.".into()
        }
    }];
    out.push(format!(
        "VMs: {}. Snapshots: {}. Snapshots of any release with an unconfirmed flush: {}.",
        all.vms.len(),
        all.snapshots.len(),
        all.unconfirmed_snapshots.len()
    ));
    if all.unreadable_snapshots > 0 {
        out.push(format!(
            "{} more snapshots can't be read.",
            all.unreadable_snapshots
        ));
    }
    for v in &all.vms {
        let since = v.running_since_unix;
        out.push(format!(
            "  {} ({} of {}): {}, started {}, unconfirmed flushes {}, replaced {}",
            v.vm,
            v.role,
            v.project,
            if v.busy { "busy" } else { "idle" },
            since.map_or("at an unknown time".into(), |t| ago(t, now)),
            v.flush_tries,
            v.end_unix
                .map_or("at an unknown time".into(), |t| until(t, now)),
        ));
        out.extend(v.let_be.iter().map(|why| format!("    not now: {why}")));
    }
    out.extend(all.snapshots.iter().map(|s| {
        let taken = ago(s.taken_unix, now);
        format!(
            "  snapshot of {} ({} of {}), taken {taken}",
            s.vm, s.role, s.project
        )
    }));
    let unconfirmed = all.unconfirmed_snapshots.iter();
    out.extend(unconfirmed.map(|vm| format!("  snapshot of {vm}: flush unconfirmed")));
    out.extend(all.deferrals.iter().map(|d| deferred(d, now)));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use jkbase_common::earlier_vms::EarlierVm;

    #[test]
    fn the_list_says_who_is_left_and_why() {
        let now = 1_000_000;
        let all = EarlierVms {
            since_unix: Some(now),
            end_unix: Some(now + 3 * 86_400),
            vms: vec![EarlierVm {
                vm: "a.db".into(),
                project: "a".into(),
                role: "database".into(),
                running_since_unix: Some(now - 7_200),
                busy: true,
                flush_tries: 2,
                end_unix: Some(now + 5_400),
                let_be: Some("because".into()),
            }],
            deferrals: vec![EarlierDeferred {
                project: "a".into(),
                until_unix: None,
            }],
            ..EarlierVms::default()
        };
        let said = render(&all, now);
        assert_eq!(said[0], "All are replaced by the end, in 3 days.");
        assert_eq!(
            said[2],
            "  a.db (database of a): busy, started 2 hours ago, unconfirmed flushes 2, replaced in 90 min"
        );
        assert_eq!(said[3], "    not now: because");
        assert!(said[4].contains("can't be read"), "{said:?}");
        let on = EarlierVms {
            switch_on: true,
            ..all
        };
        assert!(render(&on, now)[0].contains("--earlier-launch"));
    }
}
