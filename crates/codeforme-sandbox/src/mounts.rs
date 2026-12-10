//! The mount set-up of init: a read-only view of the host with a few holes punched in it.
//!
//! The new root is a recursive, read-only clone of the host's mount tree. On top of it:
//! a private `/tmp`, a fresh `/proc` for the new PID namespace, a minimal `/dev`, the
//! workspace and the configured extra paths read-write, the workspace's `.git` read-only
//! again (unless the spec leaves it writable), and the hidden paths covered with something empty.
//!
//! The rules that keep this safe against a workspace the model controls (bubblewrap's
//! CVE-2026-87766 followed a symbolic link out of the new root and created files on the
//! host):
//!
//! * Nothing is ever created on the host or in the workspace. A mount point must already
//!   exist, and the only directories made are inside our own `/tmp` tmpfs.
//! * Every path is resolved with `openat2` and `RESOLVE_NO_SYMLINKS | RESOLVE_BENEATH |
//!   RESOLVE_NO_MAGICLINKS`, then mounted by file descriptor (`open_tree`, `move_mount`),
//!   so a symbolic link swapped in later is not followed. A write path or exposed path
//!   that contains one is skipped with a note, and so is `.git` (the note says the
//!   protection is missing). A hidden path that is a link, escapes or fails unexpectedly is
//!   an error and nothing runs: a credential must not stay visible by accident. One that
//!   cannot be opened for lack of permission (or is below a file) is skipped with a note,
//!   as the command cannot open it either.
//! * The old root is detached after `pivot_root`, and nothing refers to it any more.

use crate::spec::Spec;
use crate::status::Status;
use crate::sys;
use rustix::fs::{
    CWD, FileType, Mode, OFlags, ResolveFlags, fstat, mkdirat, openat, openat2, symlinkat,
};
use rustix::mount::{
    FsMountFlags, FsOpenFlags, MountAttrFlags, MountPropagationFlags, MoveMountFlags,
    OpenTreeFlags, UnmountFlags, fsconfig_create, fsconfig_set_string, fsmount, fsopen,
    mount_change, move_mount, open_tree, unmount,
};
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

/// Size of the `/dev/shm` tmpfs.
const SHM_SIZE: &str = "256M";
/// Host device nodes made available inside the minimal `/dev`.
const DEV_NODES: &[&str] = &["null", "zero", "full", "random", "urandom", "tty"];
/// `/dev` links to the file descriptors of the process, as a normal `/dev` has.
const DEV_LINKS: &[(&str, &str)] = &[
    ("fd", "/proc/self/fd"),
    ("stdin", "/proc/self/fd/0"),
    ("stdout", "/proc/self/fd/1"),
    ("stderr", "/proc/self/fd/2"),
];
/// Where the new root is put for the `pivot_root` (see [`setup`]).
const ANCHOR: &str = "/proc";
/// Test hook: behave as on a kernel without `mount_setattr` (Linux before 5.12).
pub const FORCE_REMOUNT_ENV: &str = "CODEFORME_SANDBOX_FORCE_REMOUNT_RO";

type Result<T> = std::result::Result<T, String>;

/// Set when set-up failed because a hidden path could not be hidden safely, which is a
/// refusal and not something the caller may get around by running without the sandbox.
static REFUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the error just returned by [`setup`] was a refusal (see [`REFUSED`]).
pub(crate) fn was_refusal() -> bool {
    REFUSED.load(std::sync::atomic::Ordering::SeqCst)
}

fn ctx<T>(
    what: impl std::fmt::Display,
    r: std::result::Result<T, impl std::fmt::Display>,
) -> Result<T> {
    r.map_err(|e| format!("{what}: {e}"))
}

/// What failed to resolve, in words.
fn resolve_reason(e: io::Error) -> String {
    match e.raw_os_error() {
        Some(libc::ELOOP) => "it is, or lies below, a symbolic link".into(),
        Some(libc::ENOENT) => "it does not exist".into(),
        Some(libc::EXDEV) => "it escapes its directory".into(),
        _ => e.to_string(),
    }
}

fn is_enoent(e: &io::Error) -> bool {
    e.raw_os_error() == Some(libc::ENOENT)
}

/// Opening the path failed for a reason that is the same for the command, which runs as the
/// same user with fewer rights: permission, or a file in the way of a directory. Not `EIO`: on a
/// network or FUSE file system it can be transient, and the command might read the path later.
fn is_unreachable(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EACCES | libc::ENOTDIR))
}

/// A path split into names; `..`, `.` and prefixes have no place in a spec.
fn components(path: &Path) -> Result<Vec<&std::ffi::OsStr>> {
    path.components()
        .filter_map(|c| match c {
            Component::RootDir => None,
            Component::Normal(n) => Some(Ok(n)),
            _ => Some(Err(format!(
                "{} is not a clean absolute path",
                path.display()
            ))),
        })
        .collect()
}

