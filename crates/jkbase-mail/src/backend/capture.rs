//! [`CaptureBackend`]: delivers nowhere. Each submission is written to a directory (the raw bytes
//! plus a JSON sidecar with the tenancy the provider would have been told) and kept in memory, for
//! tests and the on-box e2e (§8). It can be told to fail the next N submissions.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;
use serde::Serialize;

use super::{DeliveryBackend, Submission, SubmitError};

/// One captured submission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Captured {
    pub provider_id: String,
    pub msg_id: String,
    #[serde(skip)]
    pub raw: Vec<u8>,
    pub from: String,
    pub recipients: Vec<String>,
    pub provider_tenant: String,
    pub configuration_set: String,
}

/// A failure to inject.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fail {
    Temporary,
    NotVerified,
    Permanent,
}

pub struct CaptureBackend {
    dir: Option<PathBuf>,
    captured: Mutex<Vec<Captured>>,
    failures: Mutex<VecDeque<Fail>>,
}

impl CaptureBackend {
    /// Capture into `dir` (created) as `<id>.eml` + `<id>.json`.
    pub fn new(dir: impl Into<PathBuf>) -> std::io::Result<Self> {
        let dir = dir.into();
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            dir: Some(dir),
            ..Self::in_memory()
        })
    }

    /// Capture in memory only.
    pub fn in_memory() -> Self {
        Self {
            dir: None,
            captured: Mutex::new(Vec::new()),
            failures: Mutex::new(VecDeque::new()),
        }
    }

    /// Fail the next `n` submissions with `kind`, then accept again.
    pub fn fail_next(&self, n: usize, kind: Fail) {
        self.failures
            .lock()
            .unwrap()
            .extend(std::iter::repeat_n(kind, n));
    }

    pub fn captured(&self) -> Vec<Captured> {
        self.captured.lock().unwrap().clone()
    }
}

#[async_trait]
impl DeliveryBackend for CaptureBackend {
    async fn submit(&self, msg: &Submission<'_>) -> Result<String, SubmitError> {
        match self.failures.lock().unwrap().pop_front() {
            Some(Fail::Temporary) => return Err(SubmitError::Temporary("Injected".into())),
            Some(Fail::NotVerified) => return Err(SubmitError::NotVerified("Injected".into())),
            Some(Fail::Permanent) => return Err(SubmitError::Permanent("Injected".into())),
            None => {}
        }
        let c = Captured {
            provider_id: format!("capture-{}", crate::random_hex(16)),
            msg_id: msg.msg_id.into(),
            raw: msg.raw.to_vec(),
            from: msg.from.into(),
            recipients: msg.recipients.to_vec(),
            provider_tenant: msg.provider_tenant.into(),
            configuration_set: msg.configuration_set.into(),
        };
        if let Some(dir) = &self.dir {
            let sidecar = serde_json::to_vec_pretty(&c).expect("capture sidecar serializes");
            let eml = dir.join(format!("{}.eml", c.provider_id));
            let json = dir.join(format!("{}.json", c.provider_id));
            let io = |e: std::io::Error| SubmitError::Temporary(format!("capture write: {e}"));
            tokio::fs::write(eml, &c.raw).await.map_err(io)?;
            tokio::fs::write(json, sidecar).await.map_err(io)?;
        }
        let id = c.provider_id.clone();
        self.captured.lock().unwrap().push(c);
        Ok(id)
    }

    /// As SES names its own.
    fn message_id(&self, provider_id: &str) -> Option<String> {
        let host = crate::letter_ids::provider_host("ca-central-1");
        Some(format!("{provider_id}@{host}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub<'a>(rcpt: &'a [String]) -> Submission<'a> {
        Submission {
            msg_id: "msg_1",
            raw: b"Subject: x\r\n\r\nhi",
            from: "a@b.example",
            recipients: rcpt,
            provider_tenant: "prj-1-tx",
            configuration_set: "prj-1-tx",
        }
    }

    #[tokio::test]
    async fn writes_message_and_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let b = CaptureBackend::new(dir.path()).unwrap();
        let rcpt = vec!["c@d.example".to_string()];
        let id = b.submit(&sub(&rcpt)).await.unwrap();
        assert!(id.starts_with("capture-"));
        let raw = std::fs::read(dir.path().join(format!("{id}.eml"))).unwrap();
        assert_eq!(raw, b"Subject: x\r\n\r\nhi");
        let side: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join(format!("{id}.json"))).unwrap())
                .unwrap();
        assert_eq!(side["provider_tenant"], "prj-1-tx");
        assert_eq!(side["recipients"][0], "c@d.example");
        assert_eq!(b.captured().len(), 1);
    }

    #[tokio::test]
    async fn injected_failures_then_success() {
        let b = CaptureBackend::in_memory();
        let rcpt = vec!["c@d.example".to_string()];
        b.fail_next(1, Fail::Temporary);
        b.fail_next(1, Fail::Permanent);
        assert!(matches!(
            b.submit(&sub(&rcpt)).await,
            Err(SubmitError::Temporary(_))
        ));
        assert!(matches!(
            b.submit(&sub(&rcpt)).await,
            Err(SubmitError::Permanent(_))
        ));
        assert!(b.submit(&sub(&rcpt)).await.is_ok());
        assert_eq!(b.captured().len(), 1);
    }
}
