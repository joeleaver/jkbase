//! Fixtures other crates' tests build a mail sender from (the `test-support` feature; never in a
//! binary). One copy, so the edge's e2e tests and the on-box VM proofs set a sender up alike.

use jkbase_backup::ItemId;
use jkbase_common::mail_edge::Stream;
use jkbase_common::storage::StorageInUse;

use super::backup_catalogue::read_item;
use super::*;
use crate::mail::dkim::{DkimKey, Selector};

/// A needs file for this thread's test, gone with it.
struct NeedsDir(&'static Path);

impl NeedsDir {
    fn new() -> Self {
        static NTH: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let nth = NTH.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = format!("jkbase-test-needs-{}-{nth}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        Self(Box::leak(dir.join(NEEDS_FILE).into_boxed_path()))
    }
}

impl Drop for NeedsDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.0.parent().unwrap());
    }
}

/// `tenant_id` changing its mailboxes, without the operator's token. It may make the first one.
pub fn by(tenant_id: &str) -> By<'_> {
    By {
        tenant_id,
        platform_domain: "jkbase.app",
        operator: false,
        first: Some(NEEDS_DIR.with(|d| d.0)),
    }
}

thread_local! {
    static NEEDS_DIR: NeedsDir = NeedsDir::new();
}

/// Project `p` of tenant `t` with a verified mail domain `host` and a mail key; approved and
/// provisioned for the transactional stream only if `approve`. Returns the key secret.
pub fn mail_sender(store: &Store, p: &str, t: &str, host: &str, approve: bool, now: u64) -> String {
    if store.get_project(p).unwrap().is_none() {
        store
            .create_project(&Project {
                id: p.into(),
                name: p.into(),
                tenant_id: Some(t.into()),
                current_version: None,
                state: ProjectState::Stopped,
                vm_ip: None,
                domains: vec![],
                generation: None,
            })
            .unwrap();
    }
    assert!(
        store
            .claim_domain(&DomainRecord {
                host: host.into(),
                project_id: p.into(),
                tenant_id: t.into(),
                site: None,
                kind: DomainKind::Custom,
                status: DomainStatus::Active,
                token: "tok".into(),
                created_at: 0,
                acme_delegation: None,
            })
            .unwrap()
    );
    store.approve_mail(p, "", now).unwrap();
    let md = match store.add_mail_domain(host, p, t, now).unwrap() {
        MailDomainAdd::Added(md) => md,
        _ => panic!("add mail domain"),
    };
    let dkim = DkimKey {
        selector: Selector::Jk1,
        private_pkcs8_b64: "priv".into(),
        public_spki_b64: "pub".into(),
        created_unix: 1,
    };
    assert_eq!(
        store.verify_mail_domain(&md, dkim, now).unwrap(),
        MailDomainWrite::Done
    );
    if approve {
        assert_eq!(
            store.request_mail_outbound(p, t, "receipts", now).unwrap(),
            OutboundWrite::Done
        );
        let _ = store.approve_mail_outbound(p, now).unwrap();
        let o = store.get_mail_outbound(p).unwrap().unwrap();
        let mut prov = store
            .get_mail_provisioned(&o.mail_id)
            .unwrap()
            .unwrap_or_default();
        prov.mail_id = o.mail_id.clone();
        prov.project_id = p.into();
        prov.streams = vec![Stream::Transactional];
        prov.provider_paused.insert(Stream::Transactional, false);
        prov.identities.insert(
            host.into(),
            ProvisionedIdentity {
                dom_id: md.dom_id.clone(),
                selector: Selector::Jk1,
                public_spki_b64: "pub".into(),
                changed_unix: None,
            },
        );
        store.put_mail_provisioned(&prov).unwrap();
    }
    match store.create_mail_key(p, t, "k").unwrap() {
        MailKeyCreate::Created(_, secret) => secret,
        _ => panic!("mail key"),
    }
}

/// Store `bytes` as the raw mail domain row `domain` / DKIM state `dom_id`: a row this binary can't
/// decode (corruption, or a shape a newer binary wrote), for the tests that every sweep skips it.
pub fn put_raw_mail_rows(store: &Store, domain: &str, dom_id: &str, bytes: &[u8]) {
    let txn = store.db.begin_write().unwrap();
    txn.open_table(MAIL_DOMAINS)
        .unwrap()
        .insert(domain, bytes)
        .unwrap();
    txn.open_table(MAIL_DKIM_KEYS)
        .unwrap()
        .insert(dom_id, bytes)
        .unwrap();
    txn.commit().unwrap();
}

/// Make a table only a newer server knows, with a row in it.
pub fn put_unknown_table(store: &Store, name: &str) {
    let txn = store.db.begin_write().unwrap();
    let def = TableDefinition::<&str, &[u8]>::new(name);
    let mut t = txn.open_table(def).unwrap();
    t.insert("k", &b"v"[..]).unwrap();
    drop(t);
    txn.commit().unwrap();
}

