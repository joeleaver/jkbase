import { setDiskBackup } from "../disk-backup-api.js";
import { h } from "../dom.js";
import { fmtDecimalBytes, fmtUsd, humanAge } from "../format.js";
import { render } from "../render.js";
import { state } from "../state.js";

// Disk backup card on the Storage tab: the same facts as `jkbase backup` and `jkbase backup disk`.
// Drawn only if the server's answer has `disk`. The price and every cost are the server's.

var WHAT_A_COPY_IS = [
  "Each copy is the whole disk at one moment, as after a power cut. SQLite and other databases " +
    "recover from that; an app that writes files without care might not.",
  "The app pauses twice each night, usually for some milliseconds, never for over half a second.",
  "Up to a day's changes can be lost. Deleted files can stay in copies.",
];

// Why a try failed, by the server's word for it: DiskCopyFailure's texts.
var WHY = {
  "no-room": "the server had no room to copy it",
  "too-big": "the disk holds more than can be copied",
  "too-slow": "it couldn't be read in time",
  "in-use": "the disk was in use",
  "unreadable": "the disk couldn't be read",
  "unsent": "the copy couldn't be sent",
  "no-answer": "the app didn't answer after its disk was moved",
  "slow-answer": "the disk took too long to answer",
};

export function attemptRow(last) {
  if (!last.failed) return row("Last try", humanAge(last.at_unix), "It worked.");
  var why = Object.hasOwn(WHY, last.failed) ? WHY[last.failed] : "the server couldn't make the copy";
  return row("Last try", humanAge(last.at_unix), "It failed: " + why + ".");
}

// The price to the last micro-dollar: what is agreed to is never a rounded one.
function fmtPrice(p) {
  var micro = p.micro_usd_per_gb_month;
  var fraction = String(micro % 1000000).padStart(6, "0").replace(/0{1,4}$/, "");
  var per = p.gb_bytes === 1000000000 ? "GB" : p.gb_bytes + " bytes";
  return "$" + Math.floor(micro / 1000000) + "." + fraction + " per " + per + " in use a month";
}

function deletion(d) {
  return "the copies are deleted about " + d.kept_after_off_days +
    " days later, the last good one too.";
}

function row(label, value, note) {
  return h("div", { style: "margin-bottom:12px" },
    h("div", { className: "section-desc" }, label),
    h("div", {}, value),
    note ? h("div", { className: "section-desc" }, note) : null
  );
}

function plainWords() {
  return h("ul", { className: "section-desc", style: "margin:0 0 12px 18px" },
    WHAT_A_COPY_IS.map(function(text) { return h("li", {}, text); }));
}

function copyRows(d, answer) {
  var item = (answer.items || []).filter(function(i) { return i.kind === "disk"; })[0];
  var copy = item && item.nightly;
  if (!copy && untold(answer)) return [h("div", { className: "error-banner" }, UNTOLD)];
  if (!d.enabled && !copy) return [];
  var parts = [row("Last good copy",
    copy ? "Of " + humanAge(copy.data_unix) +
      (copy.checked_unix != null ? ", checked and good" : ", not checked yet") : "No copy yet")];
  var trouble = [];
  if (item && item.newer_copy_bad) trouble.push("A newer copy was checked and found bad.");
  if (d.enabled && item && item.late) {
    trouble.push("Late: no nightly copy was finished in the last two days.");
  }
  if (d.enabled && !answer.on) {
    trouble.push("This server sends no backups anywhere: the disk is not being copied.");
  }
  if (trouble.length) parts.push(h("div", { className: "error-banner" }, trouble.join(" ")));
  return parts;
}

function facts(d, answer) {
  var since = d.since_unix != null ? ", since " + humanAge(d.since_unix) : "";
  var parts = [row("Status", h("span", {},
    h("span", {
      className: "status-dot " + (d.enabled ? "green" : "yellow"),
      style: "margin-right:8px",
    }),
    d.enabled ? "On" + since : "Off"))];
  if (d.enabled && !d.offered) {
    parts.push(h("div", { className: "domain-hint", style: "margin-bottom:12px" },
      "This server no longer offers disk backups: you can only turn them off."));
  }
  parts = parts.concat(copyRows(d, answer));
  if (d.enabled && d.last_attempt) parts.push(attemptRow(d.last_attempt));
  if (!d.has_disk) {
    parts.push(row("Data disk", "This project has no data disk to back up."));
  } else {
    parts.push(row("In use", d.bytes_in_use != null
      ? fmtDecimalBytes(d.bytes_in_use) : "Unknown (it could not be read)"));
  }
  if (d.cost && d.enabled) {
    parts.push(row("Estimated cost this month", fmtUsd(d.cost.month_micro_usd),
      fmtUsd(d.cost.so_far_micro_usd) + " so far"));
  } else if (d.cost) {
    parts.push(row("Cost this month", fmtUsd(d.cost.so_far_micro_usd),
      "For the copies made while on."));
  } else if (d.enabled && d.offered) {
    parts.push(row("Estimated cost this month", "Unknown"));
  } else if (d.full_month_micro_usd != null) {
    parts.push(row("Cost if turned on", "About " + fmtUsd(d.full_month_micro_usd) +
      " a month at this size"));
  }
  if (d.offered && (d.enabled || d.has_disk)) parts.push(row("Price", fmtPrice(d.pricing), "1 GB = 10^9 bytes."));
  return parts;
}

