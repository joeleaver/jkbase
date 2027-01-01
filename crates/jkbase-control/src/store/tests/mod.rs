use super::*;
use crate::jose::{self, Claims, VerifyOptions};

mod access_keys;
mod access_map;
mod api_tokens;
mod auth_keys;
mod backup_catalogue;
mod backup_ledger;
mod backup_replaced;
mod backup_take_back;
mod backup_verdict;
mod bandwidth_block;
mod catalogue_read;
mod copy_check;
mod copy_presence;
mod data_keys;
mod db_access;
mod db_backups;
mod db_incarnation;
mod db_restores;
mod deployments;
mod disk_backup;
mod mail_disk_copy;
mod disk_billed;
mod domain_claims;
mod domains;
mod earlier_vms;
mod hosts;
mod l4_ports;
mod mail;
mod mail_address;
mod mail_approval;
mod mail_copies;
mod mail_domain_sweep;
mod mail_events;
mod mail_gateway;
mod mail_inbound;
mod mail_inbound_gate;
mod mail_key_sender;
mod mail_marketing;
mod mail_marketing_load;
mod mail_letter_ids;
mod mail_letter_notice_loop;
mod mail_letter_notices;
mod mail_letters;
mod mail_personal;
mod mail_personal_events;
mod mail_platform_domain;
mod mail_queued;
mod mail_send;
mod mailbox_deletion;
mod mailbox_deliver;
mod mailbox_export;
mod mailbox_held;
mod mailbox_waits;
mod mailbox_beside_app;
mod mailbox_edge;
mod mailbox_names;
mod mailbox_off;
mod mailbox_passwords;
mod mailbox_rcpt;
mod mailbox_use;
mod mailbox_restore;
mod mailbox_restore_steps;
mod mailbox_upgrade;
mod mailbox_vm;
mod mailboxes;
mod needs;
mod new_host;
mod priority;
mod project_limit;
mod project_owners;
mod projects;
mod quota;
mod remote_delete_queue;
mod schedules;
mod secrets;
mod served_deployments;
mod slow_ledger;
mod slow_set;
mod snapshot;
mod token_replace;
mod usage;
mod usage_round;
mod vm_slots;

fn tmp_db() -> (Store, std::path::PathBuf) {
    // A counter too: two tests starting in the same nanosecond would share a file and its lock.
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "jkbase-store-test-{}-{nanos}-{n}.redb",
        std::process::id()
    ));
    (Store::open(&path).unwrap(), path)
}

fn meta(project: &str, version: u64) -> DeploymentMeta {
    DeploymentMeta {
        project_id: project.to_string(),
        version,
        created_at: version, // arbitrary but ordered
        layer_digests: Vec::new(),
    }
}

fn auth_claims(project: &str, now: u64) -> Claims {
    Claims {
        iss: format!("https://auth.jkbase.app/v1/projects/{project}"),
        sub: "end-user-1".into(),
        aud: project.into(),
        iat: now,
        exp: now + 3600,
        jti: "jti".into(),
        claims: None,
    }
}

fn domain(host: &str, project: &str, tenant: &str, status: DomainStatus) -> DomainRecord {
    DomainRecord {
        host: host.to_string(),
        project_id: project.to_string(),
        tenant_id: tenant.to_string(),
        site: None,
        kind: if host.contains('.') {
            DomainKind::Custom
        } else {
            DomainKind::Subdomain
        },
        status,
        token: "tok".to_string(),
        created_at: 0,
        acme_delegation: None,
    }
}

fn wildcard(host: &str, project: &str, tenant: &str, status: DomainStatus) -> DomainRecord {
    DomainRecord {
        kind: DomainKind::Wildcard,
        acme_delegation: Some("0123456789abcdef0123456789abcdef".into()),
        ..domain(host, project, tenant, status)
    }
}

fn project(store: &Store, id: &str, tenant: &str) {
    store
        .create_project(&Project {
            id: id.into(),
            name: id.into(),
            tenant_id: Some(tenant.into()),
            current_version: None,
            state: ProjectState::Stopped,
            vm_ip: None,
            domains: vec![],
            generation: None,
        })
        .unwrap();
}
