import { DB_BROWSE_PAGE, dbCellText, loadDbBrowse, runDbQuery, saveDbSchema } from "../db-api.js";
import { h } from "../dom.js";
import { render } from "../render.js";
import { state } from "../state.js";
import { renderDbNoSchema } from "./database.js";

// Query panel: a query editor + results (table or raw JSON) + engine error surfacing.
export function renderDbQueryPanel(project) {
  var result = state.dbQueryResult;
  var resultView = null;
  if (state.dbQueryError) {
    resultView = h("div", { className: "error-banner", style: "white-space: pre-wrap" }, state.dbQueryError);
  } else if (result) {
    resultView = state.dbQueryRaw
      ? h("pre", { className: "db-json" }, JSON.stringify(result, null, 2))
      : renderDbResultTable(result);
  }
  return h("div", null,
    h("div", { className: "card" },
      h("div", { className: "card-static" },
        h("div", { className: "section-desc", style: "margin-bottom: 8px" },
          "Run a RhypeDB query — reads, relationship traversals, full-text and vector search, and writes. Examples: ",
          h("code", { className: "db-inline" }, "User.filter(.age >= 18).limit(20)"), " · ",
          h("code", { className: "db-inline" }, 'User.create({ name: "Ada" })'), " · ",
          h("code", { className: "db-inline" }, "User.get(1).posts"), " · ",
          h("code", { className: "db-inline" }, 'Post.matches(.body, "invoice", k: 20)')
        ),
        h("textarea", {
          className: "db-query-editor",
          spellcheck: "false",
          rows: "5",
          placeholder: 'Type.filter(.field == "value").offset(0).limit(50)',
          onInput: function(e) { state.dbQueryText = e.target.value; },
          onKeydown: function(e) {
            if ((e.ctrlKey || e.metaKey) && e.key === "Enter") {
              e.preventDefault();
              runDbQuery(project.id, state.dbQueryText);
            }
          },
        }, state.dbQueryText),
        h("div", { style: "display: flex; align-items: center; gap: 10px; margin-top: 10px" },
          h("button", {
            className: "btn btn-primary btn-sm",
            disabled: state.dbQueryRunning ? "disabled" : null,
            onClick: function() { runDbQuery(project.id, state.dbQueryText); },
          }, state.dbQueryRunning ? "Running..." : "Run"),
          (result || state.dbQueryError) ? h("button", {
            className: "btn btn-secondary btn-sm",
            onClick: function() { state.dbQueryRaw = !state.dbQueryRaw; render(); },
          }, state.dbQueryRaw ? "Table view" : "Raw JSON") : null,
          h("div", { className: "section-desc", style: "margin-left: auto; font-size: 12px" }, "Ctrl/⌘+Enter to run")
        )
      )
    ),
    resultView ? h("div", { className: "card" }, h("div", { className: "card-static" }, resultView)) : null
  );
}

// Render an engine query result ({objects}|{object}|{ok}) as a table. A ranked result
// (`.matches` / `.similar`) arrives in rank order with a per-row `score` (+ `rerank_score`
// when the cross-encoder scored it) beside `fields` — shown as leading columns.
export function renderDbResultTable(result) {
  if (result && result.ok !== undefined && result.objects === undefined && result.object === undefined) {
    return h("div", { className: "section-desc" }, "OK — the write succeeded.");
  }
  var rows = result && result.objects ? result.objects : (result && result.object ? [result.object] : []);
  if (rows.length === 0) return h("div", { className: "section-desc" }, "No rows.");
  var fieldSet = {};
  rows.forEach(function(r) { if (r.fields) Object.keys(r.fields).forEach(function(k) { fieldSet[k] = 1; }); });
  var cols = Object.keys(fieldSet);
  var rankCols = ["score", "rerank_score"].filter(function(k) {
    return rows.some(function(r) { return typeof r[k] === "number"; });
  });
  var scoreText = function(v) { return typeof v === "number" ? v.toFixed(4) : ""; };
  var header = h("tr", null, [h("th", null, "id")]
    .concat(rankCols.map(function(k) { return h("th", null, k); }))
    .concat(cols.map(function(c) { return h("th", null, c); })));
  var trs = rows.map(function(r) {
    return h("tr", null, [h("td", { className: "db-id" }, dbCellText(r.id))]
      .concat(rankCols.map(function(k) { return h("td", { className: "db-id" }, scoreText(r[k])); }))
      .concat(cols.map(function(c) { return h("td", null, dbCellText(r.fields ? r.fields[c] : undefined)); })));
  });
  return h("div", null,
    h("div", { className: "section-desc", style: "margin-bottom: 6px" },
      rows.length + " row" + (rows.length === 1 ? "" : "s") + (rows[0].type ? " · " + rows[0].type : "")),
    h("div", { className: "db-table-wrap" },
      h("table", { className: "db-table" }, h("thead", null, header), h("tbody", null, trs)))
  );
}

