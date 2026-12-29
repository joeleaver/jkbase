//! Multipart uploads and their staged parts.

use super::*;

impl Index {
    /// Create the upload row; with `keep_existing`, an existing row is left as is
    /// (migration).
    pub fn create_upload(
        &self,
        bucket: &str,
        upload_id: &str,
        info: &UploadInfo,
        keep_existing: bool,
    ) -> Result<()> {
        self.write(|w| {
            require_bucket(w, bucket)?;
            let mut t = w.open_table(UPLOADS)?;
            let k = upload_key(bucket, upload_id);
            if !(keep_existing && t.get(k.as_slice())?.is_some()) {
                t.insert(k.as_slice(), json(info).as_slice())?;
            }
            Ok(())
        })
    }

    pub fn upload_exists(&self, bucket: &str, upload_id: &str) -> Result<bool> {
        let r = self.db.begin_read()?;
        if r.open_table(BUCKETS)?.get(bucket)?.is_none() {
            return Err(ObjectError::NoSuchBucket(bucket.to_string()));
        }
        Ok(r.open_table(UPLOADS)?
            .get(upload_key(bucket, upload_id).as_slice())?
            .is_some())
    }

    /// An upload's class and the bytes staged in all its parts so far: what completing it
    /// could add to the class's tier at most (a complete lists some or all of them).
    pub fn upload_tier(&self, bucket: &str, upload_id: &str) -> Result<(StorageClass, u64)> {
        let r = self.db.begin_read()?;
        if r.open_table(BUCKETS)?.get(bucket)?.is_none() {
            return Err(ObjectError::NoSuchBucket(bucket.to_string()));
        }
        let info: UploadInfo = match r
            .open_table(UPLOADS)?
            .get(upload_key(bucket, upload_id).as_slice())?
        {
            Some(v) => serde_json::from_slice(v.value())
                .map_err(|_| ObjectError::CorruptMeta(upload_id.to_string()))?,
            None => return Err(ObjectError::NoSuchUpload(upload_id.to_string())),
        };
        let (lo, hi) = upload_part_range(upload_id);
        let mut staged = 0u64;
        for item in r.open_table(PARTS)?.range(lo.as_slice()..hi.as_slice())? {
            let (_, v) = item?;
            let row: PartRow = serde_json::from_slice(v.value())
                .map_err(|_| ObjectError::CorruptMeta(upload_id.to_string()))?;
            staged = staged.saturating_add(row.size);
        }
        Ok((info.storage_class, staged))
    }

    /// Record part `part` of an upload, retiring a part it replaces (S3 lets a client
    /// re-upload a part number).
    pub fn commit_part(
        &self,
        bucket: &str,
        upload_id: &str,
        part: u32,
        row: &PartRow,
        now: u64,
    ) -> Result<Retired> {
        self.write(|w| {
            require_upload(w, bucket, upload_id)?;
            let k = part_key(upload_id, part);
            {
                let parts = w.open_table(PARTS)?;
                if parts.get(k.as_slice())?.is_none() && parts.len()? >= MAX_STAGED_PARTS {
                    return Err(ObjectError::InvalidArgument(format!(
                        "more than {MAX_STAGED_PARTS} parts are staged in unfinished uploads; \
                         complete or abort some first"
                    )));
                }
            }
            take_pending(w, std::iter::once(row.segment.as_str()))?;
            let old = w
                .open_table(PARTS)?
                .insert(k.as_slice(), json(row).as_slice())?
                .map(|v| v.value().to_vec());
            let mut retired = Retired::default();
            if let Some(old) = old
                && let Ok(old) = serde_json::from_slice::<PartRow>(&old)
            {
                retire_local(w, &old.segment, now, &mut retired)?;
            }
            Ok(retired)
        })
    }