/// Store `bytes` as the raw allocation of the VM `vm_id`, for tests of one that can't be read.
pub fn put_raw_vm_allocation(store: &Store, vm_id: &str, bytes: &[u8]) {
    let txn = store.db.begin_write().unwrap();
    txn.open_table(VM_ALLOCATIONS)
        .unwrap()
        .insert(vm_id, bytes)
        .unwrap();
    txn.commit().unwrap();
}

/// Put `item` in the retire-note queue whatever the catalogue says of it: a damaged entry, for
/// tests that one can't hold up the rest.
pub fn queue_retire_note_raw(store: &Store, item: &jkbase_backup::ItemId) {
    let txn = store.db.begin_write().unwrap();
    txn.open_table(BACKUP_RETIRE_PENDING)
        .unwrap()
        .insert(item.to_hex().as_str(), &[][..])
        .unwrap();
    txn.commit().unwrap();
}

/// Change the row of `item` as only a fault, another server or the clock would have.
pub fn edit_backup_item(store: &Store, item: &ItemId, edit: impl FnOnce(&mut BackupItem)) {
    edit_row(store, BACKUP_ITEMS, &item.to_hex(), edit);
}

/// As [`edit_backup_item`], the copy of `item` whose record is `record`.
pub fn edit_backup_copy(
    store: &Store,
    item: &ItemId,
    record: &str,
    edit: impl FnOnce(&mut BackupCopy),
) {
    let copies = store.list_backup_copies(item).unwrap();
    let c = copies.iter().find(|c| c.record.name == record).unwrap();
    let key = format!("{item}:{:020}:{record}", c.taken_unix);
    edit_row(store, BACKUP_COPIES, &key, edit);
}

/// A day goes by for what counts against the copies a day, of every item: all of it was sent
/// a day and a second earlier, as what was sent just a day ago still counts. An upload
/// that never became a copy is among it, so nobody waits for that one's end any more.
pub fn copies_sent_a_day_earlier(store: &Store) {
    let txn = store.db.begin_write().unwrap();
    {
        let mut table = txn.open_table(BACKUP_COPIES_SENT).unwrap();
        let mut keys = Vec::new();
        for row in table.iter().unwrap() {
            keys.push(row.unwrap().0.value().to_string());
        }
        for key in keys {
            let mut parts = key.splitn(3, ':');
            let mut part = || parts.next().unwrap();
            let (item, unix, name) = (part(), part().parse::<u64>().unwrap(), part());
            table.remove(key.as_str()).unwrap();
            let earlier = format!("{item}:{:020}:{name}", unix - 86_401);
            table.insert(earlier.as_str(), &[][..]).unwrap();
        }
    }
    txn.commit().unwrap();
}

/// Make the row of `item` these bytes, as a fault or a newer server would.
pub fn plant_item_row(store: &Store, item: &ItemId, row: &[u8]) {
    plant(store, BACKUP_ITEMS, &item.to_hex(), Some(row));
}

/// The row of `item` as it is, for [`plant_item_row`] to put back.
pub fn raw_item_row(store: &Store, item: &ItemId) -> Vec<u8> {
    let txn = store.db.begin_read().unwrap();
    let items = txn.open_table(BACKUP_ITEMS).unwrap();
    items
        .get(item.to_hex().as_str())
        .unwrap()
        .unwrap()
        .value()
        .to_vec()
}

/// A row that can't be read, of each kind an item has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BadRow {
    Item,
    Copy,
    Upload,
}

impl BadRow {
    pub const ALL: [Self; 3] = [Self::Item, Self::Copy, Self::Upload];

    /// Plant one of `item`'s, as of now. It still says what it is of, as a newer server's would. What
    /// comes back makes all as it was.
    pub fn plant(self, store: &Store, item: &ItemId) -> impl FnOnce() + use<> {
        let now = backup_catalogue::now_unix();
        let (table, key, row) = match self {
            Self::Item => {
                let mut row: serde_json::Value =
                    serde_json::from_slice(&raw_item_row(store, item)).unwrap();
                row["created_unix"] = "of another kind".into();
                (BACKUP_ITEMS, item.to_hex(), row.to_string().into_bytes())
            }
            Self::Copy => {
                let key = format!("{item}:{now:020}:r/planted");
                (BACKUP_COPIES, key, b"{".to_vec())
            }
            // Its key says no time.
            Self::Upload => {
                let key = format!("{item}:{:020}x:o/planted", now - 1);
                (BACKUP_COPIES_SENT, key, Vec::new())
            }
        };
        let was = plant(store, table, &key, Some(&row));
        let store = store.clone();
        move || {
            plant(&store, table, &key, was.as_deref());
        }
    }
}

/// Make the row of the project `id` these bytes.
pub fn plant_project_row(store: &Store, id: &str, row: &[u8]) {
    plant(store, PROJECTS, id, Some(row));
}

