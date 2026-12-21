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

// Bytes in DECIMAL units (kB..TB = 10^3..10^12): the units the slow tier's price is per, so a
// figure here matches the price list. Never 1024-based; see fmtBytes for that.
export function fmtDecimalBytes(b) {
  b = b || 0;
  var u = ["B", "kB", "MB", "GB", "TB"], i = 0, v = b;
  while (v >= 1000 && i < u.length - 1) { v /= 1000; i++; }
  return i === 0 ? b + " B" : v.toFixed(2) + " " + u[i];
}

// Micro-dollars (the API's money unit) as dollars and cents, rounded up; under a cent shows
// "<$0.01", never "$0.00". Mirrors jkbase_common::slow_tier::fmt_usd.
export function fmtUsd(micro) {
  micro = micro || 0;
  if (micro > 0 && micro < 10000) return "<$0.01";
  var cents = Math.ceil(micro / 10000);
  return "$" + Math.floor(cents / 100) + "." + String(cents % 100).padStart(2, "0");
}
