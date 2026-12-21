// --- Rendering ---

export function h(tag, attrs) {
  var el = document.createElement(tag);
  if (attrs) {
    var keys = Object.keys(attrs);
    for (var i = 0; i < keys.length; i++) {
      var k = keys[i];
      var v = attrs[k];
      if (v == null || v === false) continue;
      if (k.startsWith("on") && typeof v === "function") {
        el.addEventListener(k.slice(2).toLowerCase(), v);
      } else if (k === "className") {
        el.className = v;
      } else if (k === "htmlFor") {
        el.setAttribute("for", v);
      } else {
        el.setAttribute(k, v);
      }
    }
  }
  for (var a = 2; a < arguments.length; a++) {
    var child = arguments[a];
    if (child == null || child === false) continue;
    if (typeof child === "string" || typeof child === "number") {
      el.appendChild(document.createTextNode(child));
    } else if (Array.isArray(child)) {
      for (var j = 0; j < child.length; j++) {
        if (child[j] != null && child[j] !== false) el.appendChild(child[j]);
      }
    } else {
      el.appendChild(child);
    }
  }
  return el;
}
