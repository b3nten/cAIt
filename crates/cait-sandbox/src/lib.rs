use std::{
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod run;

#[derive(Clone, Debug)]
pub struct Sandbox {
    root: PathBuf,
    directory: Arc<File>,
}

#[derive(Debug)]
pub struct Output {
    pub text: String,
    pub exit_code: Option<i32>,
    pub truncated: bool,
}

impl Sandbox {
    pub fn new(path: impl AsRef<Path>) -> io::Result<Self> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            use std::os::unix::fs::OpenOptionsExt;

            let root = path.as_ref().canonicalize()?;
            if root.parent().is_none() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "workspace cannot be /",
                ));
            }
            let directory = File::options()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                .open(&root)?;
            Ok(Self {
                root,
                directory: Arc::new(directory),
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = path;
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    pub fn root_metadata(&self) -> io::Result<fs::Metadata> {
        self.directory.metadata()
    }

    pub async fn run(
        &self,
        command: &str,
        workdir: &str,
        timeout: Duration,
        max_bytes: usize,
    ) -> io::Result<Output> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            if timeout.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            if timeout > Duration::from_secs(600) || max_bytes > 1_000_000 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "sandbox limits exceed 600 seconds or 1000000 bytes",
                ));
            }
            tokio::time::timeout(timeout, self.execute(command, workdir, max_bytes))
                .await
                .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "sandbox command timed out"))?
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = (command, workdir, timeout, max_bytes);
            Err(io::ErrorKind::Unsupported.into())
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn check_root(&self) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt;

        let expected = self.directory.metadata()?;
        let current = fs::symlink_metadata(&self.root)?;
        if self.root.canonicalize()? != self.root
            || current.dev() != expected.dev()
            || current.ino() != expected.ino()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "workspace was replaced",
            ));
        }
        Ok(())
    }
}
