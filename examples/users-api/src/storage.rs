use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::fs;

#[derive(Clone)]
pub struct Storage {
    root: PathBuf,
}

impl Storage {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn avatars(&self) -> PathBuf {
        self.root.join("avatars")
    }

    pub fn outbox(&self) -> PathBuf {
        self.root.join("outbox")
    }

    // `name` is one the application made up, never a client's. A reader sees the old file or the
    // new one, never a part.
    pub async fn write(&self, folder: &Path, name: &str, content: &[u8]) -> io::Result<()> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(folder).await?;
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let partial = folder.join(format!(".{name}.{}.{number}", std::process::id()));
        fs::write(&partial, content).await?;
        fs::rename(&partial, folder.join(name)).await
    }

    pub async fn remove(&self, folder: &Path, name: &str) -> io::Result<()> {
        match fs::remove_file(folder.join(name)).await {
            Err(error) if error.kind() != ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }
}
