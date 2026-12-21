import { logout } from "./api.js";
import { render } from "./render.js";
import { API, state } from "./state.js";

// Object-store endpoint, derived from the API host so it tracks the platform
// the console is served from (api.<domain> -> storage.<domain>); defaults to
// the public jkbase.app platform.
export function storageEndpoint() {
  try {
    var host = new URL(API).host.replace(/^api\./, "");
    return "https://storage." + host;
  } catch (e) {
    return "https://storage.jkbase.app";
  }
}

// --- Object browser (Bearer-proxied object API on storage.<domain>/_console) ---
// Same session token + error contract as api(), but a different base host: the
// control plane must not touch the object store, so the owner-scoped browser API
// lives on the storage service itself.
export function objApi(method, path, body) {
  var headers = {};
  if (state.token) headers["Authorization"] = "Bearer " + state.token;
  var opts = { method: method, headers: headers };
  if (body !== undefined && body !== null) {
    headers["Content-Type"] = "application/json";
    opts.body = JSON.stringify(body);
  }
  return fetch(storageEndpoint() + path, opts).then(function(res) {
    if (res.status === 401) {
      logout();
      throw new Error("Session expired. Please sign in again.");
    }
    if (res.status === 204) return null;
    return res.json().then(function(data) {
      if (!res.ok) {
        throw new Error(data.error || data.message || "Request failed (" + res.status + ")");
      }
      return data;
    });
  });
}

export function objBase(projectId) {
  return "/_console/projects/" + encodeURIComponent(projectId) + "/buckets";
}

export function loadBuckets(projectId) {
  state.bucketsLoading = true;
  render();
  objApi("GET", objBase(projectId)).then(function(d) {
    state.buckets = (d && d.buckets) || [];
    state.bucketsLoading = false;
    render();
  }).catch(function(e) {
    state.bucketsLoading = false;
    state.objError = e.message;
    render();
  });
}

export function createBucket(projectId, name) {
  state.objError = null;
  state.bucketBusy = true;
  render();
  objApi("POST", objBase(projectId), { name: name }).then(function() {
    state.bucketBusy = false;
    state.showCreateBucket = false;
    render();
    loadBuckets(projectId);
  }).catch(function(e) {
    state.bucketBusy = false;
    state.objError = e.message;
    render();
  });
}

export function deleteBucket(projectId, name) {
  state.objError = null;
  state.deleteBucketConfirm = null;
  state.bucketBusy = true;
  render();
  objApi("DELETE", objBase(projectId) + "/" + encodeURIComponent(name)).then(function() {
    state.bucketBusy = false;
    render();
    loadBuckets(projectId);
  }).catch(function(e) {
    state.bucketBusy = false;
    state.objError = e.message;
    render();
  });
}

export function openBucket(projectId, bucket) {
  state.currentBucket = bucket;
  state.currentPrefix = "";
  state.objError = null;
  state.deleteObjectConfirm = null;
  loadObjects(projectId, true);
}

export function closeBucket() {
  state.currentBucket = null;
  state.currentPrefix = "";
  state.objects = [];
  state.prefixes = [];
  state.objToken = null;
  state.objError = null;
  state.deleteObjectConfirm = null;
  render();
}

export function navigatePrefix(projectId, prefix) {
  state.currentPrefix = prefix;
  state.objError = null;
  state.deleteObjectConfirm = null;
  loadObjects(projectId, true);
}

