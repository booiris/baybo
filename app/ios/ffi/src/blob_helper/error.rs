#[derive(Debug, thiserror::Error)]
pub(crate) enum DownloadError {
    #[error("{0}")]
    Interrupted(String),
    #[error("download range rejected")]
    Restart,
    #[error("{0}")]
    Failed(String),
}

impl From<String> for DownloadError {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}
