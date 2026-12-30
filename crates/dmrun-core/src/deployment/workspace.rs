//! Linux Studio and ops/role-release.py share a workspace flock protocol.
//! Windows uses LockFileEx on sidecars keyed by volume and directory ID.
use std::{
    io,
    path::Path,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};

const INHERITED: &str = "DMRUN_STUDIO_WORKSPACE_FDS";

#[must_use]
pub struct WorkspaceLock {
    #[cfg(target_os = "linux")]
    files: Vec<std::fs::File>,
    #[cfg(windows)]
    locks: win::Locks,
    parent_only: bool,
    passed: AtomicBool,
}

/// Exclude all other managed users of this directory and nested workspaces.
pub fn lock_workspace(path: &Path) -> io::Result<WorkspaceLock> {
    acquire(path, false, false)
}

/// Hold shared locks up to the nearest existing parent while making a new
/// empty checkout directory. Lock the checkout itself before writing into it.
pub fn lock_workspace_parent(path: &Path) -> io::Result<WorkspaceLock> {
    acquire(path, true, false)
}

/// Called only by a Studio child, before writing anything into its checkout.
/// Old supervisors do not pass descriptors, so acquire the lock ourselves.
pub fn inherit_workspace(path: &Path) -> io::Result<WorkspaceLock> {
    acquire(path, false, true)
}

impl WorkspaceLock {
    pub fn verify(&self, path: &Path) -> io::Result<()> {
        #[cfg(target_os = "linux")]
        linux::verify(&self.files, path)?;
        #[cfg(windows)]
        self.locks.verify(path)?;
        #[cfg(not(any(target_os = "linux", windows)))]
        let _ = path;
        Ok(())
    }

    pub fn pass_to(&self, cmd: &mut Command) -> io::Result<()> {
        if self.parent_only {
            return Err(io::Error::other("cannot pass a parent-only reservation"));
        }
        cmd.env_remove(INHERITED);
        #[cfg(windows)]
        cmd.env(INHERITED, &self.locks.identity);
        #[cfg(target_os = "linux")]
        linux::pass_to(&self.files, cmd)?;
        self.passed.store(true, Ordering::Release);
        Ok(())
    }

    /// Transfer this workspace lock's open file descriptions across an
    /// authenticated Unix domain socket so a restarted Studio process can
    /// re-adopt a live world without releasing the workspace flock.
    #[cfg(unix)]
    pub fn send_over_unix(&self, stream: &std::os::unix::net::UnixStream) -> io::Result<()> {
        if self.parent_only {
            return Err(io::Error::other("cannot transfer a parent-only reservation"));
        }
        #[cfg(target_os = "linux")]
        {
            linux::send_over_unix(&self.files, stream)?;
        }
        #[cfg(not(target_os = "linux"))]
        {
            use std::io::Write;
            let mut s = stream;
            s.write_all(&[b'N'])?;
        }
        self.passed.store(true, Ordering::Release);
        Ok(())
    }

    /// Receive a live world's workspace lock across an authenticated Unix
    /// domain socket and verify it still matches `path`.
    #[cfg(unix)]
    pub fn recv_over_unix(
        stream: &std::os::unix::net::UnixStream,
        path: &Path,
    ) -> io::Result<Self> {
        #[cfg(target_os = "linux")]
        let files = linux::recv_over_unix(stream)?;
        #[cfg(not(target_os = "linux"))]
        {
            use std::io::Read;
            let mut byte = [0u8];
            let mut s = stream;
            s.read_exact(&mut byte)?;
            if byte[0] != b'N' {
                return Err(io::Error::other("invalid workspace handoff marker"));
            }
        }
        let lock = Self {
            #[cfg(target_os = "linux")]
            files,
            parent_only: false,
            // Shared open file description with the still-running child; do not
            // explicitly flock(LOCK_UN) on drop while the child still holds it.
            passed: AtomicBool::new(true),
        };
        lock.verify(path)?;
        Ok(lock)
    }
}

