//! The SigV4 S3 path: authenticate against the configured public host, bind the key
//! to its project, gate writes on quota + body caps, and dispatch into the engine.

use axum::{
    extract::Request,
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use jkbase_control::store::DEFAULT_QUOTA;
use jkbase_objectstore::{is_copy, sigv4, unsupported_param, unsupported_write_header};
use tower::ServiceExt; // oneshot
use tracing::warn;

use super::bucket_cors::apply_actual_cors;
use super::copy::refuse_unsigned;
use super::request::{
    is_bucket_create, is_complete_multipart, is_create_multipart, is_object_write, is_upload_part,
    limit_body, lower_headers, now_secs, object_key, parse_query, path_has_key, pct_decode,
    repeated_dispatch_param, seed_chunk_signer, set_canonical_path, wire_cap, write_len,
};
use super::slow::SigReq;
use super::slow::read_meter::{ReadScope, in_scope};
use super::{MAX_INFLIGHT_UPLOADS, ObjectStoreService};

impl ObjectStoreService {
    pub(super) async fn handle(&self, req: Request) -> Response {
        // --- 1. Authenticate (SigV4) against the CONFIGURED public host. The edge
        // proxy rewrites Host to the local backend, so we verify the signed host
        // ourselves; accept the bare public host AND its :443/:80 variants for SDKs/
        // CLIs that sign the port (fail-closed against any other host). ---
        let method = req.method().as_str().to_string();
        let path = pct_decode(req.uri().path());
        let query = parse_query(req.uri().query().unwrap_or(""));
        let now = now_secs();
        let is_presigned = query.iter().any(|(k, _)| k == "X-Amz-Signature");
        let header_auth = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let headers = lower_headers(&req);
        // The bucket is the first path segment (empty for the bucket-list root); the
        // `Origin` (if any) drives CORS stamping on the way out.
        let bucket = path
            .trim_start_matches('/')
            .split('/')
            .next()
            .unwrap_or("")
            .to_string();
        let origin = headers.get("origin").cloned();

        // --- 0. CORS preflight is ANONYMOUS (browsers never sign the OPTIONS): answer
        // it before the auth loop, resolving the target bucket's project from the
        // presigned credential (never verifying a signature). ---
        if method == "OPTIONS" {
            return self.handle_preflight(&bucket, &query, &headers).await;
        }

        let mut auth = Err("anonymous requests are not allowed".to_string());
        for host in self.host_candidates() {
            let lookup = |akid: &str| {
                self.control
                    .lookup_access_key(akid)
                    .ok()
                    .flatten()
                    .map(|k| k.secret_key)
            };
            auth = if is_presigned {
                sigv4::verify_presigned(&method, &host, &path, &query, lookup, now)
            } else if let Some(a) = header_auth.as_deref() {
                sigv4::verify_header(&method, &host, &path, &query, &headers, a, lookup, now)
            } else {
                break; // anonymous: no point trying other hosts
            };
            if auth.is_ok() {
                break;
            }
        }
        let access_key_id = match auth {
            Ok(k) => k,
            Err(e) => return s3_access_denied(&e),
        };
        if let Some(name) = repeated_dispatch_param(&query) {
            return s3_error(
                StatusCode::BAD_REQUEST,
                "InvalidArgument",
                &format!("query parameter {name} given more than once"),
            );
        }

        // Before anything is reserved or changed: a condition nobody checks is a write the client
        // asked not to make.
        let has_key = path_has_key(&path);
        // A parameter nobody acts on would make the request another one: `DELETE ?tagging` would
        // delete the object. A bucket's `?cors` is answered here (2b), not by the engine.
        let mut params = query.clone();
        params.retain(|(k, _)| has_key || k != "cors");
        if let Some(name) = unsupported_param(req.method(), &path, &params) {
            return s3_error(
                StatusCode::NOT_IMPLEMENTED,
                "NotImplemented",
                &format!("?{name} is not supported on this request"),
            );
        }
        if let Some(name) = unsupported_write_header(req.method(), has_key, &query, req.headers()) {
            return s3_error(
                StatusCode::NOT_IMPLEMENTED,
                "NotImplemented",
                &format!("{name} is not supported on this request"),
            );
        }

        let copies = is_copy(req.method(), has_key, req.headers());
        if copies {
            let auth = header_auth.as_deref().filter(|_| !is_presigned);
            if let Some(refusal) = refuse_unsigned(req.headers(), auth) {
                return refusal;
            }
        }

        // --- 2. Resolve the owning project from the key (authoritative tenancy). ---
        let key = match self.control.lookup_access_key(&access_key_id) {
            Ok(Some(k)) => k,
            _ => return s3_access_denied("unknown access key"),
        };
        let project_id = key.project_id.clone();

        // Re-bind to the project's CURRENT owner (mirrors the git-push token guard): a
        // key orphaned by a crash-interrupted teardown must not be honored once a
        // DIFFERENT tenant recreates the same-slug project. Fails closed if the project
        // is gone or the owner changed.
        // Checked UNDER the project's write gate, which is held to the end of this request
        // (P0-DEL-1): a delete can't remove the root while we're inside, and a request that
        // enters after it fails here.
        let Some(gate) = self.enter_owned(&project_id, &key.tenant_id).await else {
            return s3_access_denied("access key not valid for the current project owner");
        };

        let entry = match self.project_entry(&project_id).await {
            Ok(e) => e,
            Err(e) => {
                warn!(project = %project_id, error = %e, "object store open failed");
                return s3_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "InternalError",
                    "object store unavailable",
                );
            }
        };

        // --- 2b. Per-bucket CORS config CRUD (`?cors` subresource on `/{bucket}`).
        // Intercept BEFORE the quota logic below so a `PUT /{bucket}?cors` isn't mistaken
        // for a bucket create. Authenticated (owner-only) like any other S3 op. ---
        if !path_has_key(&path) && query.iter().any(|(k, _)| k == "cors") {
            return self.handle_bucket_cors(&method, &bucket, &entry, req).await;
        }

        let quota = self.control.get_quota(&project_id).unwrap_or(DEFAULT_QUOTA);

        // --- 2c. A server-side copy: its source is opened first, which tells what it will write.
        // Dropped on any refusal below, it leaves nothing. ---
        let (mut req, copy) = if copies {
            let opened = self.open_copy(&entry, &project_id, &gate, &path, &query, req);
            match opened.await {
                Ok((req, copy)) => (req, Some(copy)),
                Err(refusal) => return refusal,
            }
        } else {
            (req, None)
        };
        let len = copy.as_ref().map(|c| c.size()).or_else(|| write_len(&req));

        // --- 3-. Slow tier: decide the write's class and charge a slow one against its owner's
        // budget BEFORE any storage reservation (a refusal here has nothing to credit back). The
        // hold lives to the end of the request, past the engine's commit. ---
        let sig = SigReq {
            method: &method,
            path: &path,
            query: &query,
            is_presigned,
            len,
        };
        let _slow_hold = match self
            .slow_write_gate(&entry, &project_id, &key.tenant_id, sig, &quota, &mut req)
            .await
        {
            Ok(hold) => hold,
            Err(refusal) => return refusal.s3(),
        };

        // --- 3a. Cap bucket COUNT at create (PUT /{bucket}) via a lock-held reservation. ---
        let mut bucket_reserved = false;
        if is_bucket_create(&method, &path) {
            // Idempotent re-create of an EXISTING bucket must reach the engine (409
            // BucketAlreadyExists), NOT consume a reservation and report 409
            // TooManyBuckets when already at the bucket cap (residual #3).
            let bucket = path.trim_start_matches('/').split('/').next().unwrap_or("");
            if !entry.store.bucket_exists(bucket).await.unwrap_or(false) {
                if let Some(resp) = self.reserve_bucket(&entry, &project_id, &quota).await {
                    return resp;
                }
                bucket_reserved = true;
            }
        }

        // --- 3b. Cap concurrent in-flight multipart uploads (POST ?uploads). ---
        if is_create_multipart(&method, &query) {
            // Fail closed: a count-walk error counts as "at cap", not "empty".
            let inflight = entry
                .store
                .count_inflight_uploads(MAX_INFLIGHT_UPLOADS)
                .await
                .unwrap_or(MAX_INFLIGHT_UPLOADS);
            if inflight >= MAX_INFLIGHT_UPLOADS {
                return s3_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "SlowDown",
                    "too many in-flight multipart uploads; complete or abort some first",
                );
            }
        }

        // --- 3c. Gate byte-adding writes against the storage + object-count caps, NET
        // of any object being overwritten: a re-PUT of an existing key adds no new
        // object and only its size DELTA in bytes, so the common "re-PUT same key"
        // pattern can't false-trip the cap. `reservation` = (reserved_bytes, +object?)
        // for credit-back; `body_cap` always caps the stream at the FULL declared length
        // (the unsigned Content-Length) regardless of the net reservation, and a framed one at
        // what that length may take on the wire. ---
        let mut reservation: Option<(u64, bool)> = None;
        let mut body_cap: Option<u64> = None;
        if is_object_write(&method, &path) {
            let len = match len {
                Some(l) => l,
                None => {
                    return s3_error(
                        StatusCode::LENGTH_REQUIRED,
                        "MissingContentLength",
                        "object writes require a Content-Length",
                    );
                }
            };
            body_cap = Some(wire_cap(&req, len));
            // (With a presigned URL a header would be there unverified.)
            if let Some(a) = header_auth.as_deref().filter(|_| !is_presigned) {
                seed_chunk_signer(&mut req, a, &key.secret_key);
            }
            if is_upload_part(&query) {
                // A part adds bytes but is not (yet) a new object.
                if let Some(resp) = self
                    .refresh_and_reserve(&entry, &project_id, len, false, &quota)
                    .await
                {
                    return resp;
                }
                reservation = Some((len, false));
            } else {
                // Plain PUT: reserve only the NET delta vs any existing object at the key.
                let existing = match object_key(&path) {
                    Some((b, k)) => entry.store.object_size(b, k).await.ok().flatten(),
                    None => None,
                };
                let adds_object = existing.is_none();
                let net_bytes = len.saturating_sub(existing.unwrap_or(0));
                if let Some(resp) = self
                    .refresh_and_reserve(&entry, &project_id, net_bytes, adds_object, &quota)
                    .await
                {
                    return resp;
                }
                reservation = Some((net_bytes, adds_object));
            }
        } else if is_complete_multipart(&method, &query) {
            // CompleteMultipart materializes one object (its bytes were counted as
            // parts); an overwrite of an existing key adds no new object.
            let adds_object = match object_key(&path) {
                Some((b, k)) => entry.store.object_size(b, k).await.ok().flatten().is_none(),
                None => true,
            };
            if let Some(resp) = self
                .refresh_and_reserve(&entry, &project_id, 0, adds_object, &quota)
                .await
            {
                return resp;
            }
            reservation = Some((0, adds_object));
        }

        // --- 4. Serve from the project's own store. Route on the SAME canonical path
        // the signature covered (re-encode the verified, pct-decoded path) so a crafted
        // `%2F` can't sign one key yet route another. Cap the body to the FULL declared
        // length: it is NOT a signed header and the engine streams to EOF, so without
        // this a client could declare 1 byte and stream unbounded onto the shared disk.
        // Exceeding the cap errors the body mid-stream → the engine aborts the write.
        let req = set_canonical_path(req, &path);
        let req = match body_cap {
            // Cap at the FULL declared length, INCLUDING 0: a write that declares
            // Content-Length: 0 (reserving nothing) but then streams bytes must be
            // aborted, not allowed to write unbounded onto the shared disk.
            Some(len) => limit_body(req, len),
            None => req,
        };
        let resp = if let Some(copy) = copy {
            self.run_copy(&project_id, &quota, &gate, copy).await
        } else {
            let app = jkbase_objectstore::router(entry.store.clone());
            // A moved object's provider fetches report to this request (`slow::read_meter`), held
            // to what is left of the month's read cap until the gate below charges the read.
            let scope = ReadScope::new(quota.slow_read_bytes_per_month);
            // A delete draining the project aborts the request exactly as a client disconnect
            // would (the engine is cancel-safe: an unfinished write never commits).
            let resp = tokio::select! {
                r = in_scope(scope.clone(), app.oneshot(req)) => match r {
                    Ok(resp) => resp,
                    Err(e) => match e {}, // Router error is Infallible
                },
                () = gate.draining() => s3_error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "ServiceUnavailable",
                    "the project is being deleted",
                ),
            };
            // A slow object's GET is capped and metered, its signed link's life checked, before a
            // byte of its body is read.
            self.gate_slow_read(&project_id, &quota, sig, resp, &scope)
        };

        // --- 5. Reconcile the reservation against the outcome. ---
        if let Some((len, had_object)) = reservation
            && !resp.status().is_success()
        {
            // The write didn't land — credit the reservation back immediately.
            self.release_reservation(&entry, len, had_object);
        }
        if bucket_reserved && !resp.status().is_success() {
            self.release_bucket_reservation(&entry);
        }
        if method == "DELETE" && resp.status().is_success() {
            // A successful DELETE freed something — an object/AbortMultipartUpload
            // (bytes + object count) OR a bucket (bucket count). Re-walk on the next
            // request so the freed capacity is credited promptly, not after the TTL.
            // (Previously only object deletes invalidated; a bucket delete left the
            // bucket count stale until the next ≤TTL re-walk — residual #2.)
            self.invalidate_usage_sample(&entry);
        }

        // --- 6. Stamp CORS onto the ACTUAL response when the request carried an Origin
        // the bucket's policy allows. Both auth paths (SigV4 header + presigned) converge
        // here, so this covers simple GETs (no preflight) and the real request after a
        // preflight, incl. error responses (so the browser can read a 404). ---
        let mut resp = resp;
        if let Some(origin) = &origin
            && let Ok(Some(cfg)) = entry.store.get_bucket_cors(&bucket).await
            && let Some(grant) = cfg.match_actual(origin, &method)
        {
            apply_actual_cors(resp.headers_mut(), &grant);
        }
        resp
    }

    /// Host values to try when verifying the signed `host`: the configured public
    /// host plus the `:443`/`:80` variants some SDKs/CLIs sign.
    fn host_candidates(&self) -> [String; 3] {
        [
            self.public_host.clone(),
            format!("{}:443", self.public_host),
            format!("{}:80", self.public_host),
        ]
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub(super) fn xml_ok(body: String) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/xml")],
        body,
    )
        .into_response()
}

pub(super) fn s3_error(status: StatusCode, code: &str, msg: &str) -> Response {
    let body = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>{code}</Code><Message>{}</Message></Error>",
        xml_escape(msg)
    );
    (status, [(header::CONTENT_TYPE, "application/xml")], body).into_response()
}

pub(super) fn s3_access_denied(msg: &str) -> Response {
    s3_error(StatusCode::FORBIDDEN, "AccessDenied", msg)
}