/// Open `path` (absolute, resolved below `root`) without following any symbolic link.
fn open_below(root: BorrowedFd<'_>, path: &Path, flags: OFlags) -> io::Result<OwnedFd> {
    let rel: PathBuf = path
        .components()
        .filter(|c| matches!(c, Component::Normal(_)))
        .collect();
    let rel = if rel.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        rel
    };
    Ok(openat2(
        root,
        rel,
        OFlags::PATH | OFlags::CLOEXEC | flags,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
    )?)
}

/// An `O_PATH` descriptor of the root directory of the current mount namespace.
fn open_root() -> Result<OwnedFd> {
    ctx(
        "cannot open /",
        openat(
            CWD,
            "/",
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        ),
    )
}

/// `open_tree(fd, "", CLONE)`: a bind mount of what `fd` names, not yet attached anywhere.
fn clone_tree(fd: BorrowedFd<'_>, recursive: bool) -> io::Result<OwnedFd> {
    let mut flags = OpenTreeFlags::OPEN_TREE_CLONE
        | OpenTreeFlags::OPEN_TREE_CLOEXEC
        | OpenTreeFlags::AT_EMPTY_PATH;
    if recursive {
        flags |= OpenTreeFlags::AT_RECURSIVE;
    }
    Ok(open_tree(fd, "", flags)?)
}

/// Attach a detached mount on the directory (or file) that `target` names.
fn attach(source: BorrowedFd<'_>, target: BorrowedFd<'_>) -> io::Result<()> {
    Ok(move_mount(
        source,
        "",
        target,
        "",
        MoveMountFlags::MOVE_MOUNT_F_EMPTY_PATH | MoveMountFlags::MOVE_MOUNT_T_EMPTY_PATH,
    )?)
}

/// A fresh tmpfs, detached; `options` are `(key, value)` pairs.
fn new_tmpfs(options: &[(&str, &str)], attrs: MountAttrFlags) -> io::Result<OwnedFd> {
    let fs = fsopen("tmpfs", FsOpenFlags::FSOPEN_CLOEXEC)?;
    for (k, v) in options {
        fsconfig_set_string(&fs, *k, *v)?;
    }
    fsconfig_create(&fs)?;
    Ok(fsmount(&fs, FsMountFlags::FSMOUNT_CLOEXEC, attrs)?)
}

fn nosuid_nodev() -> MountAttrFlags {
    MountAttrFlags::MOUNT_ATTR_NOSUID | MountAttrFlags::MOUNT_ATTR_NODEV
}

fn new_sysfs() -> io::Result<OwnedFd> {
    let fs = fsopen("sysfs", FsOpenFlags::FSOPEN_CLOEXEC)?;
    fsconfig_create(&fs)?;
    Ok(fsmount(
        &fs,
        FsMountFlags::FSMOUNT_CLOEXEC,
        nosuid_nodev() | MountAttrFlags::MOUNT_ATTR_NOEXEC | MountAttrFlags::MOUNT_ATTR_RDONLY,
    )?)
}

/// Everything that must be taken from the host before the host is gone.
struct Sources {
    host: OwnedFd,
    workspace: OwnedFd,
    git: Option<OwnedFd>,
    writes: Vec<(PathBuf, OwnedFd)>,
    dev_nodes: Vec<(&'static str, OwnedFd)>,
    exposed: Vec<Exposed>,
    proc_fs: OwnedFd,
}

/// A path to bind back into a hidden directory.
struct Exposed {
    path: PathBuf,
    is_dir: bool,
    clone: OwnedFd,
}

/// The state while the new root is being filled.
struct Root<'a> {
    fd: OwnedFd,
    status: &'a Status,
    /// Directories whose contents are our own (a tmpfs we made), below which mount points
    /// may be created: `/tmp`, and a hidden directory while exposed paths are put back in it.
    own: Vec<PathBuf>,
}

