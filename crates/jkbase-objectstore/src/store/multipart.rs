use super::*;

/// At most this many stale uploads are aborted per store per sweep.
const SWEEP_UPLOADS: usize = 1_000;

impl ObjectStore {
    // ---- multipart upload -------------------------------------------------

    /// Initiate a multipart upload; returns the opaque upload id.
    pub async fn create_multipart(
        &self,
        bucket: &str,
        key: &str,
        content_type: &str,
        cache_control: Option<&str>,
    ) -> Result<String> {
        self.create_multipart_with(
            bucket,
            key,
            content_type,
            cache_control,
            StorageClass::Standard,
        )
        .await
    }

    /// [`create_multipart`](Self::create_multipart) in `storage_class`, which the
    /// completed object takes.
    pub async fn create_multipart_with(
        &self,
        bucket: &str,
        key: &str,
        content_type: &str,
        cache_control: Option<&str>,
        storage_class: StorageClass,
    ) -> Result<String> {
        validate_key(key)?;
        validate_bucket(bucket)?;
        let upload_id = new_id();
        let info = UploadInfo {
            key: key.to_string(),
            content_type: content_type.to_string(),
            initiated: now_secs(),
            cache_control: cache_control.map(str::to_string),
            storage_class,
        };
        let (bucket, uid) = (bucket.to_string(), upload_id.clone());
        self.inner
            .ixw(move |ix| ix.create_upload(&bucket, &uid, &info, false))
            .await?;
        Ok(upload_id)
    }

    /// The upload's storage class and the bytes staged in its parts so far — what the
    /// embedding server charges a complete against its slow budget before letting it
    /// through (the class was fixed at initiate; parts ignore the header, as in S3).
    pub async fn upload_tier(&self, bucket: &str, upload_id: &str) -> Result<(StorageClass, u64)> {
        self.check_names(bucket, None, Some(upload_id)).await?;
        let (b, u) = (bucket.to_string(), upload_id.to_string());
        self.inner.ix(move |ix| ix.upload_tier(&b, &u)).await
    }

    /// Upload one part (number 1..=10000), streamed; returns its hex-MD5 etag.
    ///
    /// `expected_sha256`: same semantics as `put_object`.
    ///
    /// Note: `aws-chunked` bodies are stored raw / not de-framed.
    pub async fn upload_part<R: AsyncRead + Unpin>(
        &self,
        bucket: &str,
        upload_id: &str,
        part_number: u32,
        reader: R,
        expected_sha256: Option<&str>,
    ) -> Result<String> {
        self.upload_part_capped(
            bucket,
            upload_id,
            part_number,
            reader,
            expected_sha256,
            None,
        )
        .await
    }

    /// What refuses a part before its body is read.
    pub(crate) async fn check_part(
        &self,
        bucket: &str,
        upload_id: &str,
        part_number: u32,
    ) -> Result<()> {
        if !(1..=10_000).contains(&part_number) {
            return Err(ObjectError::InvalidArgument(format!(
                "part number {part_number}"
            )));
        }
        self.check_names(bucket, None, Some(upload_id)).await?;
        let (b, u) = (bucket.to_string(), upload_id.to_string());
        if !self.inner.ix(move |ix| ix.upload_exists(&b, &u)).await? {
            return Err(ObjectError::NoSuchUpload(upload_id.to_string()));
        }
        Ok(())
    }

    /// Like [`upload_part`], but `declared_len` sizes the per-part upload deadline
    /// (see [`upload_deadline`]) for large parts over a slow link.
    pub async fn upload_part_capped<R: AsyncRead + Unpin>(
        &self,
        bucket: &str,
        upload_id: &str,
        part_number: u32,
        mut reader: R,
        expected_sha256: Option<&str>,
        declared_len: Option<u64>,
    ) -> Result<String> {
        self.check_part(bucket, upload_id, part_number).await?;
        let (pending, written) = self
            .write_segment(&mut reader, expected_sha256, declared_len)
            .await?;
        let row = PartRow {
            segment: pending.id().to_string(),
            size: written.size,
            md5: hex(&written.md5),
        };
        let etag = row.md5.clone();
        let (b, u) = (bucket.to_string(), upload_id.to_string());
        // Aborted (or completed) while the part streamed: the segment is let go.
        self.commit_with(pending, move |ix| {
            Ok(((), ix.commit_part(&b, &u, part_number, &row, now_secs())?))
        })
        .await?;
        Ok(etag)
    }

