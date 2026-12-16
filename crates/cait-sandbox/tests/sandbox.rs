#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::{fs, io, os::unix::fs::symlink, time::Duration};

use cait_sandbox::Sandbox;
use tempfile::{TempDir, tempdir};

const LIMIT: Duration = Duration::from_secs(5);

fn fixture() -> (TempDir, Sandbox) {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("work (\"test\")");
    fs::create_dir(&root).unwrap();
    fs::create_dir(root.join("sub")).unwrap();
    fs::write(tmp.path().join("secret"), "not visible").unwrap();
    symlink(tmp.path(), root.join("outside")).unwrap();
    let sandbox = Sandbox::new(root).unwrap();
    (tmp, sandbox)
}

#[tokio::test]
async fn confines_paths_environment_and_input() {
    let (tmp, sandbox) = fixture();
    let out = sandbox
        .run(
            r#"
        set -e
        [[ $PATH == /usr/bin:/bin && $HOME == "$TMPDIR" && -z ${USER+x} ]]
        if read -r line; then exit 4; fi
        echo ok > created
        echo private > "$TMPDIR/owned"
        if cat ../outside/secret 2>/dev/null; then exit 5; fi
        if (echo bad > ../outside/write) 2>/dev/null; then exit 6; fi
        printf '%s' "$TMPDIR"
    "#,
            "sub",
            LIMIT,
            4096,
        )
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0), "{}", out.text);
    assert_eq!(
        fs::read_to_string(tmp.path().join("work (\"test\")/sub/created")).unwrap(),
        "ok\n"
    );
    assert!(!tmp.path().join("write").exists());
    #[cfg(target_os = "macos")]
    assert!(!std::path::Path::new(&out.text).exists());
}

#[tokio::test]
async fn rejects_invalid_workdirs_and_replacement() {
    let (tmp, sandbox) = fixture();
    let root = tmp.path().join("work (\"test\")");
    for dir in ["sub/..", "outside", root.to_str().unwrap(), "missing"] {
        assert!(sandbox.run("true", dir, LIMIT, 30).await.is_err());
    }
    fs::rename(&root, tmp.path().join("old")).unwrap();
    fs::create_dir(&root).unwrap();
    assert!(sandbox.run("touch bad", ".", LIMIT, 30).await.is_err());
    assert!(!root.join("bad").exists());
}

#[tokio::test]
async fn blocks_loopback() {
    let (_tmp, sandbox) = fixture();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let cmd = format!(
        "echo bad >/dev/tcp/127.0.0.1/{}",
        listener.local_addr().unwrap().port()
    );
    let out = sandbox.run(&cmd, ".", LIMIT, 1024).await.unwrap();
    assert_ne!(out.exit_code, Some(0));
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn limits_combined_output_while_draining() {
    let (_tmp, sandbox) = fixture();
    let out = sandbox
        .run(
            "printf ab; printf cd >&2; printf '%1000000s' x; exit 7",
            ".",
            LIMIT,
            4,
        )
        .await
        .unwrap();
    assert_eq!(out.text, "abcd");
    assert_eq!(out.exit_code, Some(7));
    assert!(out.truncated);
    let out = sandbox.run("printf '\\377'", ".", LIMIT, 1).await.unwrap();
    assert!(out.text.len() <= 1 && out.truncated);
}

#[tokio::test]
async fn rejects_excessive_direct_limits_without_launching() {
    let (tmp, sandbox) = fixture();
    for (timeout, bytes) in [(Duration::MAX, 10), (LIMIT, usize::MAX)] {
        let error = sandbox
            .run("touch bad", ".", timeout, bytes)
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
    assert!(!tmp.path().join("work (\"test\")/bad").exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn denies_shared_temp_and_session_changes() {
    let (_tmp, sandbox) = fixture();
    let outside = tempfile::tempdir_in("/private/tmp").unwrap();
    let command = format!(
        "if (touch '{}/escape') 2>/dev/null; then exit 6; fi; /usr/bin/perl -MPOSIX -e 'exit(POSIX::setsid() == -1 ? 0 : 7)'",
        outside.path().display()
    );
    let out = sandbox.run(&command, ".", LIMIT, 1024).await.unwrap();
    assert_eq!(out.exit_code, Some(0), "{}", out.text);
    assert!(!outside.path().join("escape").exists());
}

#[tokio::test]
async fn timeout_survives_continuous_output() {
    let (_tmp, sandbox) = fixture();
    let error = sandbox
        .run(
            "while :; do echo spam; done",
            ".",
            Duration::from_millis(250),
            8,
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::TimedOut);
}

#[tokio::test]
async fn dropping_future_and_normal_exit_stop_background_children() {
    let (tmp, sandbox) = fixture();
    let root = tmp.path().join("work (\"test\")");
    {
        let run = sandbox.run(
            "(sleep .5; touch leaked) & touch ready; wait",
            ".",
            LIMIT,
            128,
        );
        tokio::pin!(run);
        loop {
            tokio::select! {
                result = &mut run => panic!("unexpected exit: {result:?}"),
                _ = tokio::time::sleep(Duration::from_millis(10)) => if root.join("ready").exists() { break; }
            }
        }
    }
    let out = sandbox
        .run("(sleep .5; touch orphan) &", ".", LIMIT, 128)
        .await
        .unwrap();
    assert_eq!(out.exit_code, Some(0));
    tokio::time::sleep(Duration::from_millis(650)).await;
    assert!(!root.join("orphan").exists());
    assert!(!root.join("leaked").exists());
}