impl Root<'_> {
    /// Whether `dir` is our own, so that something may be created in it.
    fn is_own(&self, dir: &Path) -> bool {
        self.own.iter().any(|o| dir.starts_with(o))
    }

    /// Resolve `path` below the root; directories below our own tmpfs (see `own`) are created
    /// when missing and `create` is set, nothing anywhere else is.
    fn resolve(&self, path: &Path, create: bool) -> io::Result<OwnedFd> {
        let names = components(path).map_err(io::Error::other)?;
        let mut cur = self.fd.try_clone()?;
        let mut parent = PathBuf::from("/");
        for (i, name) in names.iter().enumerate() {
            let last = i + 1 == names.len();
            let flags = if last {
                OFlags::empty()
            } else {
                OFlags::DIRECTORY
            };
            let step = |dir: &OwnedFd| {
                openat2(
                    dir,
                    *name,
                    OFlags::PATH | OFlags::CLOEXEC | flags,
                    Mode::empty(),
                    ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
                )
            };
            cur = match step(&cur) {
                Ok(fd) => fd,
                Err(e) if e == rustix::io::Errno::NOENT && create && self.is_own(&parent) => {
                    mkdirat(&cur, *name, Mode::from_raw_mode(0o755))?;
                    step(&cur)?
                }
                Err(e) => return Err(e.into()),
            };
            parent.push(name);
        }
        Ok(cur)
    }

    /// Resolve `path`, a place to mount something that is a directory or (`is_dir` false) a
    /// file, making it (and its parents) when it is missing inside our own tmpfs.
    fn mount_point(&self, path: &Path, is_dir: bool) -> io::Result<OwnedFd> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return self.resolve(path, false);
        };
        let dir = self.resolve(parent, true)?;
        let open = |dir: &OwnedFd| {
            openat2(
                dir,
                name,
                OFlags::PATH | OFlags::CLOEXEC,
                Mode::empty(),
                ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
            )
        };
        match open(&dir) {
            Err(e) if e == rustix::io::Errno::NOENT && self.is_own(parent) => {
                if is_dir {
                    mkdirat(&dir, name, Mode::from_raw_mode(0o755))?;
                } else {
                    openat(
                        &dir,
                        name,
                        OFlags::CREATE
                            | OFlags::EXCL
                            | OFlags::WRONLY
                            | OFlags::NOFOLLOW
                            | OFlags::CLOEXEC,
                        Mode::from_raw_mode(0o444),
                    )?;
                }
                Ok(open(&dir)?)
            }
            other => Ok(other?),
        }
    }

    /// Mount `source` on `path`. A place that cannot be found or resolved safely is `Ok(false)`
    /// after a note that starts with `missing`.
    fn mount_on(
        &self,
        source: BorrowedFd<'_>,
        path: &Path,
        create: bool,
        missing: &str,
    ) -> Result<bool> {
        match self.resolve(path, create) {
            Ok(target) => {
                ctx(
                    format!("cannot mount on {}", path.display()),
                    attach(source, target.as_fd()),
                )?;
                Ok(true)
            }
            Err(e) => {
                self.status.note(format!(
                    "{missing}: {} ({})",
                    path.display(),
                    resolve_reason(e)
                ));
                Ok(false)
            }
        }
    }
}

/// Put the agent's token where only this sandbox has it (see [`crate::AGENT_TOKEN_FILE`]).
fn leave_agent_token(root: &Root<'_>, token: &str) -> Result<()> {
    use std::io::Write;
    let name = Path::new(crate::AGENT_TOKEN_FILE)
        .file_name()
        .expect("the token file has a name");
    let dir = ctx("cannot open /tmp", root.resolve(Path::new("/tmp"), false))?;
    let fd = ctx(
        "cannot leave the agent token",
        openat(
            &dir,
            name,
            OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o444),
        ),
    )?;
    ctx(
        "cannot write the agent token",
        std::fs::File::from(fd).write_all(token.as_bytes()),
    )
}

/// Prove that this system can run the sandbox: that init can make a tmpfs and clone the
/// mount tree, which is what an AppArmor policy or a seccomp filter would refuse.
pub fn probe() -> Result<()> {
    ctx("cannot make a tmpfs", new_tmpfs(&[], nosuid_nodev()))?;
    let root = open_root()?;
    ctx(
        "cannot clone the mount tree",
        clone_tree(root.as_fd(), true),
    )?;
    Ok(())
}