// Schema panel: per-type field cards + a relationship summary + the SDL, or the SDL editor.
export function renderDbSchemaPanel(project) {
  if (state.dbSchemaEdit !== null) return renderDbSchemaEditor(project);
  if (state.dbSchemaLoading && !state.dbSchema) {
    return h("div", { className: "card" }, h("div", { className: "card-static" }, h("div", { className: "section-desc" }, "Loading schema...")));
  }
  if (!state.dbSchema) return renderDbNoSchema();
  var types = state.dbSchema.types || [];
  var rels = [];
  types.forEach(function(t) {
    (t.fields || []).forEach(function(f) {
      if (f.kind === "relation") rels.push({ from: t.name, field: f.name, to: f.target, many: f.many, onDelete: f.onDelete });
    });
  });
  var relList = rels.length
    ? h("div", { className: "db-rel-list" }, rels.map(function(r) {
        return h("div", { className: "db-rel" },
          h("span", { className: "db-rel-node" }, r.from),
          h("span", { className: "db-rel-edge" }, "." + r.field + " →"),
          h("span", { className: "db-rel-node to" }, r.to),
          h("span", { className: "db-kind-badge rel" }, r.many ? "many" : "one"),
          r.onDelete ? h("span", { className: "db-kind-badge" }, "on delete: " + r.onDelete) : null
        );
      }))
    : h("div", { className: "section-desc" }, "No relationships defined.");
  return h("div", null,
    h("div", { className: "card" }, h("div", { className: "card-static" },
      h("div", { style: "display: flex; align-items: center; justify-content: space-between; margin-bottom: 8px" },
        h("div", { className: "card-title", style: "margin-bottom: 0" }, "Schema"),
        h("button", { className: "btn btn-secondary btn-sm", onClick: function() {
          state.dbSchemaEdit = state.dbSchema.sdl || "";
          state.dbError = null; state.dbNote = null;
          render();
        } }, "Edit schema")
      ),
      h("div", { className: "section-desc", style: "margin-bottom: 12px" }, types.length + " type" + (types.length === 1 ? "" : "s")),
      h("div", { className: "db-type-grid" }, types.map(function(t) { return renderDbTypeCard(project, t); }))
    )),
    h("div", { className: "card" }, h("div", { className: "card-static" },
      h("div", { className: "card-title", style: "margin-bottom: 8px" }, "Relationships"),
      relList
    )),
    h("div", { className: "card" }, h("div", { className: "card-static" },
      h("div", { className: "card-title", style: "margin-bottom: 8px" }, "SDL"),
      h("pre", { className: "db-sdl" }, state.dbSchema.sdl || "")
    ))
  );
}

// One type's fields, with kind (scalar/relation/vector) + unique/indexed badges. Clicking the
// type name jumps to the data browser for it.
export function renderDbTypeCard(project, t) {
  var fields = (t.fields || []).map(function(f) {
    var meta;
    if (f.kind === "relation") meta = h("span", { className: "db-field-type rel" }, f.many ? "[" + f.target + "]" : f.target);
    else if (f.kind === "vector") meta = h("span", { className: "db-field-type vec" }, "vector(" + (f.dimensions || "?") + ")");
    else meta = h("span", { className: "db-field-type" }, f.scalar || "?");
    var badges = [];
    if (f.unique) badges.push(h("span", { className: "db-kind-badge uniq" }, "unique"));
    if (f.indexed) badges.push(h("span", { className: "db-kind-badge idx" }, "indexed"));
    if (f.fulltext) badges.push(h("span", {
      className: "db-kind-badge ft",
      title: "@fulltext — analyzer: " + (f.fulltext.analyzer || "simple") + (f.fulltext.positions === false ? ", no positions (no phrase queries)" : ""),
    }, "full-text"));
    return h("div", { className: "db-field-row" },
      h("span", { className: "db-field-name" }, f.name),
      meta,
      h("span", { className: "db-field-badges" }, badges)
    );
  });
  return h("div", { className: "db-type-card" },
    h("div", { className: "db-type-name", title: "Browse " + t.name, onClick: function() {
      state.dbSubTab = "tables";
      loadDbBrowse(project.id, t.name, 0);
    } }, t.name),
    h("div", null, fields.length ? fields : h("div", { className: "section-desc" }, "no fields"))
  );
}

// SDL editor → save triggers a schema-only redeploy (durable). Cancel discards.
export function renderDbSchemaEditor(project) {
  return h("div", { className: "card" }, h("div", { className: "card-static" },
    h("div", { className: "card-title", style: "margin-bottom: 8px" }, "Edit schema"),
    h("div", { className: "section-desc", style: "margin-bottom: 10px" },
      "Saving triggers a redeploy so the change is durable — the database briefly restarts. Additive changes (a new type, a new nullable field) apply cleanly; a field TYPE change needs a migration and a field/type DROP needs care. An incompatible change fails the redeploy and the previous schema stays live."
    ),
    h("textarea", {
      className: "db-query-editor",
      spellcheck: "false",
      rows: "18",
      onInput: function(e) { state.dbSchemaEdit = e.target.value; },
    }, state.dbSchemaEdit),
    h("div", { style: "display: flex; gap: 10px; margin-top: 10px" },
      h("button", {
        className: "btn btn-primary btn-sm",
        disabled: state.dbSchemaSaving ? "disabled" : null,
        onClick: function() { saveDbSchema(project.id, state.dbSchemaEdit); },
      }, state.dbSchemaSaving ? "Deploying..." : "Save & redeploy"),
      h("button", {
        className: "btn btn-secondary btn-sm",
        disabled: state.dbSchemaSaving ? "disabled" : null,
        onClick: function() { state.dbSchemaEdit = null; render(); },
      }, "Cancel")
    )
  ));
}

