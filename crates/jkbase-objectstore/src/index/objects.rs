//! Object rows: metadata, manifests, commits and deletes.

use super::*;

impl Index {
    pub fn get_meta(&self, bucket: &str, key: &str) -> Result<ObjectMeta> {
        let r = self.db.begin_read()?;
        if r.open_table(BUCKETS)?.get(bucket)?.is_none() {
            return Err(ObjectError::NoSuchBucket(bucket.to_string()));
        }
        let v = r
            .open_table(OBJECTS)?
            .get(obj_key(bucket, key).as_slice())?
            .ok_or_else(|| ObjectError::NoSuchKey(key.to_string()))?;
        serde_json::from_slice(v.value()).map_err(|_| ObjectError::CorruptMeta(key.to_string()))
    }

    /// Metadata and manifest, read in one snapshot.
    pub fn get_object(&self, bucket: &str, key: &str) -> Result<ObjectRow> {
        let r = self.db.begin_read()?;
        if r.open_table(BUCKETS)?.get(bucket)?.is_none() {
            return Err(ObjectError::NoSuchBucket(bucket.to_string()));
        }
        let k = obj_key(bucket, key);
        let corrupt = || ObjectError::CorruptMeta(key.to_string());
        let meta = r
            .open_table(OBJECTS)?
            .get(k.as_slice())?
            .ok_or_else(|| ObjectError::NoSuchKey(key.to_string()))?;
        let meta: ObjectMeta = serde_json::from_slice(meta.value()).map_err(|_| corrupt())?;
        let segments = r
            .open_table(MANIFESTS)?
            .get(k.as_slice())?
            .ok_or_else(corrupt)?;
        let segments = serde_json::from_slice(segments.value()).map_err(|_| corrupt())?;
        Ok(ObjectRow { meta, segments })
    }

    /// [`ObjectError::AlreadyExists`] if anything has the name, readable or not.
    pub fn refuse_existing(&self, bucket: &str, key: &str) -> Result<()> {
        let r = self.db.begin_read()?;
        free_name(&r.open_table(OBJECTS)?, bucket, key)
    }

    /// [`commit_object`](Self::commit_object), only if nothing has the name: looked up in the
    /// transaction that takes it.
    pub fn create_object(&self, bucket: &str, row: &ObjectRow, now: u64) -> Result<Retired> {
        self.write(|w| {
            require_bucket(w, bucket)?;
            free_name(&w.open_table(OBJECTS)?, bucket, &row.meta.key)?;
            let mut retired = Retired::default();
            commit_row(w, bucket, row, now, &mut retired)?;
            Ok(retired)
        })
    }

    /// Record the content's SHA-256 for the version of `bucket/key` whose segments are `of`;
    /// `false` if that is no longer the object. Segment ids are never used twice and a segment
    /// never changes, so the same ids are the same bytes.
    ///
    /// Not a change of the object: it goes past [`replace_object`], so no backup sends it again.
    pub fn record_sha256(
        &self,
        bucket: &str,
        key: &str,
        of: &[SegRef],
        sha256: &str,
    ) -> Result<bool> {
        self.write(|w| {
            let k = obj_key(bucket, key);
            let manifests = w.open_table(MANIFESTS)?;
            let now = manifests
                .get(k.as_slice())?
                .and_then(|v| segments_of(v.value()));
            if !now.is_some_and(|now| now.iter().map(|s| &s.id).eq(of.iter().map(|s| &s.id))) {
                return Ok(false);
            }
            let mut objects = w.open_table(OBJECTS)?;
            let meta = objects.get(k.as_slice())?.map(|v| v.value().to_vec());
            let meta = meta.ok_or_else(|| ObjectError::NoSuchKey(key.to_string()))?;
            let mut meta: ObjectMeta = serde_json::from_slice(&meta)
                .map_err(|_| ObjectError::CorruptMeta(key.to_string()))?;
            meta.sha256 = Some(sha256.to_string());
            objects.insert(k.as_slice(), json(&meta).as_slice())?;
            Ok(true)
        })
    }

    /// Make `row` the object at `bucket/row.meta.key`, consuming its pending segments and
    /// retiring whatever it replaces.
    pub fn commit_object(&self, bucket: &str, row: &ObjectRow, now: u64) -> Result<Retired> {
        self.commit_objects(bucket, std::slice::from_ref(row), now)
    }

    /// [`commit_object`](Self::commit_object) for many rows in one transaction (one
    /// fsync) — the migration's batch.
    pub fn commit_objects(&self, bucket: &str, rows: &[ObjectRow], now: u64) -> Result<Retired> {
        self.write(|w| {
            require_bucket(w, bucket)?;
            let mut retired = Retired::default();
            for row in rows {
                commit_row(w, bucket, row, now, &mut retired)?;
            }
            Ok(retired)
        })
    }

    /// Idempotent: a missing key is not an error (S3 semantics).
    pub fn delete_object(&self, bucket: &str, key: &str, now: u64) -> Result<Retired> {
        self.write(|w| {
            require_bucket(w, bucket)?;
            let old = replace_object(w, &obj_key(bucket, key), None)?;
            let mut retired = Retired::default();
            retire_segments(w, &old, now, &mut retired)?;
            Ok(retired)
        })
    }

    /// `(buckets, objects)` — O(1): redb keeps each table's length.
    pub fn counts(&self) -> Result<(u64, u64)> {
        let r = self.db.begin_read()?;
        Ok((r.open_table(BUCKETS)?.len()?, r.open_table(OBJECTS)?.len()?))
    }
}

/// Refuse a name that is taken.
pub(super) fn free_name(
    objects: &impl ReadableTable<&'static [u8], &'static [u8]>,
    bucket: &str,
    key: &str,
) -> Result<()> {
    match objects.get(obj_key(bucket, key).as_slice())? {
        Some(_) => Err(ObjectError::AlreadyExists(key.to_string())),
        None => Ok(()),
    }
}

fn commit_row(
    w: &WriteTransaction,
    bucket: &str,
    row: &ObjectRow,
    now: u64,
    retired: &mut Retired,
) -> Result<()> {
    // Every write lands local; only a move makes a segment remote.
    if row.segments.iter().any(|s| s.remote.is_some()) {
        return Err(ObjectError::InvalidArgument(
            "a new object's segments must be local".into(),
        ));
    }
    take_pending(w, row.segments.iter().map(|s| s.id.as_str()))?;
    let k = obj_key(bucket, &row.meta.key);
    let old = replace_object(w, &k, Some((&row.meta, &row.segments)))?;
    retire_segments(w, &old, now, retired)
}