/// Build the new root and switch to it. Runs in init, with the capabilities of the new
/// user namespace; they are dropped by the caller right after.
pub fn setup(spec: &Spec, status: &Status) -> Result<()> {
    ctx(
        "cannot make the mounts private",
        mount_change(
            "/",
            MountPropagationFlags::PRIVATE | MountPropagationFlags::REC,
        ),
    )?;
    let (sources, mut notes) = gather(spec)?;
    for n in notes.drain(..) {
        status.note(n);
    }
    let Sources {
        host,
        workspace,
        git,
        writes,
        dev_nodes,
        exposed,
        proc_fs,
    } = sources;

    // Attach the cloned host on a directory of the old root (`/proc`, which every Linux has
    // and which is only an anchor in this private mount namespace), enter it and replace the
    // root by it. The old root is detached at the end, so no path leads back to it.
    let old_root = open_root()?;
    let anchor = ctx(
        "the host has no /proc to use as an anchor",
        open_below(old_root.as_fd(), Path::new(ANCHOR), OFlags::DIRECTORY),
    )?;
    ctx(
        "cannot attach the new root",
        attach(host.as_fd(), anchor.as_fd()),
    )?;
    drop(anchor);
    ctx(
        "cannot enter the new root",
        std::env::set_current_dir(ANCHOR),
    )?;
    ctx("pivot_root failed", rustix::process::pivot_root(".", "."))?;
    ctx(
        "cannot leave the old root",
        rustix::process::fchdir(&old_root),
    )?;
    ctx(
        "cannot detach the old root",
        unmount(".", UnmountFlags::DETACH),
    )?;
    ctx("cannot enter the new root", std::env::set_current_dir("/"))?;
    drop(old_root);

    if std::env::var_os(FORCE_REMOUNT_ENV).is_some() {
        remount_all_readonly()?;
    }
    let mut root = Root {
        fd: open_root()?,
        status,
        own: Vec::new(),
    };

    // /tmp: private to the namespace.
    let tmp = ctx(
        "cannot make /tmp",
        new_tmpfs(
            &[("size", spec.tmp_size.as_str()), ("mode", "1777")],
            nosuid_nodev(),
        ),
    )?;
    if root.mount_on(tmp.as_fd(), Path::new("/tmp"), false, "no private /tmp")? {
        root.own.push(PathBuf::from("/tmp"));
        if spec.agent {
            leave_agent_token(&root, &spec.agent_token)?;
        }
    } else if spec.agent {
        return Err("the agent needs a private /tmp to be told it is confined in".into());
    }

    // /proc of the new PID namespace.
    if !root.mount_on(proc_fs.as_fd(), Path::new("/proc"), false, "no /proc")? {
        return Err("the host has no /proc to mount over".into());
    }
    build_dev(&root, dev_nodes)?;
    if !spec.network {
        // sysfs shows the network interfaces of the namespace it was mounted in; the host's
        // would list the host's devices and addresses.
        match new_sysfs() {
            Ok(fd) => {
                root.mount_on(
                    fd.as_fd(),
                    Path::new("/sys"),
                    false,
                    "no /sys of the new network namespace",
                )?;
            }
            Err(e) => status.note(format!(
                "/sys still shows the host's network interfaces: {e}"
            )),
        }
    }

    // The workspace and the extra paths, read-write.
    let ws_path = spec.workspace.to_path_buf();
    if !root.mount_on(
        workspace.as_fd(),
        &ws_path,
        true,
        "the workspace cannot be mounted",
    )? {
        return Err(format!("cannot mount the workspace {}", ws_path.display()));
    }
    for (path, fd) in &writes {
        root.mount_on(fd.as_fd(), path, true, "not made writable")?;
    }

    // Hidden paths, with the exposed ones put back.
    for p in &spec.hide_paths {
        let path = p.to_path_buf();
        let inside: Vec<&Exposed> = exposed
            .iter()
            .filter(|e| e.path != path && e.path.starts_with(&path))
            .collect();
        hide(&root, &path, &inside)?;
    }

    // `.git` read-only on top of the writable workspace.
    if let Some(git) = git {
        let target = ws_path.join(".git");
        // a failure is noted by `mount_on`
        root.mount_on(
            git.as_fd(),
            &target,
            false,
            ".git is NOT protected: it could not be bound read-only",
        )?;
    }
    Ok(())
}

