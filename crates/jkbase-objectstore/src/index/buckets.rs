//! Bucket rows and their CORS config. Each change bumps the copy seq: a copy holds the bucket
//! rows, so an hourly copy must not be skipped as unchanged after one.

use super::backup::bump_copy_seq;
use super::*;

fn bump(w: &WriteTransaction) -> Result<()> {
    bump_copy_seq(&mut w.open_table(META)?)
}

impl Index {
    pub fn create_bucket(&self, bucket: &str, now: u64) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(BUCKETS)?;
            if t.get(bucket)?.is_some() {
                return Err(ObjectError::BucketAlreadyExists(bucket.to_string()));
            }
            let row = BucketRow {
                created: now,
                cors: None,
            };
            t.insert(bucket, json(&row).as_slice())?;
            bump(w)
        })
    }

    /// Create `bucket` if absent (migration); keeps an existing row as is.
    pub fn ensure_bucket(&self, bucket: &str, created: u64) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(BUCKETS)?;
            if t.get(bucket)?.is_none() {
                let row = BucketRow {
                    created,
                    cors: None,
                };
                t.insert(bucket, json(&row).as_slice())?;
                bump(w)?;
            }
            Ok(())
        })
    }

    /// S3 refuses to delete a bucket holding objects or unfinished multipart uploads.
    pub fn delete_bucket(&self, bucket: &str) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(BUCKETS)?;
            if t.remove(bucket)?.is_none() {
                return Err(ObjectError::NoSuchBucket(bucket.to_string()));
            }
            let (lo, hi) = bucket_range(bucket);
            let occupied = w
                .open_table(OBJECTS)?
                .range(lo.as_slice()..hi.as_slice())?
                .next()
                .is_some()
                || w.open_table(UPLOADS)?
                    .range(lo.as_slice()..hi.as_slice())?
                    .next()
                    .is_some();
            if occupied {
                return Err(ObjectError::BucketNotEmpty(bucket.to_string()));
            }
            bump(w)
        })
    }

    pub fn list_buckets(&self) -> Result<Vec<String>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(BUCKETS)?;
        let mut out = Vec::new();
        for item in t.iter()? {
            out.push(item?.0.value().to_string());
        }
        Ok(out)
    }

    pub fn bucket_exists(&self, bucket: &str) -> Result<bool> {
        let r = self.db.begin_read()?;
        Ok(r.open_table(BUCKETS)?.get(bucket)?.is_some())
    }

    pub fn get_cors(&self, bucket: &str) -> Result<Option<CorsConfig>> {
        let r = self.db.begin_read()?;
        let t = r.open_table(BUCKETS)?;
        Ok(t.get(bucket)?
            .and_then(|v| serde_json::from_slice::<BucketRow>(v.value()).ok())
            .and_then(|row| row.cors))
    }

    /// Set (or with `None`, clear) the bucket's CORS config. Clearing a missing bucket is
    /// a no-op; setting one is `NoSuchBucket`.
    pub fn set_cors(&self, bucket: &str, cors: Option<CorsConfig>) -> Result<()> {
        self.write(|w| {
            let mut t = w.open_table(BUCKETS)?;
            let Some(mut row) = t
                .get(bucket)?
                .map(|v| serde_json::from_slice::<BucketRow>(v.value()).unwrap_or_default())
            else {
                return match cors {
                    Some(_) => Err(ObjectError::NoSuchBucket(bucket.to_string())),
                    None => Ok(()),
                };
            };
            row.cors = cors;
            t.insert(bucket, json(&row).as_slice())?;
            bump(w)
        })
    }
}