/// Without `row` it goes. What was there.
fn plant(
    store: &Store,
    table: TableDefinition<&str, &[u8]>,
    key: &str,
    row: Option<&[u8]>,
) -> Option<Vec<u8>> {
    let txn = store.db.begin_write().unwrap();
    let was = {
        let mut table = txn.open_table(table).unwrap();
        let was = match row {
            Some(row) => table.insert(key, row).unwrap(),
            None => table.remove(key).unwrap(),
        };
        was.map(|w| w.value().to_vec())
    };
    txn.commit().unwrap();
    was
}

/// As [`edit_backup_item`], the mailboxes' row of `project`.
pub fn edit_mailbox_plane(store: &Store, project: &str, edit: impl FnOnce(&mut MailboxPlane)) {
    edit_row(store, MAILBOX_PLANE, project, edit);
}

/// Store `bytes` as the raw row of `project`'s mailboxes, for tests of one that can't be read.
pub fn put_raw_mailbox_plane(store: &Store, project: &str, bytes: &[u8]) {
    plant(store, MAILBOX_PLANE, project, Some(bytes));
}

/// The same of the mailbox `address` of the plane `mbx_id`.
pub fn put_raw_mailbox(store: &Store, mbx_id: &str, address: &str, bytes: &[u8]) {
    plant(
        store,
        MAILBOXES,
        &format!("{mbx_id}|{address}"),
        Some(bytes),
    );
}

/// The same of the backup item `item`.
pub fn put_raw_backup_item(store: &Store, item: &ItemId, bytes: &[u8]) {
    plant(store, BACKUP_ITEMS, &item.to_hex(), Some(bytes));
}

fn edit_row<T: Serialize + serde::de::DeserializeOwned>(
    store: &Store,
    table: TableDefinition<&str, &[u8]>,
    key: &str,
    edit: impl FnOnce(&mut T),
) {
    let txn = store.db.begin_write().unwrap();
    {
        let mut table = txn.open_table(table).unwrap();
        let mut row: T = serde_json::from_slice(table.get(key).unwrap().unwrap().value()).unwrap();
        edit(&mut row);
        let v = serde_json::to_vec(&row).unwrap();
        table.insert(key, v.as_slice()).unwrap();
    }
    txn.commit().unwrap();
}

/// The project's mail plane without its management secret.
pub fn drop_mail_secret(store: &Store, project_id: &str) {
    let txn = store.db.begin_write().unwrap();
    {
        let mut t = txn.open_table(MAILBOX_PLANE).unwrap();
        let mut row: serde_json::Value = {
            let row = t.get(project_id).unwrap().unwrap();
            serde_json::from_slice(row.value()).unwrap()
        };
        let secret = row.as_object_mut().unwrap().remove("management_secret");
        assert!(secret.is_some_and(|s| s.is_string()));
        let bytes = serde_json::to_vec(&row).unwrap();
        t.insert(project_id, bytes.as_slice()).unwrap();
    }
    txn.commit().unwrap();
}

impl Store {
    /// [`Self::enable_mailboxes_by`] an operator, as before the platform's first mailbox.
    pub fn enable_mailboxes(
        &self,
        project_id: &str,
        tenant_id: &str,
        budget_mib: u64,
        now: u64,
    ) -> Result<PlaneEnable> {
        self.enable_mailboxes_by(project_id, tenant_id, true, budget_mib, now)
    }

    /// Mark `item` as only noted, or not: a copy of one that is can't be recorded, which is how a
    /// test fails that write alone.
    pub fn set_backup_item_noted(&self, item: &ItemId, noted: bool) -> Result<()> {
        let txn = self.db.begin_write()?;
        {
            let mut items = txn.open_table(BACKUP_ITEMS)?;
            let mut row = read_item(&items, item)?.context("no such item")?;
            row.noted = noted;
            items.insert(item.to_hex().as_str(), serde_json::to_vec(&row)?.as_slice())?;
        }
        txn.commit()?;
        Ok(())
    }
}

/// A mailbox `address` of project `p`, a [`mail_sender`] of tenant `t`: its mailboxes on, and the
/// `personal` stream there to send on.
pub fn mailbox(store: &Store, p: &str, t: &str, address: &str, now: u64) {
    let _ = store.enable_mailboxes(p, t, 1 << 20, now).unwrap();
    let free = StorageInUse {
        mail_disk: 0,
        elsewhere: 0,
    };
    store
        .add_mailbox(p, by(t), address, None, free, now)
        .unwrap()
        .unwrap();
    let id = store.get_mail_outbound(p).unwrap().unwrap().mail_id;
    let mut prov = store.get_mail_provisioned(&id).unwrap().unwrap();
    prov.streams = Stream::ALL.to_vec();
    prov.provider_paused = Stream::ALL.map(|s| (s, false)).into();
    for domain in prov.identities.keys().cloned().collect::<Vec<_>>() {
        prov.set_personal_ready(&domain, now);
    }
    store.put_mail_provisioned(&prov).unwrap();
}