/// Open every host path that gets mounted, before the host disappears.
fn gather(spec: &Spec) -> Result<(Sources, Vec<String>)> {
    let mut notes = Vec::new();
    let host_root = open_root()?;

    let ws_path = spec.workspace.to_path_buf();
    let ws = open_below(host_root.as_fd(), &ws_path, OFlags::DIRECTORY).map_err(|e| {
        format!(
            "cannot use the workspace {} ({}); the namespace sandbox needs a real directory with no symbolic link in its path",
            ws_path.display(),
            resolve_reason(e)
        )
    })?;
    let workspace = ctx("cannot clone the workspace", clone_tree(ws.as_fd(), true))?;

    let git = if spec.git_writable {
        None
    } else {
        match openat2(
            &ws,
            ".git",
            OFlags::PATH | OFlags::CLOEXEC,
            Mode::empty(),
            ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS,
        ) {
            Ok(fd)
                if fstat(&fd)
                    .is_ok_and(|s| FileType::from_raw_mode(s.st_mode) == FileType::Directory) =>
            {
                let clone = ctx("cannot clone .git", clone_tree(fd.as_fd(), true))?;
                match sys::set_readonly(clone.as_fd(), true) {
                    Ok(()) => Some(clone),
                    Err(e) => {
                        notes.push(format!(".git is NOT protected: it cannot be made read-only ({e}; this needs Linux 5.12)"));
                        None
                    }
                }
            }
            Ok(_) => {
                notes.push(
                ".git is NOT protected: it is a file, not a directory (a worktree or a submodule)"
                    .into(),
            );
                None
            }
            Err(e) if e == rustix::io::Errno::NOENT => None,
            Err(e) => {
                notes.push(format!(
                    ".git is NOT protected: {}",
                    resolve_reason(e.into())
                ));
                None
            }
        }
    };

    let mut writes = Vec::new();
    for p in &spec.write_paths {
        let path = p.to_path_buf();
        match open_below(host_root.as_fd(), &path, OFlags::empty()) {
            Ok(fd) => writes.push((
                path,
                ctx("cannot clone a writable path", clone_tree(fd.as_fd(), true))?,
            )),
            Err(e) if is_enoent(&e) => {}
            Err(e) => notes.push(format!(
                "not made writable: {} ({})",
                path.display(),
                resolve_reason(e)
            )),
        }
    }

    let mut exposed = Vec::new();
    for p in &spec.expose_paths {
        let path = p.to_path_buf();
        // only a path below a hidden one needs to be brought back
        if !spec
            .hide_paths
            .iter()
            .any(|h| path != h.to_path_buf() && path.starts_with(h.to_path_buf()))
        {
            continue;
        }
        match open_below(host_root.as_fd(), &path, OFlags::empty()) {
            Ok(fd) => {
                let is_dir = ctx("cannot examine an exposed path", fstat(&fd))
                    .map(|s| FileType::from_raw_mode(s.st_mode) == FileType::Directory)?;
                let clone = ctx("cannot clone an exposed path", clone_tree(fd.as_fd(), true))?;
                if spec
                    .expose_read_only
                    .iter()
                    .any(|r| r.to_path_buf() == path)
                {
                    ctx(
                        format!("cannot make {} read-only", path.display()),
                        sys::set_readonly(clone.as_fd(), true),
                    )?;
                }
                exposed.push(Exposed {
                    path,
                    is_dir,
                    clone,
                });
            }
            Err(e) if is_enoent(&e) => {}
            Err(e) => notes.push(format!(
                "not exposed: {} ({})",
                path.display(),
                resolve_reason(e)
            )),
        }
    }

    // A real path bound where a link to it was: only below a hidden path, whose cover is where
    // the mount point is made.
    for link in &spec.expose_as {
        let (source, at) = (link.source.to_path_buf(), link.at.to_path_buf());
        if !spec
            .hide_paths
            .iter()
            .any(|h| at != h.to_path_buf() && at.starts_with(h.to_path_buf()))
        {
            continue;
        }
        match open_below(host_root.as_fd(), &source, OFlags::empty()) {
            Ok(fd) => {
                let is_dir = ctx("cannot examine an exposed path", fstat(&fd))
                    .map(|s| FileType::from_raw_mode(s.st_mode) == FileType::Directory)?;
                let clone = ctx("cannot clone an exposed path", clone_tree(fd.as_fd(), true))?;
                if spec.expose_read_only.iter().any(|r| r.to_path_buf() == at) {
                    ctx(
                        format!("cannot make {} read-only", at.display()),
                        sys::set_readonly(clone.as_fd(), true),
                    )?;
                }
                exposed.push(Exposed {
                    path: at,
                    is_dir,
                    clone,
                });
            }
            Err(e) if is_enoent(&e) => {}
            Err(e) => notes.push(format!(
                "not exposed: {} ({})",
                source.display(),
                resolve_reason(e)
            )),
        }
    }

    let mut dev_nodes = Vec::new();
    for name in DEV_NODES {
        let path = Path::new("/dev").join(name);
        if let Ok(fd) = open_below(host_root.as_fd(), &path, OFlags::empty()) {
            dev_nodes.push((
                *name,
                ctx("cannot clone a device node", clone_tree(fd.as_fd(), false))?,
            ));
        }
    }

    // After the clones above, so that /proc is still the host's (a fully visible one is a
    // condition for mounting a new one) but before the root is replaced.
    let proc_fs = {
        let fs = ctx(
            "cannot open procfs",
            fsopen("proc", FsOpenFlags::FSOPEN_CLOEXEC),
        )?;
        ctx("cannot configure procfs", fsconfig_create(&fs))?;
        ctx(
            "cannot mount a new /proc",
            fsmount(
                &fs,
                FsMountFlags::FSMOUNT_CLOEXEC,
                nosuid_nodev() | MountAttrFlags::MOUNT_ATTR_NOEXEC,
            ),
        )?
    };

    let host = ctx(
        "cannot clone the host mounts",
        clone_tree(host_root.as_fd(), true),
    )?;
    if std::env::var_os(FORCE_REMOUNT_ENV).is_none() {
        ctx(
            "cannot make the host read-only (this needs Linux 5.12)",
            sys::set_readonly(host.as_fd(), true),
        )?;
    }
    Ok((
        Sources {
            host,
            workspace,
            git,
            writes,
            dev_nodes,
            exposed,
            proc_fs,
        },
        notes,
    ))
}