export function loadObjects(projectId, reset) {
  state.objectsLoading = true;
  if (reset) { state.objects = []; state.prefixes = []; state.objToken = null; }
  render();
  // Capture the view this request belongs to; a response that lands after the user
  // has navigated to a different bucket/folder must NOT overwrite or append to the
  // new view (out-of-order responses, stale "Load more").
  var reqBucket = state.currentBucket;
  var reqPrefix = state.currentPrefix;
  var path = objBase(projectId) + "/" + encodeURIComponent(state.currentBucket) + "/objects" +
    "?prefix=" + encodeURIComponent(state.currentPrefix) + "&max_keys=200";
  if (!reset && state.objToken) path += "&token=" + encodeURIComponent(state.objToken);
  objApi("GET", path).then(function(d) {
    if (reqBucket !== state.currentBucket || reqPrefix !== state.currentPrefix) return;
    d = d || {};
    if (reset) {
      state.objects = d.objects || [];
      state.prefixes = d.prefixes || [];
    } else {
      state.objects = state.objects.concat(d.objects || []);
      state.prefixes = state.prefixes.concat(d.prefixes || []);
    }
    state.objToken = d.is_truncated ? d.next_token : null;
    state.objectsLoading = false;
    render();
  }).catch(function(e) {
    if (reqBucket !== state.currentBucket || reqPrefix !== state.currentPrefix) return;
    state.objectsLoading = false;
    state.objError = e.message;
    render();
  });
}

export function uploadObject(projectId, file) {
  if (!file) return;
  state.objError = null;
  state.uploadBusy = true;
  render();
  // Bind the upload to the bucket/folder it targets, so a refresh after it lands
  // re-lists the right view even if the user has since navigated elsewhere.
  var upBucket = state.currentBucket;
  var upPrefix = state.currentPrefix;
  var key = upPrefix + file.name;
  var headers = {};
  if (state.token) headers["Authorization"] = "Bearer " + state.token;
  headers["Content-Type"] = file.type || "application/octet-stream";
  fetch(storageEndpoint() + objBase(projectId) + "/" + encodeURIComponent(upBucket) +
    "/object?key=" + encodeURIComponent(key), { method: "PUT", headers: headers, body: file })
    .then(function(res) {
      if (res.status === 401) { logout(); throw new Error("Session expired. Please sign in again."); }
      if (res.ok) return null;
      return res.json().then(function(d) {
        throw new Error((d && (d.error || d.message)) || "Upload failed (" + res.status + ")");
      });
    }).then(function() {
      state.uploadBusy = false;
      // Only refresh if the user is still viewing the folder we uploaded into.
      if (upBucket === state.currentBucket && upPrefix === state.currentPrefix) {
        loadObjects(projectId, true);
      } else {
        render();
      }
    }).catch(function(e) {
      state.uploadBusy = false;
      state.objError = e.message;
      render();
    });
}

export function deleteObject(projectId, key) {
  state.objError = null;
  state.deleteObjectConfirm = null;
  state.uploadBusy = true;
  render();
  objApi("DELETE", objBase(projectId) + "/" + encodeURIComponent(state.currentBucket) +
    "/object?key=" + encodeURIComponent(key)).then(function() {
    state.uploadBusy = false;
    loadObjects(projectId, true);
  }).catch(function(e) {
    state.uploadBusy = false;
    state.objError = e.message;
    render();
  });
}

// Authenticated download: fetch with the Bearer header (a plain link can't carry
// it), then save the returned blob via a transient object URL.
export function downloadObject(projectId, key) {
  state.objError = null;
  render();
  var headers = {};
  if (state.token) headers["Authorization"] = "Bearer " + state.token;
  fetch(storageEndpoint() + objBase(projectId) + "/" + encodeURIComponent(state.currentBucket) +
    "/object?key=" + encodeURIComponent(key) + "&download=1", { headers: headers })
    .then(function(res) {
      if (res.status === 401) { logout(); throw new Error("Session expired. Please sign in again."); }
      if (!res.ok) throw new Error("Download failed (" + res.status + ")");
      return res.blob();
    }).then(function(blob) {
      var url = URL.createObjectURL(blob);
      var a = document.createElement("a");
      a.href = url;
      a.download = key.split("/").pop() || "download";
      document.body.appendChild(a);
      a.click();
      document.body.removeChild(a);
      setTimeout(function() { URL.revokeObjectURL(url); }, 1000);
    }).catch(function(e) {
      state.objError = e.message;
      render();
    });
}
