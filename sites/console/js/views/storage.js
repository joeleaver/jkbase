import { h } from "../dom.js";
import { fmtBytes, formatDate } from "../format.js";
import { closeBucket, createBucket, deleteBucket, deleteObject, downloadObject, loadObjects, navigatePrefix, openBucket, storageEndpoint, uploadObject } from "../objects-api.js";
import { createAccessKey, revokeAccessKey } from "../project.js";
import { render } from "../render.js";
import { state } from "../state.js";
import { renderCdnPanel } from "./cdn.js";
import { renderSlowTierPanel } from "./slow-tier.js";
import { renderDiskBackupPanel } from "./disk-backup.js";

// Storage (object-store access keys)
// Bucket/object browser card shown under the Storage tab. Two modes: a bucket
// list (when currentBucket is null) and an object list scoped to the open bucket
// + folder prefix. All calls go through the Bearer-proxied object API.
export function renderObjectBrowser(project) {
  var pid = project.id;
  var errBanner = state.objError
    ? h("div", { className: "error-banner", style: "margin-bottom: 12px" }, state.objError)
    : null;

  // ===== Bucket list =====
  if (state.currentBucket === null) {
    var bucketRows = [];
    if (state.bucketsLoading && state.buckets.length === 0) {
      bucketRows.push(h("div", { className: "section-desc" }, "Loading buckets..."));
    } else if (state.buckets.length > 0) {
      bucketRows.push(
        h("table", { className: "secret-table" },
          h("tbody", null,
            state.buckets.map(function(b) {
              return h("tr", null,
                h("td", {
                  style: "font-family: var(--mono); font-size: 13px; cursor: pointer",
                  onClick: function() { openBucket(pid, b.name); },
                }, h("span", { style: "color: var(--text-dim); margin-right: 6px" }, "[ ]"), b.name),
                h("td", { className: "secret-actions" },
                  h("button", { className: "btn btn-secondary btn-sm", onClick: function() { openBucket(pid, b.name); } }, "Open"),
                  h("button", {
                    className: "btn btn-danger btn-sm",
                    style: "margin-left: 8px",
                    disabled: state.bucketBusy ? "disabled" : null,
                    onClick: function() { state.deleteBucketConfirm = b.name; render(); },
                  }, "Delete")
                )
              );
            })
          )
        )
      );
    } else if (!state.bucketsLoading) {
      bucketRows.push(h("div", { className: "section-desc" }, "No buckets yet. Create one to start storing objects."));
    }

    if (state.deleteBucketConfirm) {
      bucketRows.push(
        h("div", { className: "secret-delete-confirm" },
          h("div", { className: "secret-delete-confirm-text" },
            "Delete bucket ", h("span", { className: "highlight" }, state.deleteBucketConfirm),
            "? The bucket must be empty."
          ),
          h("div", { className: "secret-delete-confirm-actions" },
            h("button", { className: "btn btn-secondary btn-sm", onClick: function() { state.deleteBucketConfirm = null; render(); } }, "Cancel"),
            h("button", { className: "btn btn-danger btn-sm", disabled: state.bucketBusy ? "disabled" : null,
              onClick: function() { deleteBucket(pid, state.deleteBucketConfirm); } }, "Delete")
          )
        )
      );
    }

    if (state.showCreateBucket) {
      bucketRows.push(
        h("form", { className: "secret-add-form", onSubmit: function(e) {
          e.preventDefault();
          var input = e.target.querySelector("input");
          var name = input ? input.value.trim() : "";
          if (name) createBucket(pid, name);
        }},
          h("input", { className: "input", type: "text", placeholder: "bucket-name (3–63: a-z, 0-9, -)", autocomplete: "off" }),
          h("button", { className: "btn btn-primary btn-sm", type: "submit", disabled: state.bucketBusy ? "disabled" : null },
            state.bucketBusy ? "Creating..." : "Create"),
          h("button", { className: "btn btn-secondary btn-sm", type: "button", onClick: function() { state.showCreateBucket = false; render(); } }, "Cancel")
        )
      );
    }

    return h("div", { className: "card" },
      h("div", { className: "card-static" },
        h("div", { style: "display: flex; align-items: center; justify-content: space-between; margin-bottom: 8px" },
          h("div", { className: "card-title", style: "margin-bottom: 0" }, "Buckets"),
          h("button", {
            className: "btn btn-secondary btn-sm",
            disabled: state.showCreateBucket ? "disabled" : null,
            onClick: function() { state.showCreateBucket = true; render(); },
          }, "New bucket")
        ),
        errBanner,
        h("div", null, bucketRows)
      )
    );
  }

  // ===== Object list (inside a bucket) =====
  // Breadcrumb: Buckets / <bucket> / <seg> / <seg> ...
  var crumbs = [
    h("span", { style: "cursor: pointer; color: var(--accent)", onClick: function() { closeBucket(); } }, "Buckets"),
    h("span", { style: "color: var(--text-dim); margin: 0 6px" }, "/"),
    h("span", {
      style: "cursor: pointer; color: " + (state.currentPrefix ? "var(--accent)" : "var(--text)"),
      onClick: function() { navigatePrefix(pid, ""); },
    }, state.currentBucket),
  ];
  if (state.currentPrefix) {
    var segs = state.currentPrefix.split("/").filter(function(s) { return s.length; });
    var acc = "";
    segs.forEach(function(seg, idx) {
      acc += seg + "/";
      var target = acc;
      var isLast = idx === segs.length - 1;
      crumbs.push(h("span", { style: "color: var(--text-dim); margin: 0 6px" }, "/"));
      crumbs.push(h("span", {
        style: "cursor: pointer; color: " + (isLast ? "var(--text)" : "var(--accent)"),
        onClick: function() { navigatePrefix(pid, target); },
      }, seg));
    });
  }

  var listRows = [];
  state.prefixes.forEach(function(p) {
    var label = p.slice(state.currentPrefix.length);
    listRows.push(h("tr", null,
      h("td", {
        style: "font-family: var(--mono); font-size: 13px; cursor: pointer",
        onClick: function() { navigatePrefix(pid, p); },
      }, h("span", { style: "color: var(--accent); margin-right: 6px" }, "[+]"), label),
      h("td", null, ""),
      h("td", null, ""),
      h("td", null, "")
    ));
  });
  state.objects.forEach(function(o) {
    var name = o.key.slice(state.currentPrefix.length);
    listRows.push(h("tr", null,
      h("td", { style: "font-family: var(--mono); font-size: 13px", title: o.key }, name),
      h("td", { style: "color: var(--text-dim); font-size: 12px; white-space: nowrap" }, fmtBytes(o.size)),
      h("td", { style: "color: var(--text-dim); font-size: 12px; white-space: nowrap" }, formatDate(o.last_modified)),
      h("td", { className: "secret-actions" },
        h("button", { className: "btn btn-secondary btn-sm", onClick: function() { downloadObject(pid, o.key); } }, "Download"),
        h("button", {
          className: "btn btn-danger btn-sm",
          style: "margin-left: 8px",
          disabled: state.uploadBusy ? "disabled" : null,
          onClick: function() { state.deleteObjectConfirm = o.key; render(); },
        }, "Delete")
      )
    ));
  });

  var body = [];
  if (state.objectsLoading && listRows.length === 0) {
    body.push(h("div", { className: "section-desc" }, "Loading objects..."));
  } else if (listRows.length > 0) {
    body.push(h("table", { className: "secret-table" }, h("tbody", null, listRows)));
  } else if (!state.objectsLoading) {
    body.push(h("div", { className: "section-desc" }, "This folder is empty. Upload a file to get started."));
  }

  if (state.deleteObjectConfirm) {
    body.push(h("div", { className: "secret-delete-confirm" },
      h("div", { className: "secret-delete-confirm-text" },
        "Delete ", h("span", { className: "highlight" }, state.deleteObjectConfirm), "? This cannot be undone."
      ),
      h("div", { className: "secret-delete-confirm-actions" },
        h("button", { className: "btn btn-secondary btn-sm", onClick: function() { state.deleteObjectConfirm = null; render(); } }, "Cancel"),
        h("button", { className: "btn btn-danger btn-sm", onClick: function() { deleteObject(pid, state.deleteObjectConfirm); } }, "Delete")
      )
    ));
  }

  if (state.objToken) {
    body.push(h("div", { style: "margin-top: 12px" },
      h("button", {
        className: "btn btn-secondary btn-sm",
        disabled: state.objectsLoading ? "disabled" : null,
        onClick: function() { loadObjects(pid, false); },
      }, state.objectsLoading ? "Loading..." : "Load more")
    ));
  }

  return h("div", { className: "card" },
    h("div", { className: "card-static" },
      h("div", { style: "display: flex; align-items: center; justify-content: space-between; margin-bottom: 10px; flex-wrap: wrap; gap: 8px" },
        h("div", { style: "font-size: 13px; display: flex; align-items: center; flex-wrap: wrap" }, crumbs),
        h("label", { className: "btn btn-primary btn-sm", style: "cursor: pointer; margin: 0" },
          state.uploadBusy ? "Uploading..." : "Upload file",
          h("input", {
            type: "file",
            style: "display: none",
            disabled: state.uploadBusy ? "disabled" : null,
            onChange: function(e) {
              var f = e.target.files && e.target.files[0];
              e.target.value = ""; // allow re-selecting the same file
              if (f) uploadObject(pid, f);
            },
          })
        )
      ),
      errBanner,
      h("div", null, body)
    )
  );
}