/// A minimal `/dev`: a tmpfs with the harmless device nodes of the host bound onto it. The
/// terminals of the host (`/dev/pts/N`, the console) are not there, so nothing can push
/// input into the user's terminal (CVE-2017-5226).
fn build_dev(root: &Root<'_>, nodes: Vec<(&'static str, OwnedFd)>) -> Result<()> {
    let tmpfs = ctx(
        "cannot make /dev",
        new_tmpfs(
            &[("mode", "0755")],
            nosuid_nodev() | MountAttrFlags::MOUNT_ATTR_NOEXEC,
        ),
    )?;
    if !root.mount_on(tmpfs.as_fd(), Path::new("/dev"), false, "no /dev")? {
        return Ok(());
    }
    let dev = ctx("cannot open /dev", root.resolve(Path::new("/dev"), false))?;
    for (name, clone) in nodes {
        // our own tmpfs: creating the mount point here touches nothing of the host
        ctx(
            "cannot create a device mount point",
            openat(
                &dev,
                name,
                OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::from_raw_mode(0o600),
            ),
        )?;
        let target = ctx(
            "cannot find a device mount point",
            open_below(dev.as_fd(), Path::new(name), OFlags::empty()),
        )?;
        ctx(
            "cannot bind a device node",
            attach(clone.as_fd(), target.as_fd()),
        )?;
    }
    for (name, to) in DEV_LINKS {
        ctx("cannot link in /dev", symlinkat(*to, &dev, *name))?;
    }
    ctx(
        "cannot make /dev/shm",
        mkdirat(&dev, "shm", Mode::from_raw_mode(0o1777)),
    )?;
    let shm = ctx(
        "cannot make /dev/shm",
        new_tmpfs(
            &[("size", SHM_SIZE), ("mode", "1777")],
            nosuid_nodev() | MountAttrFlags::MOUNT_ATTR_NOEXEC,
        ),
    )?;
    let shm_dir = ctx(
        "cannot find /dev/shm",
        open_below(dev.as_fd(), Path::new("shm"), OFlags::DIRECTORY),
    )?;
    ctx(
        "cannot mount /dev/shm",
        attach(shm.as_fd(), shm_dir.as_fd()),
    )?;
    Ok(())
}

/// The empty tmpfs that covers a hidden directory; it is read-only unless something must still
/// be put into it.
fn directory_cover(writable_for_now: bool) -> Result<OwnedFd> {
    let mut attrs = nosuid_nodev() | MountAttrFlags::MOUNT_ATTR_NOEXEC;
    if !writable_for_now {
        attrs |= MountAttrFlags::MOUNT_ATTR_RDONLY;
    }
    ctx(
        "cannot make a cover for a hidden directory",
        new_tmpfs(&[("size", "4k"), ("mode", "0555")], attrs),
    )
}

/// Cover `path`: an empty read-only directory, or an empty file (`/dev/null`). The
/// `exposed` paths below a hidden directory are bound back in afterwards.
///
/// A path that does not exist is skipped (nothing to hide). So is one that cannot be opened
/// for want of permission or because a file is in the way of a directory (`EACCES`,
/// `ENOTDIR`), with a note: the command runs as the same user, with fewer rights than this
/// process, so what this process cannot open it cannot reach either, and refusing to run
/// would only turn a home directory with one unreadable entry into an unusable shell. Any
/// other failure (`ELOOP`, `EXDEV`, `ESTALE`, and `EIO`, which on a network or FUSE file system
/// may pass, so that a later read by the command could succeed where the hide was skipped; and
/// whatever is unexpected) means the path is a
/// link, was swapped or raced, or the kernel said something we do not understand: hiding is
/// what keeps credentials and the sockets of host services from the command, so carrying on
/// with the path possibly exposed would be the one outcome the user cannot be allowed to
/// miss, and nothing runs. This holds for the built-in paths and for `sandbox_hide_paths`
/// alike; the message says how to get out.
fn hide(root: &Root<'_>, path: &Path, exposed: &[&Exposed]) -> Result<()> {
    let target = match root.resolve(path, false) {
        Ok(fd) => fd,
        Err(e) if is_enoent(&e) => return Ok(()),
        Err(e) if is_unreachable(&e) => {
            root.status.note(format!(
                "{} is not hidden: it cannot be opened ({}), and the command, running as the same user, cannot open it either",
                path.display(),
                resolve_reason(e)
            ));
            return Ok(());
        }
        Err(e) => {
            REFUSED.store(true, std::sync::atomic::Ordering::SeqCst);
            return Err(format!(
                "cannot hide {} ({}); the sandbox does not run with it exposed: if you listed it in sandbox_hide_paths, remove it from there (or name the real path), otherwise set sandbox = \"landlock\" or \"off\" to run without hiding anything",
                path.display(),
                resolve_reason(e)
            ));
        }
    };
    let kind = ctx("cannot examine a hidden path", fstat(&target))?;
    let is_dir = FileType::from_raw_mode(kind.st_mode) == FileType::Directory;
    let cover = if is_dir {
        directory_cover(!exposed.is_empty())?
    } else {
        root.resolve(Path::new("/dev/null"), false)
            .and_then(|n| clone_tree(n.as_fd(), false))
            .map_err(|e| {
                format!(
                    "cannot hide {}: there is no /dev/null to cover it with ({e})",
                    path.display()
                )
            })?
    };
    ctx(
        format!("cannot hide {}", path.display()),
        attach(cover.as_fd(), target.as_fd()),
    )?;
    if is_dir && !exposed.is_empty() {
        expose_in_cover(root, path, exposed)?;
    }
    Ok(())
}

