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
                // Every write lands local; only a move makes a segment remote.
                if row.segments.iter().any(|s| s.remote.is_some()) {
                    return Err(ObjectError::InvalidArgument(
                        "a new object's segments must be local".into(),
                    ));
                }
                take_pending(w, row.segments.iter().map(|s| s.id.as_str()))?;
                let k = obj_key(bucket, &row.meta.key);
                let old = replace_object(w, &k, Some((&row.meta, &row.segments)))?;
                retire_segments(w, &old, now, &mut retired)?;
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