// Data browser: a type list on the left, the selected type's rows (paged) on the right.
export function renderDbTablesPanel(project) {
  if (state.dbSchemaLoading && !state.dbSchema) {
    return h("div", { className: "card" }, h("div", { className: "card-static" }, h("div", { className: "section-desc" }, "Loading...")));
  }
  if (!state.dbSchema) return renderDbNoSchema();
  var types = state.dbSchema.types || [];
  if (types.length === 0) {
    return h("div", { className: "card" }, h("div", { className: "card-static" }, h("div", { className: "section-desc" }, "No types in the schema.")));
  }
  var typeList = types.map(function(t) {
    return h("button", {
      className: "db-type-list-btn" + (state.dbBrowseType === t.name ? " active" : ""),
      onClick: function() { loadDbBrowse(project.id, t.name, 0); },
    }, t.name);
  });
  var main;
  if (!state.dbBrowseType) {
    main = h("div", { className: "section-desc" }, "Select a type to browse its rows.");
  } else if (state.dbBrowseLoading) {
    main = h("div", { className: "section-desc" }, "Loading " + state.dbBrowseType + "...");
  } else if (state.dbBrowseError) {
    var unindexed = /governor|scan|index|limit|resource/i.test(state.dbBrowseError);
    main = h("div", null,
      h("div", { className: "error-banner", style: "white-space: pre-wrap" }, state.dbBrowseError),
      unindexed ? h("div", { className: "section-desc", style: "margin-top: 8px" },
        "This type is large or unindexed, so a full scan is refused. Use the Query tab with a filter on an @indexed / @unique field, e.g. ",
        h("code", { className: "db-inline" }, state.dbBrowseType + '.filter(.someIndexedField == "…").limit(50)')) : null
    );
  } else {
    var rows = state.dbBrowseRows || [];
    var tdef = null;
    types.forEach(function(x) { if (x.name === state.dbBrowseType) tdef = x; });
    var cols = tdef ? (tdef.fields || []).filter(function(f) { return f.kind !== "relation"; }).map(function(f) { return f.name; }) : [];
    if (cols.length === 0) {
      var seen = {};
      rows.forEach(function(r) { if (r.fields) Object.keys(r.fields).forEach(function(k) { seen[k] = 1; }); });
      cols = Object.keys(seen);
    }
    var header = h("tr", null, [h("th", null, "id")].concat(cols.map(function(c) { return h("th", null, c); })));
    var trs = rows.length
      ? rows.map(function(r) {
          return h("tr", null, [h("td", { className: "db-id" }, dbCellText(r.id))].concat(
            cols.map(function(c) { return h("td", null, dbCellText(r.fields ? r.fields[c] : undefined)); })));
        })
      : [h("tr", null, h("td", { colspan: String(cols.length + 1), className: "section-desc", style: "padding: 12px" }, "No rows on this page."))];
    var page = Math.floor(state.dbBrowseOffset / DB_BROWSE_PAGE) + 1;
    main = h("div", null,
      h("div", { style: "display: flex; align-items: center; justify-content: space-between; margin-bottom: 8px" },
        h("div", { className: "card-title", style: "margin-bottom: 0" }, state.dbBrowseType),
        h("div", { style: "display: flex; gap: 6px; align-items: center" },
          h("button", { className: "btn btn-secondary btn-sm", disabled: state.dbBrowseOffset === 0 ? "disabled" : null,
            onClick: function() { loadDbBrowse(project.id, state.dbBrowseType, Math.max(0, state.dbBrowseOffset - DB_BROWSE_PAGE)); } }, "Prev"),
          h("span", { className: "section-desc" }, "page " + page),
          h("button", { className: "btn btn-secondary btn-sm", disabled: rows.length < DB_BROWSE_PAGE ? "disabled" : null,
            onClick: function() { loadDbBrowse(project.id, state.dbBrowseType, state.dbBrowseOffset + DB_BROWSE_PAGE); } }, "Next")
        )
      ),
      h("div", { className: "db-table-wrap" },
        h("table", { className: "db-table" }, h("thead", null, header), h("tbody", null, trs)))
    );
  }
  return h("div", { className: "db-tables-layout" },
    h("div", { className: "db-tables-sidebar" },
      h("div", { className: "db-sidebar-title" }, "Types"),
      h("div", { className: "db-type-list" }, typeList)
    ),
    h("div", { className: "card db-tables-main" }, h("div", { className: "card-static" }, main))
  );
}