/// Bind the `exposed` paths back into the cover of `dir`, then make the cover read-only.
/// The cover is our own tmpfs, which is the only place where the mount points are made.
fn expose_in_cover(root: &Root<'_>, dir: &Path, exposed: &[&Exposed]) -> Result<()> {
    let mut own = Root {
        fd: ctx("cannot copy the root descriptor", root.fd.try_clone())?,
        status: root.status,
        own: vec![dir.to_path_buf()],
    };
    for e in exposed {
        let placed = own
            .mount_point(&e.path, e.is_dir)
            .map_err(resolve_reason)
            .and_then(|target| {
                attach(e.clone.as_fd(), target.as_fd()).map_err(|err| err.to_string())
            });
        if let Err(why) = placed {
            root.status
                .note(format!("not exposed: {} ({why})", e.path.display()));
        }
    }
    own.own.clear();
    let cover = ctx("cannot find the hidden directory", own.resolve(dir, false))?;
    // Not recursive: what was bound back keeps its own access. If this fails the cover stays
    // writable, which is a note and not an error because it is still a hide: it is an empty
    // tmpfs of a few kilobytes that masks the real directory, so nothing of the host is
    // readable or changeable through it; the command can only put a little data of its own
    // into it, and that vanishes with the namespace.
    if let Err(e) = sys::set_readonly(cover.as_fd(), false) {
        root.status.note(format!(
            "{} is hidden, but its cover could not be made read-only ({e})",
            dir.display()
        ));
    }
    Ok(())
}

/// One line of `/proc/self/mountinfo`.
#[derive(Debug, PartialEq, Eq)]
pub struct MountEntry {
    pub mount_point: PathBuf,
    pub options: Vec<String>,
}

/// The kernel escapes space, tab, newline and backslash in a mount point as `\ooo`.
fn unescape_octal(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let octal = (b[i] == b'\\' && i + 3 < b.len())
            .then(|| {
                std::str::from_utf8(&b[i + 1..i + 4])
                    .ok()
                    .and_then(|d| u8::from_str_radix(d, 8).ok())
            })
            .flatten();
        match octal {
            Some(v) => {
                out.push(v);
                i += 4;
            }
            None => {
                out.push(b[i]);
                i += 1;
            }
        }
    }
    out
}

pub fn parse_mountinfo(text: &str) -> Vec<MountEntry> {
    use std::os::unix::ffi::OsStringExt;
    text.lines()
        .filter_map(|line| {
            // id parent major:minor root mount-point options [optional fields] - fstype source super-options
            let mut f = line.split(' ');
            let mount_point = f.nth(4)?;
            let options = f.next()?;
            Some(MountEntry {
                mount_point: PathBuf::from(std::ffi::OsString::from_vec(unescape_octal(
                    mount_point,
                ))),
                options: options.split(',').map(str::to_string).collect(),
            })
        })
        .collect()
}

/// The mounts a path can lead to: when several are stacked on one mount point only the last
/// listed, the topmost, can be reached, and a remount through the path would hit it.
pub fn reachable(entries: Vec<MountEntry>) -> Vec<MountEntry> {
    let mut out: Vec<MountEntry> = Vec::new();
    for e in entries {
        match out.iter_mut().find(|o| o.mount_point == e.mount_point) {
            Some(slot) => *slot = e,
            None => out.push(e),
        }
    }
    out
}