export function renderStorageView(project) {
  var endpoint = storageEndpoint();

  // --- Access-key list ---
  var listItems = [];
  if (state.accessKeysLoading && state.accessKeys.length === 0) {
    listItems.push(h("div", { className: "section-desc" }, "Loading access keys..."));
  } else if (state.accessKeys.length > 0) {
    listItems.push(
      h("table", { className: "secret-table" },
        h("tbody", null,
          state.accessKeys.map(function(key) {
            return h("tr", null,
              h("td", { className: "secret-key", style: "font-family: var(--mono); font-size: 12px" }, key.access_key_id),
              h("td", { style: "color: var(--text-dim); font-size: 12px" }, key.label || "(no label)"),
              h("td", { style: "color: var(--text-dim); font-size: 12px; white-space: nowrap" }, formatDate(key.created_unix)),
              h("td", { className: "secret-actions" },
                h("button", {
                  className: "btn btn-danger btn-sm",
                  disabled: state.accessKeyBusy ? "disabled" : null,
                  onClick: function() {
                    state.revokeKeyConfirm = key.access_key_id;
                    render();
                  },
                }, "Revoke")
              )
            );
          })
        )
      )
    );
  } else if (!state.accessKeysLoading) {
    listItems.push(h("div", { className: "section-desc" }, "No access keys yet. Create one to connect to the object store."));
  }

  if (state.revokeKeyConfirm) {
    listItems.push(
      h("div", { className: "secret-delete-confirm" },
        h("div", { className: "secret-delete-confirm-text" },
          "Revoke ",
          h("span", { className: "highlight" }, state.revokeKeyConfirm),
          "? Any client using this key will immediately lose access."
        ),
        h("div", { className: "secret-delete-confirm-actions" },
          h("button", { className: "btn btn-secondary btn-sm", onClick: function() {
            state.revokeKeyConfirm = null;
            render();
          }}, "Cancel"),
          h("button", { className: "btn btn-danger btn-sm", onClick: function() {
            revokeAccessKey(project.id, state.revokeKeyConfirm);
          }}, "Revoke")
        )
      )
    );
  }

  if (state.showCreateAccessKey) {
    listItems.push(
      h("form", { className: "secret-add-form", onSubmit: function(e) {
        e.preventDefault();
        var input = e.target.querySelector("input");
        var label = input ? input.value.trim() : "";
        createAccessKey(project.id, label);
      }},
        h("input", {
          className: "input",
          type: "text",
          placeholder: "label (optional, e.g. ci-uploader)",
          autocomplete: "off",
        }),
        h("button", {
          className: "btn btn-primary btn-sm",
          type: "submit",
          disabled: state.accessKeyBusy ? "disabled" : null,
        }, state.accessKeyBusy ? "Creating..." : "Create"),
        h("button", {
          className: "btn btn-secondary btn-sm",
          type: "button",
          onClick: function() {
            state.showCreateAccessKey = false;
            render();
          },
        }, "Cancel")
      )
    );
  }

  // --- One-time secret reveal (shown right after creation) ---
  var revealCard = null;
  if (state.revealedAccessKey) {
    var rk = state.revealedAccessKey;
    var snippet =
      'import { ObjectClient } from "@jkbase/objectstore";\n\n' +
      'const s3 = new ObjectClient(\n' +
      '  "' + endpoint + '",\n' +
      '  "' + rk.access_key_id + '",\n' +
      '  "<SECRET_ACCESS_KEY>"\n' +
      ');';
    revealCard = h("div", { className: "token-reveal-card", style: "border-color: var(--warning)" },
      h("div", { className: "token-label", style: "color: var(--warning)" }, "Secret access key"),
      h("code", { className: "token-value" }, rk.secret_access_key),
      h("button", { className: "copy-btn", onClick: function() {
        navigator.clipboard.writeText(rk.secret_access_key);
        this.textContent = "Copied";
        var btn = this;
        setTimeout(function() { btn.textContent = "Copy"; }, 2000);
      }}, "Copy"),
      h("div", { className: "token-warning", style: "color: var(--warning); font-weight: 600" },
        "Copy this now — the secret is not shown again."
      ),
      h("div", { style: "margin-top: 14px" },
        h("div", { className: "token-label" }, "Access key ID"),
        h("code", { className: "code-block", style: "margin-top: 0" }, rk.access_key_id)
      ),
      h("div", { style: "margin-top: 12px" },
        h("div", { className: "token-label" }, "Endpoint"),
        h("code", { className: "code-block", style: "margin-top: 0" }, endpoint)
      ),
      h("div", { style: "margin-top: 12px" },
        h("div", { className: "token-label" }, "JS SDK usage"),
        h("div", { className: "code-block-row" },
          h("code", { className: "code-block", style: "white-space: pre" }, snippet),
          h("button", { className: "copy-btn", onClick: function() {
            navigator.clipboard.writeText(snippet);
            this.textContent = "Copied";
            var btn = this;
            setTimeout(function() { btn.textContent = "Copy"; }, 2000);
          }}, "Copy")
        )
      ),
      h("button", {
        className: "btn btn-secondary btn-sm",
        style: "margin-top: 14px",
        onClick: function() {
          state.revealedAccessKey = null;
          render();
        },
      }, "Done")
    );
  }

  return h("div", { className: "feature-content-inner" },
    h("div", { style: "display: flex; align-items: center; justify-content: space-between; margin-bottom: 20px" },
      h("div", { className: "feature-title", style: "margin-bottom: 0" }, "Storage"),
      h("button", {
        className: "btn btn-secondary btn-sm",
        disabled: state.showCreateAccessKey ? "disabled" : null,
        onClick: function() {
          state.showCreateAccessKey = true;
          render();
        },
      }, "Create access key")
    ),
    state.error ? h("div", { className: "error-banner" }, state.error) : null,

    h("div", { className: "card" },
      h("div", { className: "card-static" },
        h("div", { className: "card-title", style: "margin-bottom: 8px" }, "Object store"),
        h("div", { className: "section-desc", style: "margin-bottom: 10px" },
          "This project has an S3-compatible object store. Point any S3 client at the endpoint below using an access key pair you create here — it works with the AWS SDKs and our JS SDK (@jkbase/objectstore)."
        ),
        h("div", { className: "code-block-row" },
          h("code", { className: "code-block", style: "margin-top: 0" }, endpoint),
          h("button", { className: "copy-btn", onClick: function() {
            navigator.clipboard.writeText(endpoint);
            this.textContent = "Copied";
            var btn = this;
            setTimeout(function() { btn.textContent = "Copy"; }, 2000);
          }}, "Copy")
        )
      )
    ),

    revealCard,

    h("div", { className: "card" },
      h("div", { className: "card-static" },
        h("div", { className: "card-title", style: "margin-bottom: 8px" }, "Access keys"),
        h("div", null, listItems)
      )
    ),

    renderCdnPanel(project),
    renderSlowTierPanel(project),
    renderDiskBackupPanel(project),

    renderObjectBrowser(project)
  );
}
