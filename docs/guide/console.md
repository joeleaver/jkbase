# Web console

The platform ships a browser console (itself a jkbase-hosted static site) at `https://console.<domain>`.
Sign in with your token to manage projects without the CLI: deployments and rollback, live logs,
secrets, custom domains, month-to-date usage, S3 access keys, a **storage browser** (upload,
download, delete, folder-style listing), and a **Database studio** for the managed database (browse
tables, run queries, view/edit schema, manage reach-plane keys, take/restore backups). The console
talks to the object store and database over session-scoped Bearer APIs — your S3 secret and database
credentials never touch the browser.