    /// Complete an upload: the object's segments ARE the listed parts' segments, in
    /// order — no byte is copied. As in S3, every listed part but the last must be at
    /// least [`MIN_PART_SIZE`]; a refused complete changes nothing, so the client can
    /// retry. Parts uploaded but not listed are retired. The etag is S3's
    /// `md5(concat of part md5s)-<count>`.
    pub fn complete_upload(
        &self,
        bucket: &str,
        key: &str,
        upload_id: &str,
        part_numbers: &[u32],
        opts: CompleteOptions,
        now: u64,
    ) -> Result<(ObjectMeta, Retired)> {
        self.write(|w| {
            let info = require_upload(w, bucket, upload_id)?;
            if info.key != key {
                return Err(ObjectError::InvalidArgument(
                    "key does not match upload".into(),
                ));
            }
            if opts.create_only {
                objects::free_name(&w.open_table(OBJECTS)?, bucket, key)?;
            }
            if part_numbers.is_empty() {
                return Err(ObjectError::InvalidArgument("no parts".into()));
            }
            if part_numbers.windows(2).any(|p| p[0] >= p[1]) {
                return Err(ObjectError::InvalidPartOrder);
            }
            let (lo, hi) = upload_part_range(upload_id);
            let mut staged: BTreeMap<u32, PartRow> = BTreeMap::new();
            for item in w.open_table(PARTS)?.range(lo.as_slice()..hi.as_slice())? {
                let (k, v) = item?;
                let Ok(pn) = <[u8; 4]>::try_from(&k.value()[lo.len()..]) else {
                    continue;
                };
                let row: PartRow = serde_json::from_slice(v.value())
                    .map_err(|_| ObjectError::CorruptMeta(upload_id.to_string()))?;
                staged.insert(u32::from_be_bytes(pn), row);
            }
            let mut concat = Md5::new();
            let mut segments = Vec::with_capacity(part_numbers.len());
            for (i, &pn) in part_numbers.iter().enumerate() {
                let Some(row) = staged.remove(&pn) else {
                    return Err(ObjectError::InvalidArgument(format!("missing part {pn}")));
                };
                if row.size < MIN_PART_SIZE && i + 1 < part_numbers.len() {
                    return Err(ObjectError::EntityTooSmall(pn));
                }
                concat.update(unhex(&row.md5));
                segments.push(SegRef::local(row.segment, row.size));
            }
            // Checked in the commit's own transaction, so a part landing after the embedding
            // server read the upload's total can't slip past what it charged.
            let size: u64 = segments.iter().map(|s| s.size).sum();
            if let Some(allowed) = opts.slow_allowance
                && !info.storage_class.is_standard()
                && size > allowed
            {
                return Err(ObjectError::SlowAllowanceExceeded { size, allowed });
            }
            // The listed parts now belong to the object; dropping the upload retires the
            // ones uploaded but not listed.
            let mut parts = w.open_table(PARTS)?;
            for &pn in part_numbers {
                parts.remove(part_key(upload_id, pn).as_slice())?;
            }
            drop(parts);
            let mut retired = Retired::default();
            drop_upload(w, bucket, upload_id, now, &mut retired)?;
            let meta = ObjectMeta {
                key: key.to_string(),
                size,
                etag: format!("{}-{}", hex(&concat.finalize()), part_numbers.len()),
                content_type: info.content_type,
                last_modified: now,
                cache_control: info.cache_control,
                storage_class: info.storage_class,
                sha256: None,
            };
            let old = replace_object(w, &obj_key(bucket, key), Some((&meta, &segments)))?;
            retire_segments(w, &old, now, &mut retired)?;
            Ok((meta, retired))
        })
    }

    pub fn abort_upload(&self, bucket: &str, upload_id: &str, now: u64) -> Result<Retired> {
        self.write(|w| {
            require_upload(w, bucket, upload_id)?;
            let mut retired = Retired::default();
            drop_upload(w, bucket, upload_id, now, &mut retired)?;
            Ok(retired)
        })
    }

    pub fn list_uploads(&self, bucket: &str) -> Result<Vec<MultipartUpload>> {
        let r = self.db.begin_read()?;
        if r.open_table(BUCKETS)?.get(bucket)?.is_none() {
            return Err(ObjectError::NoSuchBucket(bucket.to_string()));
        }
        let (lo, hi) = bucket_range(bucket);
        let mut out = Vec::new();
        for item in r.open_table(UPLOADS)?.range(lo.as_slice()..hi.as_slice())? {
            let (k, v) = item?;
            let Ok(info) = serde_json::from_slice::<UploadInfo>(v.value()) else {
                continue;
            };
            out.push(MultipartUpload {
                upload_id: String::from_utf8_lossy(&k.value()[lo.len()..]).into_owned(),
                key: info.key,
                initiated: info.initiated,
            });
        }
        Ok(out)
    }

    /// Abort up to `limit` uploads initiated at or before `threshold`, stopping once
    /// [`SWEEP_PART_ROWS`] parts have been retired; returns how many and the segments that
    /// retired. What is left waits for the next sweep.
    pub fn abort_uploads_before(
        &self,
        threshold: u64,
        now: u64,
        limit: usize,
    ) -> Result<(usize, Retired)> {
        self.write(|w| {
            let mut stale = Vec::new();
            for item in w.open_table(UPLOADS)?.iter()? {
                let (k, v) = item?;
                let initiated =
                    serde_json::from_slice::<UploadInfo>(v.value()).map_or(0, |i| i.initiated);
                if initiated <= threshold {
                    stale.push(k.value().to_vec());
                    if stale.len() == limit {
                        break;
                    }
                }
            }
            let mut retired = Retired::default();
            let mut aborted = 0;
            for k in &stale {
                if retired.len() >= SWEEP_PART_ROWS {
                    break;
                }
                let Some(nul) = k.iter().position(|&b| b == 0) else {
                    continue;
                };
                let bucket = String::from_utf8_lossy(&k[..nul]).into_owned();
                let upload_id = String::from_utf8_lossy(&k[nul + 1..]).into_owned();
                drop_upload(w, &bucket, &upload_id, now, &mut retired)?;
                aborted += 1;
            }
            Ok((aborted, retired))
        })
    }

    pub fn upload_count(&self) -> Result<u64> {
        let r = self.db.begin_read()?;
        Ok(r.open_table(UPLOADS)?.len()?)
    }
}

/// Remove an upload and every part still staged under it, retiring their segments.
fn drop_upload(
    w: &WriteTransaction,
    bucket: &str,
    upload_id: &str,
    now: u64,
    out: &mut Retired,
) -> Result<()> {
    let mut parts = w.open_table(PARTS)?;
    let (lo, hi) = upload_part_range(upload_id);
    let mut doomed = Vec::new();
    for item in parts.range(lo.as_slice()..hi.as_slice())? {
        let (k, v) = item?;
        let seg = serde_json::from_slice::<PartRow>(v.value())
            .ok()
            .map(|r| r.segment);
        doomed.push((k.value().to_vec(), seg));
    }
    for (k, seg) in doomed {
        parts.remove(k.as_slice())?;
        if let Some(seg) = seg {
            retire_local(w, &seg, now, out)?;
        }
    }
    w.open_table(UPLOADS)?
        .remove(upload_key(bucket, upload_id).as_slice())?;
    Ok(())
}