impl Drop for WorkspaceLock {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if !self.passed.load(Ordering::Acquire) {
            for file in &self.files {
                let _ = file.unlock();
            }
        }
    }
}

fn acquire(path: &Path, parent_only: bool, inherit: bool) -> io::Result<WorkspaceLock> {
    #[cfg(not(target_os = "linux"))]
    let _ = (path, inherit);
    #[cfg(target_os = "linux")]
    let (files, inherited_fds) = linux::acquire(path, parent_only, inherit)?;
    #[cfg(not(target_os = "linux"))]
    let inherited_fds = false;
    let lock = WorkspaceLock {
        #[cfg(target_os = "linux")]
        files,
        #[cfg(windows)]
        locks: win::acquire(path, parent_only, inherit)?,
        parent_only,
        // Inherited descriptors share an open file description with the
        // supervisor and the Reboot descriptor; do not unlock them on drop.
        passed: AtomicBool::new(inherited_fds),
    };
    lock.verify(path)?;
    Ok(lock)
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::fs::{File, OpenOptions};
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    };

    fn verify_directory(file: &File, path: &Path) -> io::Result<()> {
        let held = file.metadata()?;
        let expected = path.symlink_metadata()?;
        if !expected.is_dir() || held.dev() != expected.dev() || held.ino() != expected.ino() {
            return Err(io::Error::other("managed workspace directory changed"));
        }
        // The role runner sets this attribute before a persistent launch.
        // Git cannot accidentally replace or remove it on a branch switch.
        // SAFETY: the descriptor is live, the name is static and NUL terminated.
        // A null buffer with size zero queries existence without reading data.
        let size = unsafe {
            libc::fgetxattr(
                file.as_raw_fd(),
                c"user.dmrun.role_review".as_ptr(),
                std::ptr::null_mut(),
                0,
            )
        };
        if size >= 0 {
            return Err(io::Error::other(
                "managed workspace requires role storage review",
            ));
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::ENODATA | libc::EOPNOTSUPP) => Ok(()),
            _ => Err(error),
        }
    }

    pub(super) fn verify(files: &[File], path: &Path) -> io::Result<()> {
        let resolved = path.canonicalize()?;
        if resolved.ancestors().count() != files.len() {
            return Err(io::Error::other("managed workspace ancestry changed"));
        }
        for (file, dir) in files.iter().zip(resolved.ancestors()) {
            verify_directory(file, dir)?;
        }
        Ok(())
    }

    pub(super) fn acquire(
        path: &Path,
        parent_only: bool,
        inherit: bool,
    ) -> io::Result<(Vec<File>, bool)> {
        let resolved = path.canonicalize()?;
        let inherited = if inherit {
            std::env::var_os(INHERITED)
        } else {
            None
        };
        let inherited_fds = inherited.is_some();
        let mut fds = inherited
            .as_ref()
            .map(|raw| {
                raw.to_str()
                    .ok_or_else(|| io::Error::other("invalid workspace descriptors"))
            })
            .transpose()?
            .map(|s| s.split(','));
        let mut files = Vec::new();
        for dir in resolved.ancestors() {
            let file = if let Some(fds) = &mut fds {
                let fd = fds
                    .next()
                    .and_then(|s| s.parse::<i32>().ok())
                    .filter(|v| *v >= 3)
                    .ok_or_else(|| io::Error::other("missing workspace descriptor"))?;
                // SAFETY: fcntl checks even untrusted numbers. Only take ownership
                // of the new descriptor; keep the original inheritable for Reboot.
                let copy = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 3) };
                if copy < 0 {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: successful F_DUPFD_CLOEXEC returned an owned descriptor.
                let file = unsafe { File::from_raw_fd(copy) };
                verify_directory(&file, dir)?;
                file
            } else {
                OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
                    .open(dir)?
            };
            super::super::try_lock(&file, parent_only || !files.is_empty())
                .map_err(|e| io::Error::new(e.kind(), format!("managed workspace busy: {e}")))?;
            files.push(file);
        }
        if fds.is_some_and(|mut fds| fds.next().is_some()) {
            return Err(io::Error::other("unexpected workspace descriptors"));
        }
        Ok((files, inherited_fds))
    }

    pub(super) fn pass_to(files: &[File], cmd: &mut Command) -> io::Result<()> {
        // The Command owns duplicates so even a delayed spawn cannot inherit
        // stale fd numbers. Do not clear CLOEXEC in the multithreaded parent.
        let owned = files
            .iter()
            .map(File::try_clone)
            .collect::<io::Result<Vec<_>>>()?;
        cmd.env(
            INHERITED,
            owned
                .iter()
                .map(|f| f.as_raw_fd().to_string())
                .collect::<Vec<_>>()
                .join(","),
        );
        // SAFETY: child side uses only async-signal-safe fcntl and errno.
        unsafe {
            cmd.pre_exec(move || {
                for file in &owned {
                    if libc::fcntl(file.as_raw_fd(), libc::F_SETFD, 0) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        Ok(())
    }

    pub(super) fn send_over_unix(
        files: &[File],
        stream: &std::os::unix::net::UnixStream,
    ) -> io::Result<()> {
        use std::mem;
        const MAX_FDS: usize = 64;
        if files.is_empty() || files.len() > MAX_FDS {
            return Err(io::Error::other("invalid workspace descriptor count"));
        }
        let fds: Vec<libc::c_int> = files.iter().map(|f| f.as_raw_fd()).collect();
        let payload_len = fds.len() * mem::size_of::<libc::c_int>();
        let mut byte = [b'W'];
        let mut iov = libc::iovec {
            iov_base: byte.as_mut_ptr().cast(),
            iov_len: 1,
        };
        let cmsg_space = unsafe { libc::CMSG_SPACE(payload_len as libc::c_uint) } as usize;
        let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(mem::size_of::<u64>())];
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space as _;
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            if cmsg.is_null() {
                return Err(io::Error::other("missing control message header"));
            }
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(payload_len as libc::c_uint) as _;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr().cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                payload_len,
            );
        }
        loop {
            let n = unsafe { libc::sendmsg(stream.as_raw_fd(), &msg, libc::MSG_NOSIGNAL) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to send workspace fds",
                ));
            }
            return Ok(());
        }
    }

    pub(super) fn recv_over_unix(stream: &std::os::unix::net::UnixStream) -> io::Result<Vec<File>> {
        use std::mem;
        const MAX_FDS: usize = 64;
        let payload_cap = MAX_FDS * mem::size_of::<libc::c_int>();
        let mut byte = [0u8];
        let mut iov = libc::iovec {
            iov_base: byte.as_mut_ptr().cast(),
            iov_len: 1,
        };
        let cmsg_space = unsafe { libc::CMSG_SPACE(payload_cap as libc::c_uint) } as usize;
        let mut cmsg_buf = vec![0u64; cmsg_space.div_ceil(mem::size_of::<u64>())];
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = cmsg_buf.as_mut_ptr().cast();
        msg.msg_controllen = cmsg_space as _;
        let n = loop {
            let n = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, libc::MSG_CMSG_CLOEXEC) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            break n;
        };
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "eof receiving workspace fds",
            ));
        }
        let mut files = Vec::new();
        unsafe {
            let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
            while !cmsg.is_null() {
                if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                    let hdr_len = libc::CMSG_LEN(0) as usize;
                    let total_len = (*cmsg).cmsg_len as usize;
                    if total_len >= hdr_len {
                        let data_len = total_len - hdr_len;
                        let count = data_len / mem::size_of::<libc::c_int>();
                        let ptr = libc::CMSG_DATA(cmsg);
                        for i in 0..count {
                            let mut raw_fd: libc::c_int = -1;
                            std::ptr::copy_nonoverlapping(
                                ptr.add(i * mem::size_of::<libc::c_int>()),
                                (&mut raw_fd as *mut libc::c_int).cast::<u8>(),
                                mem::size_of::<libc::c_int>(),
                            );
                            if raw_fd >= 0 {
                                files.push(File::from_raw_fd(raw_fd));
                            }
                        }
                    }
                }
                cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
            }
        }
        if msg.msg_flags & libc::MSG_CTRUNC != 0 {
            return Err(io::Error::other("workspace control message truncated"));
        }
        if byte[0] != b'W' || files.is_empty() {
            return Err(io::Error::other("missing workspace descriptors in handoff"));
        }
        Ok(files)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs;
    use std::io::{Read, Write};
    use std::process::Stdio;

    #[test]
    fn excludes_aliases_and_nested_workspaces_without_blocking_siblings() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("world");
        let nested = path.join("nested");
        let sibling = root.path().join("sibling");
        let alias = root.path().join("alias");
        fs::create_dir_all(&nested).unwrap();
        fs::create_dir(&sibling).unwrap();
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        let held = lock_workspace(&path).unwrap();
        assert!(lock_workspace(&alias).is_err());
        assert!(lock_workspace(&nested).is_err());
        assert!(lock_workspace_parent(&path).is_err());
        assert!(lock_workspace(root.path()).is_err());
        let parent = lock_workspace_parent(root.path()).unwrap();
        assert!(parent.pass_to(&mut Command::new("unused")).is_err());
        let _sibling = lock_workspace(&sibling).unwrap();
        held.verify(&alias).unwrap();
        fs::rename(&path, root.path().join("moved")).unwrap();
        fs::create_dir(&path).unwrap();
        assert!(held.verify(&path).is_err());
    }

    #[test]
    fn descriptor_handoff_survives_supervisor_exit() {
        const CHILD: &str = "DMRUN_TEST_WORKSPACE_HANDOFF";
        if let Some(path) = std::env::var_os(CHILD) {
            let mut ready = [0];
            std::io::stdin().read_exact(&mut ready).unwrap();
            assert_eq!(ready, [1]);
            let path = Path::new(&path);
            assert!(inherit_workspace(&path.join("other")).is_err());
            let held = inherit_workspace(path).unwrap();
            held.verify(path).unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("other")).unwrap();
        let held = lock_workspace(dir.path()).unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "deployment::workspace::tests::descriptor_handoff_survives_supervisor_exit",
        ])
        .env(CHILD, dir.path())
        .stdin(Stdio::piped());
        held.pass_to(&mut cmd).unwrap();
        let mut child = cmd.spawn().unwrap();
        drop(cmd);
        drop(held);
        assert!(lock_workspace(dir.path()).is_err());
        child.stdin.take().unwrap().write_all(&[1]).unwrap();
        assert!(child.wait().unwrap().success());
        let _reused = lock_workspace(dir.path()).unwrap();
    }

    #[test]
    fn unpassed_drop_unlocks_immediately_even_with_cloned_fd() {
        let dir = tempfile::tempdir().unwrap();
        let held = lock_workspace(dir.path()).unwrap();
        // Simulate a concurrent fork inheriting an open CLOEXEC copy of the
        // locked open file description while the transient lock is dropped.
        let leaked_copy = held.files[0].try_clone().unwrap();
        assert!(lock_workspace(dir.path()).is_err());
        drop(held);
        // Drop must have called flock(LOCK_UN) on the unpassed lock so a new
        // acquisition succeeds immediately even while `leaked_copy` is still open.
        let _reacquired = lock_workspace(dir.path()).unwrap();
        drop(leaked_copy);
    }

    #[test]
    fn inherited_child_exit_does_not_unlock_live_supervisor() {
        const CHILD: &str = "DMRUN_TEST_WORKSPACE_SUPERVISOR_KEEPS_LOCK";
        if let Some(path) = std::env::var_os(CHILD) {
            let held = inherit_workspace(Path::new(&path)).unwrap();
            held.verify(Path::new(&path)).unwrap();
            // Returning drops `held`; this must NOT unlock the supervisor's OFD.
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let supervisor_lock = lock_workspace(dir.path()).unwrap();
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "deployment::workspace::tests::inherited_child_exit_does_not_unlock_live_supervisor",
        ])
        .env(CHILD, dir.path());
        supervisor_lock.pass_to(&mut cmd).unwrap();
        let status = cmd.status().unwrap();
        drop(cmd);
        assert!(status.success());
        // Supervisor still holds the lock, so a fresh lock must fail.
        assert!(lock_workspace(dir.path()).is_err());
        drop(supervisor_lock);
        let _reused = lock_workspace(dir.path()).unwrap();
    }

    #[test]
    fn unix_scm_rights_handoff_preserves_workspace_flock_across_re_adoption() {
        let dir = tempfile::tempdir().unwrap();
        let original = lock_workspace(dir.path()).unwrap();
        let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
        original.send_over_unix(&a).unwrap();
        let adopted = WorkspaceLock::recv_over_unix(&b, dir.path()).unwrap();
        adopted.verify(dir.path()).unwrap();
        // Dropping original must NOT unlock while adopted still holds the OFD.
        drop(original);
        assert!(lock_workspace(dir.path()).is_err());
        // Dropping adopted closes the last descriptor on the OFD, releasing the flock.
        drop(adopted);
        let _reacquired = lock_workspace(dir.path()).unwrap();
    }
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::fs::File;
    use std::os::windows::fs::OpenOptionsExt;

    pub(super) struct Locks {
        pub(super) identity: String,
        _files: Vec<File>,
    }

    fn ids(path: &Path) -> io::Result<Vec<String>> {
        path.canonicalize()?.ancestors().map(|dir| {
            let directory = File::options().read(true).access_mode(0x80)
                .custom_flags(0x02000000).open(dir)?; // BACKUP_SEMANTICS
            let (volume, index, ..) = crate::cached_file::win32::stamp(&directory)?;
            Ok(format!("{volume:x}-{index:x}"))
        }).collect()
    }

    impl Locks {
        pub(super) fn verify(&self, path: &Path) -> io::Result<()> {
            if self.identity != ids(path)?.join(",") {
                return Err(io::Error::other("managed workspace ancestry changed"));
            }
            Ok(())
        }
    }

    pub(super) fn acquire(path: &Path, parent_only: bool, inherit: bool) -> io::Result<Locks> {
        let ids = ids(path)?;
        let identity = ids.join(",");
        let parent = inherit && std::env::var_os(INHERITED).is_some();
        if parent && std::env::var(INHERITED).as_deref() != Ok(identity.as_str()) {
            return Err(io::Error::other("managed checkout changed before launch"));
        }
        let base = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir).join("dmrun/workspace-locks");
        std::fs::create_dir_all(&base)?;
        let mut files = Vec::new();
        for (i, id) in ids.iter().enumerate() {
            // File::try_lock[_shared] uses LockFileEx. Deny delete sharing.
            let open = |suffix: &str| File::options().read(true).write(true).create(true)
                .truncate(false).share_mode(3).open(base.join(format!("{id}.{suffix}")));
            let shared = parent_only || i != 0;
            // The supervisor keeps the primary lock while the child holds a
            // second one. Check both before granting a new reservation.
            if !parent {
                let file = open("studio")?;
                super::super::try_lock(&file, shared)?;
                files.push(file);
            }
            let child = open("world")?;
            super::super::try_lock(&child, shared)?;
            if inherit { files.push(child); }
        }
        Ok(Locks { identity, _files: files })
    }
}

#[cfg(all(test, windows))]
#[test]
fn windows_workspace_locks_exclude_nested_paths_and_release_on_drop() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("world");
    let nested = path.join("nested");
    let sibling = root.path().join("sibling");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::create_dir(&sibling).unwrap();
    let held = lock_workspace(&path).unwrap();
    assert!(lock_workspace(&path).is_err());
    assert!(lock_workspace(&nested).is_err());
    assert!(lock_workspace(root.path()).is_err());
    let _other = lock_workspace(&sibling).unwrap();
    held.verify(&path).unwrap();
    drop(held);
    let _next = lock_workspace(&nested).unwrap();
}
