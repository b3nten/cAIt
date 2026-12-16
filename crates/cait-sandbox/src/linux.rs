use std::{
    fs::File,
    io::{self, Seek, Write},
    os::fd::AsRawFd,
    path::Path,
    process::Stdio,
};

use seccompiler::{BpfProgram, SeccompAction, SeccompFilter};
use tokio::process::Command;

use crate::Sandbox;

pub const BOOTSTRAP: &str = r#"printf '\001'; exec /bin/bash --noprofile --norc -c -- "$1""#;

pub fn temp(_: &File) -> &Path {
    Path::new("/tmp")
}

fn network_filter() -> io::Result<File> {
    let denied = [
        libc::SYS_socket,
        libc::SYS_connect,
        libc::SYS_io_uring_setup,
    ];
    #[cfg(target_arch = "x86_64")]
    let denied = denied.into_iter().chain(denied.map(|nr| nr | 0x4000_0000));
    let filter = SeccompFilter::new(
        denied.into_iter().map(|nr| (nr, vec![])).collect(),
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EPERM as u32),
        std::env::consts::ARCH
            .try_into()
            .map_err(io::Error::other)?,
    )
    .map_err(io::Error::other)?;
    let program: BpfProgram = filter.try_into().map_err(io::Error::other)?;
    let mut file = tempfile::tempfile_in("/tmp")?;
    for insn in program {
        file.write_all(&insn.code.to_ne_bytes())?;
        file.write_all(&[insn.jt, insn.jf])?;
        file.write_all(&insn.k.to_ne_bytes())?;
    }
    file.rewind()?;
    Ok(file)
}

pub fn launcher(sandbox: &Sandbox, cwd: &Path) -> io::Result<(Command, File)> {
    let filter = network_filter()?;
    let filter_fd = filter.as_raw_fd();
    let root_fd = sandbox.directory.as_raw_fd();
    if root_fd < 3 || filter_fd < 3 {
        return Err(io::Error::other("missing standard descriptors"));
    }
    let relative = cwd.strip_prefix(&sandbox.root).map_err(io::Error::other)?;
    let mut cmd = Command::new("/usr/bin/bwrap");
    cmd.current_dir("/")
        .stdin(Stdio::null())
        .args([
            "--unshare-user",
            "--disable-userns",
            "--unshare-pid",
            "--as-pid-1",
            "--unshare-net",
            "--unshare-ipc",
            "--unshare-uts",
            "--new-session",
            "--die-with-parent",
            "--cap-drop",
            "ALL",
            "--ro-bind",
            "/usr",
            "/usr",
            "--ro-bind",
            "/bin",
            "/bin",
            "--ro-bind-try",
            "/lib",
            "/lib",
            "--ro-bind-try",
            "/lib64",
            "/lib64",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--perms",
            "0700",
            "--tmpfs",
            "/tmp",
            "--bind-fd",
            &root_fd.to_string(),
            "/workspace",
            "--remount-ro",
            "/",
            "--seccomp",
            &filter_fd.to_string(),
            "--chdir",
        ])
        .arg(Path::new("/workspace").join(relative))
        .arg("--");
    unsafe {
        cmd.pre_exec(move || {
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) != 0
                || libc::fcntl(root_fd, libc::F_SETFD, 0) != 0
                || libc::fcntl(filter_fd, libc::F_SETFD, 0) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok((cmd, filter))
}
