//! How many projects an account may have, and how fast accounts may be made.

use super::*;
use crate::auth::NewApiToken;

fn new_project(id: &str, tenant: Option<&str>) -> Project {
    Project {
        id: id.to_string(),
        name: id.to_string(),
        tenant_id: tenant.map(str::to_string),
        current_version: None,
        vm_ip: None,
        state: ProjectState::Stopped,
        domains: Vec::new(),
        generation: None,
    }
}

fn store() -> (Store, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (Store::open(&dir.path().join("c.redb")).unwrap(), dir)
}

fn set_max(s: &Store, tenant: &str, projects_max: u32) {
    s.update_tenant_quota(tenant, |q| TenantQuotaLimits { projects_max, ..q })
        .unwrap();
}

/// Create `{tenant}-{n}` for each of `ns`.
fn fill(s: &Store, tenant: &str, ns: std::ops::Range<u32>) {
    for n in ns {
        s.create_project(&new_project(&format!("{tenant}-{n}"), Some(tenant)))
            .unwrap();
    }
}

fn refused(s: &Store, id: &str, tenant: &str) -> ProjectUse {
    let e = s
        .create_project(&new_project(id, Some(tenant)))
        .unwrap_err();
    assert!(s.get_project(id).unwrap().is_none(), "nothing written");
    e.downcast_ref::<ProjectLimitReached>()
        .expect("the limit")
        .used
}

#[test]
fn the_twenty_first_project_is_refused_and_others_are_not_counted() {
    let (s, _d) = store();
    fill(&s, "t", 0..20);
    let used = refused(&s, "more", "t");
    assert_eq!((used.count, used.deleting, used.max), (20, 0, 20));
    fill(&s, "u", 0..1);
    s.create_project(&new_project("nobodys", None)).unwrap();
    // A taken name says so, limit or not.
    let taken = s
        .create_project(&new_project("t-0", Some("t")))
        .unwrap_err();
    assert!(is_project_exists(&taken));
}

#[test]
fn a_project_counts_until_its_delete_is_done() {
    let (s, _d) = store();
    fill(&s, "t", 0..20);
    s.tombstone_project("t-3").unwrap().unwrap();
    let used = refused(&s, "more", "t");
    assert_eq!((used.count, used.deleting), (20, 1));
    assert!(s.clear_project_tombstone("t-3").unwrap());
    s.create_project(&new_project("more", Some("t"))).unwrap();
}

#[test]
fn an_admins_limit_holds_both_ways() {
    let (s, _d) = store();
    set_max(&s, "t", 0);
    assert_eq!(refused(&s, "more", "t").max, 0);
    set_max(&s, "t", 22);
    fill(&s, "t", 0..22);
    assert_eq!(refused(&s, "more", "t").max, 22);
    set_max(&s, "t", 1);
    assert_eq!(refused(&s, "more", "t").count, 22);
}

#[test]
fn an_account_over_the_limit_keeps_deploying_and_waking() {
    let (s, _d) = store();
    set_max(&s, "t", 26);
    fill(&s, "t", 0..26);
    assert!(s.remove_tenant_quota("t").unwrap());
    assert_eq!(refused(&s, "more", "t").count, 26);

    let slot = |n: u8| {
        (
            format!("tap{n}"),
            format!("172.16.0.{n}"),
            format!("AA:FC:00:00:00:{n:02X}"),
        )
    };
    for n in 0..26 {
        let id = format!("t-{n}");
        // The first deploy, which takes the VM its slot, and what a wake and a restart write.
        assert!(s.allocate_vm(&id, "h", &slot).unwrap().1);
        let mut p = s.get_project(&id).unwrap().unwrap();
        for state in [
            ProjectState::Active,
            ProjectState::Hibernated,
            ProjectState::Active,
        ] {
            p.state = state;
            p.current_version = Some(1);
            s.update_project(&p).unwrap();
        }
        assert!(
            !s.allocate_vm(&id, "h", &slot).unwrap().1,
            "its own slot again"
        );
    }
}

#[test]
fn creations_at_once_dont_pass_the_limit() {
    let (s, _d) = store();
    fill(&s, "t", 0..18);
    let made: usize = std::thread::scope(|scope| {
        let tries: Vec<_> = (0..8)
            .map(|n| {
                let s = &s;
                scope.spawn(move || {
                    s.create_project(&new_project(&format!("at-once-{n}"), Some("t")))
                })
            })
            .collect();
        tries
            .into_iter()
            .map(|t| usize::from(t.join().unwrap().is_ok()))
            .sum()
    });
    assert_eq!(made, 2);
    assert_eq!(s.project_use("t").unwrap().count, 20);
}

#[test]
fn setting_one_limit_leaves_the_others_to_the_default() {
    let (s, _d) = store();
    // A row from before the limit on projects reads as the default.
    let old: TenantQuotaLimits =
        serde_json::from_str(r#"{"warm_vm_max":40,"warm_relay_max":500}"#).unwrap();
    assert_eq!(old.projects_max, DEFAULT_TENANT_QUOTA.projects_max);

    set_max(&s, "t", 30);
    let txn = s.db.begin_read().unwrap();
    let table = txn.open_table(TENANT_QUOTAS).unwrap();
    let row = table.get("t").unwrap().unwrap();
    assert_eq!(row.value(), br#"{"projects_max":30}"#);
}

fn sign_up(s: &Store, n: u64, created_at: u64, pace: Option<SignupPace>) -> Result<()> {
    let id = format!("t{n}");
    let tenant = Tenant {
        id: id.clone(),
        email: format!("{id}@example.com"),
        password_hash: None,
        created_at,
    };
    let token = ApiToken {
        id: format!("k{n}"),
        tenant_id: id,
        name: "default".into(),
        token_hash: "-".into(),
        created_at,
    };
    let raw = format!("raw{n}");
    s.sign_up(&tenant, &NewApiToken { raw, token }, pace)
}

fn why(r: Result<()>) -> SignupRefused {
    r.unwrap_err().downcast::<SignupRefused>().unwrap()
}

#[test]
fn new_accounts_are_paced_by_those_made_before() {
    const T: u64 = 1_800_000_000;
    let pace = Some(SignupPace {
        per_hour: 2,
        per_day: 3,
    });
    let (s, _d) = store();
    sign_up(&s, 0, T, pace).unwrap();
    sign_up(&s, 1, T + 60, pace).unwrap();
    let hour = why(sign_up(&s, 2, T + 100, pace));
    assert_eq!(hour, SignupRefused::TooMany { wait_secs: 3500 });
    assert_eq!(s.list_tenants().unwrap().len(), 2, "nothing written");
    sign_up(&s, 2, T + 3600, pace).unwrap();
    let day = why(sign_up(&s, 3, T + 7300, pace));
    assert_eq!(
        day,
        SignupRefused::TooMany {
            wait_secs: 86400 - 7300
        }
    );
    sign_up(&s, 3, T + 86400, pace).unwrap();
    // The first account of a platform isn't paced.
    sign_up(&s, 4, T + 86400, None).unwrap();
}

#[test]
fn an_email_gets_one_account() {
    let (s, _d) = store();
    sign_up(&s, 0, 1, None).unwrap();
    assert_eq!(why(sign_up(&s, 0, 2, None)), SignupRefused::EmailTaken);
    assert_eq!(s.get_tenant("t0").unwrap().unwrap().created_at, 1);
}
