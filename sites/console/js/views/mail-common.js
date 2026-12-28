import { h } from "../dom.js";
import { formatDate } from "../format.js";
import { render } from "../render.js";
import { state } from "../state.js";

// Pieces the Mail tab's sections share. Addresses, names and reasons may be a stranger's text:
// they go in as text nodes only.

export function date(unix) {
  return unix == null ? "" : formatDate(unix);
}

export function card(title, desc) {
  var body = Array.prototype.slice.call(arguments, 2);
  return h("div", { className: "card" },
    h("div", { className: "card-static mail-card" },
      h("div", { className: "card-title" }, title),
      desc ? h("div", { className: "mail-desc" }, desc) : null,
      body
    )
  );
}

// What a section's last action said.
export function said(section) {
  var m = state.mail;
  return [
    m.errors[section] ? h("div", { className: "error-banner", role: "alert" }, m.errors[section]) : null,
    m.notes[section] ? h("div", { className: "success-banner" }, m.notes[section]) : null,
  ];
}

// `show(data)` once a part has arrived, its loading or failure until then.
export function part(p, retry, show) {
  if (p && p.error) {
    return [
      h("div", { className: "error-banner", role: "alert" }, p.error),
      h("button", { className: "btn btn-secondary btn-sm", onClick: retry }, "Try again"),
    ];
  }
  if (!p || (p.loading && p.data === undefined)) return h("div", { className: "domain-hint" }, "Loading...");
  return show(p.data);
}

export function busy() {
  return state.mail.busy ? "disabled" : null;
}

export function button(label, onClick, opts) {
  opts = opts || {};
  return h("button", {
    type: opts.type || "button",
    className: "btn btn-sm " + (opts.kind || "btn-secondary"),
    disabled: opts.off ? "disabled" : busy(),
    onClick: onClick,
  }, opts.key && state.mail.busy === opts.key ? "Working..." : label);
}

// A button that asks before it does: `question` says what is lost.
export function asking(key, label, question, yes, onYes, opts) {
  var m = state.mail;
  if (m.confirm !== key) {
    return button(label, function() { m.confirm = key; render(); },
      { kind: "btn-ghost", off: opts && opts.off });
  }
  return h("div", { className: "mail-confirm" },
    h("div", { className: "mail-confirm-text" }, question),
    h("div", { className: "mail-row" },
      button("Cancel", function() { m.confirm = null; render(); }),
      button(yes, onYes, { kind: "btn-danger", key: key })
    )
  );
}

// A text field whose value survives a render. It never takes the focus by itself: the page is
// long, and would scroll to it.
export function field(name, attrs, fallback) {
  var drafts = state.mail.drafts;
  var all = {
    className: "input",
    type: "text",
    autocomplete: "off",
    autocapitalize: "off",
    spellcheck: "false",
    "data-nofocus": "1",
    value: drafts[name] != null ? drafts[name] : fallback || "",
    onInput: function(e) { drafts[name] = e.target.value; },
  };
  for (var k in attrs) all[k] = attrs[k];
  return h("input", all);
}

export function choice(name, label, options) {
  var drafts = state.mail.drafts;
  if (options.indexOf(drafts[name]) < 0) drafts[name] = options[0];
  return h("select", {
    className: "input mail-select",
    "aria-label": label,
    onChange: function(e) { drafts[name] = e.target.value; },
  }, options.map(function(o) {
    return h("option", { value: o, selected: drafts[name] === o ? "selected" : null }, o);
  }));
}

export function form(onSubmit) {
  return h.apply(null, ["form", {
    className: "mail-form",
    onSubmit: function(e) { e.preventDefault(); if (!state.mail.busy) onSubmit(); },
  }].concat(Array.prototype.slice.call(arguments, 1)));
}

export function badge(text, kind) {
  return h("span", { className: "badge" + (kind ? " badge-" + kind : "") }, text);
}
