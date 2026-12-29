export var API = "https://api.jkbase.app";
export var TOKEN_KEY = "jkbase_token";
export var EMAIL_KEY = "jkbase_email";

export var app = document.getElementById("app");

// --- State ---
export var state = {
  token: localStorage.getItem(TOKEN_KEY) || null,
  email: localStorage.getItem(EMAIL_KEY) || null,
  view: "loading",
  // views: loading, auth, auth-signin, token-reveal, console, account
  projects: [],
  loading: false,
  error: null,
  success: null,
  showNewProjectModal: false,
  deleteConfirm: false,
  deleteMail: null, // the project to delete has mailboxes: {mailboxes: how many, null if unknown}
  revealedToken: null,
  revealedTokenReplaced: null, // this browser's old one: true ended, false ends at the next use, null not replaced
  // project detail
  currentProject: null,
  projectTab: "overview", // overview, hosting, functions, servers, secrets, settings
  projectStatus: null,
  statusLoading: false,
  secrets: [],
  logs: [],
  secretsLoading: false,
  logsLoading: false,
  logsFollow: false,
  logsCursor: 0,
  logsLimit: 200,
  logsErrorsOnly: false,
  showAddSecret: false,
  deleteSecretConfirm: null,
  // account
  accountLoading: false,
  accountError: null,
  accountSuccess: null,
  // sidebar mobile
  sidebarOpen: false,
  // project dropdown
  dropdownOpen: false,
  // domains
  domains: [],
  domainsLoading: false,
  showAddDomain: false,
  domainBusy: null,       // host currently being verified/removed
  domainError: null,      // inline verification error
  // deployments
  deployments: [],
  deploymentsLoading: false,
  rollbackConfirm: null,  // version awaiting rollback confirmation
  rollbackBusy: false,
  restartConfirm: false,  // restart awaiting confirmation
  restartBusy: false,
  // storage / object-store access keys
  accessKeys: [],
  accessKeysLoading: false,
  showCreateAccessKey: false,
  accessKeyBusy: false,
  revealedAccessKey: null,   // { access_key_id, secret_access_key, label } shown ONCE after create
  revokeKeyConfirm: null,     // access_key_id awaiting revoke confirmation
  // storage / object browser (Bearer-proxied API on storage.<domain>/_console)
  buckets: [],
  bucketsLoading: false,
  showCreateBucket: false,
  bucketBusy: false,
  deleteBucketConfirm: null,  // bucket name awaiting delete confirm
  currentBucket: null,        // open bucket name, or null at the bucket list
  currentPrefix: "",          // current folder prefix within the open bucket
  objects: [],                // current object page (files at this level)
  prefixes: [],               // current folder common-prefixes at this level
  objectsLoading: false,
  objToken: null,             // continuation token for "load more" (null = end)
  slowTier: null,             // GET /projects/{id}/slow-tier summary (Storage tab)
  slowTierLoading: false,
  slowTierError: null,        // inline slow-tier panel error
  cdn: null,                  // GET /projects/{id}/cdn summary (Storage tab)
  cdnError: null,
  diskBackup: null,           // GET /projects/{id}/backup answer (Storage tab)
  diskBackupConfirm: null,    // { enable, shown: its `disk` } awaiting confirmation
  diskBackupBusy: false,
  diskBackupError: null,      // inline disk-backup panel error
  objError: null,             // inline object-browser error
  uploadBusy: false,
  deleteObjectConfirm: null,  // object key awaiting delete confirm
  // Mail tab (CONTROL API: /projects/{id}/mail/...). Its shape is `resetMail` in mail-api.js.
  mail: null,
  // ...and of it, mail that waits for mailboxes (held-mail-api.js)
  mailboxesOff: false,        // the platform has mailboxes switched off
  heldMail: null,             // the letters loaded so far, or null before the first page
  heldNext: null,             // where the next page begins (null = end)
  heldLoading: false,
  heldMore: false,            // the last load was for a further page: what a retry asks for
  heldError: null,
  heldNote: null,
  heldBusy: null,             // letter id with a request in flight
  heldDeleteConfirm: null,    // letter id awaiting delete confirm
  // database / managed-DB reach-plane keys (CONTROL API: /projects/{id}/db-keys)
  dbKeys: [],
  dbKeysLoading: false,
  showCreateDbKey: false,
  dbKeyBusy: false,
  revealedDbKey: null,        // { access_key_id, secret, label, created_unix } shown ONCE after create
  revokeDbKeyConfirm: null,   // access_key_id awaiting revoke confirm
  // database / backups (CONTROL API: /projects/{id}/db/backups + /db/restore)
  dbBackups: [],
  dbBackupsLoading: false,
  dbBackupBusy: false,        // a create-backup or restore in flight
  restoreConfirm: null,       // backup_id awaiting restore confirm
  dbError: null,              // inline database-panel error (mirror of objError)
  dbNote: null,               // inline database-panel success note (tab-local, like dbError)
  // database / studio (query + schema + data browser + schema editor).
  // All read/write via the CONTROL API DB proxy: POST /db/query, GET /db/schema,
  // POST /db/schema (edit -> redeploy). See renderDatabaseView.
  dbSubTab: "tables",         // tables | query | schema | connect | backups
  dbSchema: null,             // introspection {format, types:[{name,fields:[...]}], sdl}
  dbSchemaLoading: false,
  dbSchemaError: null,        // "no managed database..." vs a real error (drives empty state)
  dbQueryText: "",            // query editor buffer
  dbQueryResult: null,        // { objects:[...] } | { object:{...} } | { ok:true } from the engine
  dbQueryError: null,         // engine parse/governor error text (tab-local to the Query panel)
  dbQueryRunning: false,
  dbQueryRaw: false,          // results view: table vs raw JSON
  dbBrowseType: null,         // selected type name in the data browser
  dbBrowseRows: null,         // rows for the current type/page
  dbBrowseOffset: 0,
  dbBrowseLoading: false,
  dbBrowseError: null,
  dbSchemaEdit: null,         // SDL editor buffer (null = not editing)
  dbSchemaSaving: false,      // an edit->redeploy in flight
};