/// The `MS_*` flags that a remount must repeat to keep the (possibly locked) properties of
/// a mount, plus `MS_RDONLY`.
pub fn readonly_remount_flags(options: &[String]) -> libc::c_ulong {
    let mut flags = libc::MS_BIND | libc::MS_REMOUNT | libc::MS_RDONLY;
    for o in options {
        flags |= match o.as_str() {
            "nosuid" => libc::MS_NOSUID,
            "nodev" => libc::MS_NODEV,
            "noexec" => libc::MS_NOEXEC,
            "noatime" => libc::MS_NOATIME,
            "nodiratime" => libc::MS_NODIRATIME,
            "relatime" => libc::MS_RELATIME,
            "strictatime" => libc::MS_STRICTATIME,
            _ => 0,
        };
    }
    flags
}

/// The fallback for kernels without `mount_setattr`: remount every mount of the tree
/// read-only one by one, as `mountinfo` lists them.
fn remount_all_readonly() -> Result<()> {
    let text = ctx(
        "cannot read the mount table",
        std::fs::read_to_string("/proc/self/mountinfo"),
    )?;
    for entry in reachable(parse_mountinfo(&text)) {
        if entry.options.iter().any(|o| o == "ro") {
            continue;
        }
        let flags = readonly_remount_flags(&entry.options);
        let target = std::ffi::CString::new(entry.mount_point.as_os_str().as_bytes())
            .map_err(|_| "a mount point contains a NUL byte".to_string())?;
        // SAFETY: mount(2) with a valid NUL-terminated target and no source or data.
        let r = unsafe {
            libc::mount(
                std::ptr::null(),
                target.as_ptr(),
                std::ptr::null(),
                flags,
                std::ptr::null(),
            )
        };
        if r < 0 {
            return Err(format!(
                "cannot make {} read-only: {}",
                entry.mount_point.display(),
                io::Error::last_os_error()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNTINFO: &str = "\
22 1 259:2 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw
23 22 0:21 / /proc rw,nosuid,nodev,noexec,relatime shared:12 - proc proc rw
40 22 0:33 / /mnt/with\\040space ro,nosuid,nodev,noatime - tmpfs tmpfs ro
41 22 0:34 / /mnt/back\\134slash rw - tmpfs tmpfs rw
";

    #[test]
    fn only_errors_the_command_would_share_are_skipped() {
        let skipped = |errno| is_unreachable(&io::Error::from_raw_os_error(errno));
        assert!(skipped(libc::EACCES));
        assert!(skipped(libc::ENOTDIR));
        // transient on network and FUSE file systems: the command could read it later
        assert!(!skipped(libc::EIO));
        assert!(!skipped(libc::ELOOP));
        assert!(!skipped(libc::ESTALE));
    }

    #[test]
    fn mountinfo_lines_give_mount_points_and_options() {
        let m = parse_mountinfo(MOUNTINFO);
        assert_eq!(m.len(), 4);
        assert_eq!(m[0].mount_point, PathBuf::from("/"));
        assert_eq!(m[0].options, ["rw", "relatime"]);
        assert_eq!(m[1].mount_point, PathBuf::from("/proc"));
        assert_eq!(
            m[1].options,
            ["rw", "nosuid", "nodev", "noexec", "relatime"]
        );
    }

    #[test]
    fn escaped_mount_points_are_decoded() {
        let m = parse_mountinfo(MOUNTINFO);
        assert_eq!(m[2].mount_point, PathBuf::from("/mnt/with space"));
        assert_eq!(m[3].mount_point, PathBuf::from("/mnt/back\\slash"));
    }

    #[test]
    fn a_readonly_remount_keeps_the_locked_flags() {
        let opts: Vec<String> = ["rw", "nosuid", "nodev", "noexec", "relatime"]
            .map(String::from)
            .to_vec();
        let f = readonly_remount_flags(&opts);
        for want in [
            libc::MS_BIND,
            libc::MS_REMOUNT,
            libc::MS_RDONLY,
            libc::MS_NOSUID,
            libc::MS_NODEV,
            libc::MS_NOEXEC,
            libc::MS_RELATIME,
        ] {
            assert!(f & want == want, "{want:#x} missing from {f:#x}");
        }
        assert_eq!(f & libc::MS_NOATIME, 0);
    }

    #[test]
    fn only_the_topmost_of_stacked_mounts_is_reachable() {
        let text = "28 56 0:36 / /proc/sys/fs/binfmt_misc rw,relatime - autofs systemd-1 rw\n\
                    34 28 0:3 / /proc/sys/fs/binfmt_misc rw,nosuid,nodev,noexec,relatime - binfmt_misc b rw\n\
                    22 1 259:2 / / rw,relatime - ext4 /dev/x rw\n";
        let r = reachable(parse_mountinfo(text));
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].mount_point, PathBuf::from("/proc/sys/fs/binfmt_misc"));
        assert!(r[0].options.contains(&"nosuid".to_string()));
    }

    #[test]
    fn garbage_lines_are_skipped() {
        assert!(parse_mountinfo("short line\n\n").is_empty());
    }
}
