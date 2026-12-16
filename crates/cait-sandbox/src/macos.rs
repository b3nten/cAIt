use std::{ffi::OsString, io, path::Path, process::Stdio};

use tempfile::TempDir;
use tokio::process::Command;

use crate::Sandbox;

pub const BOOTSTRAP: &str = r#"
[[ $(/usr/bin/stat -f '%d:%i' "$2") == "$3" && $(pwd -P) == "$4" ]] || exit 125
printf '\001'; exec /bin/bash --noprofile --norc -c -- "$1"
"#;

pub fn verify_identity(cmd: &mut Command, sandbox: &Sandbox, cwd: &Path) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = sandbox.root_metadata()?;
    cmd.arg(&sandbox.root)
        .arg(format!("{}:{}", metadata.dev(), metadata.ino()))
        .arg(cwd);
    Ok(())
}

const PROFILE: &str = r#"
(version 1)
(deny default)
(allow process-exec process-fork sysctl-read)
(deny syscall-unix (syscall-number SYS_setsid SYS_setpgid SYS_posix_spawn SYS_socket))
(allow file-read* file-map-executable
    (literal "/")
    (subpath "/bin")
    (subpath "/usr/bin")
    (subpath "/usr/lib")
    (subpath "/usr/share")
    (subpath "/System/Library")
    (literal "/dev/zero" "/dev/random" "/dev/urandom"))
(allow file-read* file-write-data (literal "/dev/null"))
(allow file-read* file-write* file-map-executable
    (subpath (param "WORKSPACE"))
    (subpath (param "SCRATCH")))
(deny file-write-unlink (literal (param "WORKSPACE")) (literal (param "SCRATCH")))
"#;

pub fn temp(dir: &TempDir) -> &Path {
    dir.path()
}

fn parameter(key: &str, path: &Path) -> OsString {
    let mut value = OsString::from(key);
    value.push(path);
    value
}

pub fn launcher(sandbox: &Sandbox, cwd: &Path) -> io::Result<(Command, TempDir)> {
    let scratch = tempfile::Builder::new()
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in("/private/tmp")?;
    let mut cmd = Command::new("/usr/bin/sandbox-exec");
    cmd.arg("-D")
        .arg(parameter("WORKSPACE=", &sandbox.root))
        .arg("-D")
        .arg(parameter("SCRATCH=", scratch.path()))
        .args(["-p", PROFILE])
        .current_dir(cwd)
        .stdin(Stdio::null());

    let mut max_fd: libc::c_int = 0;
    let mut len = size_of_val(&max_fd);
    unsafe {
        if libc::sysctlbyname(
            c"kern.maxfilesperproc".as_ptr(),
            (&raw mut max_fd).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        cmd.pre_exec(move || {
            for fd in 3..max_fd {
                if libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) < 0
                    && *libc::__error() != libc::EBADF
                {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Ok((cmd, scratch))
}
