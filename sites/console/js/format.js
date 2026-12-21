// Friendly date from a unix-seconds timestamp (e.g. "Jun 14, 2026").
export function formatDate(unix) {
  if (unix == null) return "";
  try {
    return new Date(unix * 1000).toLocaleDateString(undefined, {
      year: "numeric", month: "short", day: "numeric",
    });
  } catch (e) {
    return String(unix);
  }
}

// Backup timestamps are unix MILLISECONDS (unlike created_unix seconds); render date +
// time so same-day backups are distinguishable.
export function formatDateTimeMs(ms) {
  if (ms == null) return "";
  try {
    return new Date(ms).toLocaleString(undefined, {
      year: "numeric", month: "short", day: "numeric",
      hour: "2-digit", minute: "2-digit",
    });
  } catch (e) {
    return String(ms);
  }
}

export function fmtBytes(b) {
  b = b || 0;
  var u = ["B", "KiB", "MiB", "GiB", "TiB"], i = 0, v = b;
  while (v >= 1024 && i < u.length - 1) { v /= 1024; i++; }
  return i === 0 ? b + " B" : v.toFixed(2) + " " + u[i];
}

export function formatTimestamp(ts) {
  try {
    // Log timestamps are unix seconds; Date expects milliseconds.
    var d = new Date(ts * 1000);
    var hh = String(d.getHours()).padStart(2, "0");
    var mm = String(d.getMinutes()).padStart(2, "0");
    var ss = String(d.getSeconds()).padStart(2, "0");
    return hh + ":" + mm + ":" + ss;
  } catch (e) {
    return ts;
  }
}

export function humanAge(ts) {
  if (!ts) return "";
  var secs = Math.floor(Date.now() / 1000) - ts;
  if (secs < 0) secs = 0;
  if (secs < 60) return secs + "s ago";
  if (secs < 3600) return Math.floor(secs / 60) + "m ago";
  if (secs < 86400) return Math.floor(secs / 3600) + "h ago";
  return Math.floor(secs / 86400) + "d ago";
}