    /// Complete a multipart upload. The object is the listed parts' segments in order —
    /// no byte is copied — with the S3 multipart etag `md5(concat of the part md5s)-<count>`.
    /// As in S3, parts must be listed in ascending order and every part but the last
    /// must be at least 5 MiB.
    pub async fn complete_multipart(
        &self,
        bucket: &str,
        key: &str,
        upload_id: &str,
        part_numbers: &[u32],
    ) -> Result<ObjectMeta> {
        let opts = CompleteOptions::default();
        self.complete_multipart_with(bucket, key, upload_id, part_numbers, opts)
            .await
    }

    /// [`complete_multipart`](Self::complete_multipart) under conditions, all checked inside the
    /// commit: no part landing after the server's read can add uncharged bytes, and no name taken
    /// meanwhile is replaced.
    ///
    /// The object has no SHA-256 yet: the parts' don't add up to the whole's, and reading it all
    /// back here would hold the client for as long. [`hash_later`](Self::hash_later) records it.
    pub async fn complete_multipart_with(
        &self,
        bucket: &str,
        key: &str,
        upload_id: &str,
        part_numbers: &[u32],
        opts: CompleteOptions,
    ) -> Result<ObjectMeta> {
        validate_key(key)?;
        self.check_names(bucket, None, Some(upload_id)).await?;
        let (b, k, u) = (bucket.to_string(), key.to_string(), upload_id.to_string());
        let pns = part_numbers.to_vec();
        let inner = self.inner.clone();
        let (meta, retired) = self
            .inner
            .ixw(move |ix| {
                if opts.create_only {
                    // As for a PUT: refused before the server hears of a change.
                    ix.refuse_existing(&b, &k)?;
                }
                inner.changing(&b, &k, || {
                    ix.complete_upload(&b, &k, &u, &pns, opts, now_secs())
                })
            })
            .await?;
        let _ = self.inner.reclaim(retired).await;
        Ok(meta)
    }

    /// Abort a multipart upload, discarding its staged parts.
    pub async fn abort_multipart(&self, bucket: &str, upload_id: &str) -> Result<()> {
        self.check_names(bucket, None, Some(upload_id)).await?;
        let (b, u) = (bucket.to_string(), upload_id.to_string());
        let retired = self
            .inner
            .ixw(move |ix| ix.abort_upload(&b, &u, now_secs()))
            .await?;
        let _ = self.inner.reclaim(retired).await;
        Ok(())
    }

    /// List all pending multipart uploads in `bucket`, by upload id.
    pub async fn list_multipart_uploads(&self, bucket: &str) -> Result<Vec<MultipartUpload>> {
        validate_bucket(bucket)?;
        let bucket = bucket.to_string();
        self.inner.ix(move |ix| ix.list_uploads(&bucket)).await
    }

    /// Abort up to [`SWEEP_UPLOADS`] uploads initiated more than `max_age` ago, then
    /// reclaim due segments (see [`collect_garbage`](Self::collect_garbage)). Returns
    /// the number of uploads aborted. Driven by the server's sweeper on boot + a timer.
    pub async fn sweep_stale_uploads(&self, max_age: Duration) -> Result<usize> {
        let threshold = now_secs().saturating_sub(max_age.as_secs());
        let (n, retired) = self
            .inner
            .ixw(move |ix| ix.abort_uploads_before(threshold, now_secs(), SWEEP_UPLOADS))
            .await?;
        let _ = self.inner.reclaim(retired).await;
        self.collect_garbage().await?;
        Ok(n)
    }
}