// What is asked before a change, from the figures of when it was asked for.
function confirmBox(project, confirm) {
  var d = confirm.shown;
  var text = confirm.enable
    ? [
        h("div", { style: "margin-bottom:8px" },
          "Turn on nightly disk backups of ", h("span", { className: "highlight" }, project.name), "?"),
        row("Price", fmtPrice(d.pricing), "1 GB = 10^9 bytes."),
        row("In use", fmtDecimalBytes(d.bytes_in_use)),
        row("Cost for a whole month at this size", "About " + fmtUsd(d.full_month_micro_usd),
          "Billed from the first copy."),
        h("div", { style: "margin-bottom:8px" }, "If you turn them off, " + deletion(d)),
        plainWords(),
      ]
    : [
        h("div", {},
          "Turn off disk backups of ", h("span", { className: "highlight" }, project.name), "? " +
          "If you do, " + deletion(d)),
      ];
  var busy = state.diskBackupBusy;
  // The neighbours' confirmation is red: turning on destroys nothing.
  var look = "flex-direction:column;align-items:stretch" +
    (confirm.enable ? ";background:var(--accent-dim);border-color:var(--border-hover)" : "");
  return h("div", { className: "secret-delete-confirm", style: look },
    h("div", { className: "secret-delete-confirm-text" }, text),
    h("div", { className: "secret-delete-confirm-actions", style: "justify-content:flex-end;margin-top:8px" },
      h("button", {
        className: "btn btn-secondary btn-sm",
        type: "button",
        disabled: busy ? "disabled" : null,
        onClick: function() {
          state.diskBackupConfirm = null;
          state.diskBackupError = null;
          render();
        },
      }, "Cancel"),
      h("button", {
        className: "btn btn-sm " + (confirm.enable ? "btn-primary" : "btn-danger"),
        type: "button",
        disabled: busy ? "disabled" : null,
        onClick: function() { setDiskBackup(project.id, confirm); },
      }, busy ? "Saving..." : confirm.enable ? "Turn on" : "Turn off")
    )
  );
}

function action(project, d) {
  if (state.diskBackupConfirm) return confirmBox(project, state.diskBackupConfirm);
  var enable = !d.enabled;
  if (enable && !(d.offered && d.has_disk)) return null;
  if (enable && (d.bytes_in_use == null || d.full_month_micro_usd == null)) {
    return h("div", { className: "section-desc" },
      "They can't be turned on while the cost isn't known. Try again later.");
  }
  return h("button", {
    className: "btn btn-secondary btn-sm",
    type: "button",
    onClick: function() {
      state.diskBackupConfirm = { enable: enable, shown: d };
      state.diskBackupError = null;
      render();
    },
  }, enable ? "Turn on..." : "Turn off...");
}

// Whether the server couldn't read its own records of the disk's copies, or of something it can't name.
function untold(answer) {
  return (answer.unreadable || []).some(function(k) { return k === "disk" || k === "unknown"; });
}

const UNTOLD = "How the copies of the data disk stand can't be told: the server can't read its own " +
  "records. It may be going without new copies. The platform operator is told.";

export function renderDiskBackupPanel(project) {
  var answer = state.diskBackup;
  if (!answer || answer.project_id !== project.id) return null;
  if (!answer.disk) {
    // A server that sends no backups offers none of a disk: nothing is amiss there.
    return answer.on && untold(answer) ? h("div", { className: "error-banner" }, UNTOLD) : null;
  }
  var d = answer.disk;
  return h("div", { className: "card" },
    h("div", { className: "card-static" },
      h("div", { className: "card-title", style: "margin-bottom: 6px" }, "Disk backups"),
      h("div", { className: "section-desc", style: "margin-bottom: 14px" },
        "A nightly copy of your app's data disk, kept off the server."),
      facts(d, answer),
      // The confirmation says these itself.
      d.enabled && !state.diskBackupConfirm ? plainWords() : null,
      state.diskBackupError
        ? h("div", { className: "error-banner" }, state.diskBackupError) : null,
      action(project, d)
    )
  );
}
