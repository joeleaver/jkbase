//! ListObjectsV2 over the index.

use super::*;

impl Index {
    /// ListObjectsV2 over the index — see [`crate::ObjectStore::list_v2`] for semantics.
    /// A range scan from `max(prefix, start_after)`: after emitting folder `f` the scan
    /// seeks to `f ++ 0xFF`, past every key under it (no UTF-8 key contains `0xFF`), so a
    /// folder with a million keys costs one step. Reads at most `max_keys + 1` rows.
    pub fn list(
        &self,
        bucket: &str,
        prefix: &str,
        delimiter: Option<&str>,
        start_after: Option<&str>,
        max_keys: usize,
    ) -> Result<ListV2Page> {
        let r = self.db.begin_read()?;
        if r.open_table(BUCKETS)?.get(bucket)?.is_none() {
            return Err(ObjectError::NoSuchBucket(bucket.to_string()));
        }
        let t = r.open_table(OBJECTS)?;
        let base = obj_key(bucket, "");
        let (_, hi) = bucket_range(bucket);
        let delimiter = delimiter.filter(|d| !d.is_empty());
        let skip = |entry: &str| start_after.is_some_and(|sa| entry <= sa);

        let from = match start_after {
            Some(sa) if sa > prefix => sa,
            _ => prefix,
        };
        let mut lo = [base.as_slice(), from.as_bytes()].concat();
        // (sort key, metadata for an object / None for a folded folder)
        let mut entries: Vec<(String, Option<ObjectMeta>)> = Vec::new();
        'scan: loop {
            let mut resume = None;
            for item in t.range(lo.as_slice()..hi.as_slice())? {
                let (k, v) = item?;
                let Ok(key) = std::str::from_utf8(&k.value()[base.len()..]) else {
                    continue;
                };
                if !key.starts_with(prefix) {
                    break 'scan; // sorted: every later key is past the prefix too
                }
                let folder = delimiter.and_then(|d| {
                    key[prefix.len()..]
                        .find(d)
                        .map(|i| &key[..prefix.len() + i + d.len()])
                });
                if let Some(folder) = folder {
                    if !skip(folder) {
                        entries.push((folder.to_string(), None));
                    }
                    resume = Some([base.as_slice(), folder.as_bytes(), &[0xFF]].concat());
                    if entries.len() > max_keys {
                        break 'scan;
                    }
                    break;
                }
                if skip(key) {
                    continue;
                }
                let meta: ObjectMeta = serde_json::from_slice(v.value())
                    .map_err(|_| ObjectError::CorruptMeta(key.to_string()))?;
                entries.push((key.to_string(), Some(meta)));
                if entries.len() > max_keys {
                    break 'scan;
                }
            }
            match resume {
                Some(next) => lo = next,
                None => break,
            }
        }

        let is_truncated = entries.len() > max_keys;
        entries.truncate(max_keys);
        let next_continuation_token = if is_truncated {
            entries.last().map(|(k, _)| k.clone())
        } else {
            None
        };
        let mut objects = Vec::new();
        let mut common_prefixes = Vec::new();
        for (sort_key, meta) in entries {
            match meta {
                Some(meta) => objects.push(meta),
                None => common_prefixes.push(sort_key),
            }
        }
        Ok(ListV2Page {
            objects,
            common_prefixes,
            is_truncated,
            next_continuation_token,
        })
    }
}
