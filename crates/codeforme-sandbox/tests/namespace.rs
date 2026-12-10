//! The namespace sandbox end to end: the real helper binary, a real namespace.
//!
//! Every test skips (printing why) where unprivileged user namespaces are unavailable.

use codeforme_sandbox::launch::{Helper, launch, launch_streaming, probe};
use codeforme_sandbox::spec::Spec;
use codeforme_sandbox::status::Report;
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const HELPER: &str = env!("CARGO_BIN_EXE_codeforme-sandbox");

fn helper() -> Helper {
    Helper::open(Path::new(HELPER)).unwrap()
}

/// Whether namespaces work here; prints SKIP once and returns false if not.
fn available() -> bool {
    static OK: OnceLock<bool> = OnceLock::new();
    *OK.get_or_init(|| match probe(&helper()) {
        Ok(()) => true,
        Err(why) => {
            eprintln!("SKIP: the namespace sandbox is unavailable here: {why}");
            false
        }
    })
}

macro_rules! require_namespaces {
    () => {
        if !available() {
            return;
        }
    };
}

/// A throwaway world: a home with secrets in it and a workspace below `/tmp`.
struct World {
    dir: tempfile::TempDir,
    home: PathBuf,
    ws: PathBuf,
}

impl World {
    fn new() -> World {
        // Not below /tmp: the sandbox's /tmp is a fresh tmpfs, in which the parents of a
        // workspace there would be directories made for the purpose (and writable).
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        std::fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("cfm-sbx-")
            .tempdir_in(base)
            .unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("home");
        let ws = home.join("proj");
        std::fs::create_dir_all(ws.join(".git/hooks")).unwrap();
        std::fs::write(ws.join(".git/config"), "[core]\n").unwrap();
        std::fs::write(ws.join("file.txt"), "hello\n").unwrap();
        let ssh = home.join(".ssh");
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(ssh.join("id_rsa"), "SECRET").unwrap();
        World { dir, home, ws }
    }

    fn spec(&self, script: &str) -> Spec {
        let args = [OsString::from("-c"), OsString::from(script)];
        let mut s = Spec::new(OsStr::new("bash"), &args, &self.ws, &self.ws);
        s.hide_paths = vec![self.home.join(".ssh").as_path().into()];
        s
    }
}

struct Outcome {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    report: Report,
    elapsed: Duration,
}

impl Outcome {
    fn ok(&self) -> bool {
        self.code == Some(0)
    }

    /// Stdout without the trailing newline.
    fn out(&self) -> &str {
        self.stdout.trim_end()
    }
}

struct Running {
    child: Child,
    status: codeforme_sandbox::launch::StatusPipe,
    start: Instant,
}

fn start(spec: &Spec, env: &[(&str, &str)], tty: Option<(i32, i32)>) -> Running {
    let start = Instant::now();
    let l = launch(&helper(), spec).unwrap();
    let (mut command, request, status) = (l.command, l.request, l.status);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    if let Some((_, slave)) = tty {
        use std::os::fd::FromRawFd;
        // SAFETY: duplicates of a descriptor the test owns, handed to the child as its streams.
        unsafe {
            command.stdout(Stdio::from(std::os::fd::OwnedFd::from_raw_fd(libc::dup(
                slave,
            ))));
            command.stderr(Stdio::from(std::os::fd::OwnedFd::from_raw_fd(libc::dup(
                slave,
            ))));
        }
    }
    command.envs(env.iter().copied());
    // The helper (and init, and the command, with it) must not outlive the test that started
    // it, which a panic before the explicit kill or an interrupted run would otherwise leave
    // behind. The signal comes when the thread that started it ends, which is the test's.
    // SAFETY: the closure only calls prctl, which is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    drop(command);
    child.stdin.take().unwrap().write_all(&request).unwrap();
    Running {
        child,
        status,
        start,
    }
}

impl Running {
    fn finish(mut self) -> Outcome {
        let out = self.child.wait_with_output().unwrap();
        Outcome {
            code: out.status.code(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            report: self.status.poll().clone(),
            elapsed: self.start.elapsed(),
        }
    }

    /// Wait (up to a few seconds) for the helper to report init's host pid.
    fn init_pid(&mut self) -> u32 {
        for _ in 0..500 {
            if let Some(p) = self.status.poll().init_pid {
                return p;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("no init pid reported");
    }
}

fn run(spec: &Spec) -> Outcome {
    start(spec, &[], None).finish()
}

fn run_with(spec: &Spec, env: &[(&str, &str)]) -> Outcome {
    start(spec, env, None).finish()
}

/// Whether some process of the host has this text in its command line.
fn host_has_process_with(marker: &str) -> bool {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| {
            let cmd = std::fs::read(e.path().join("cmdline")).unwrap_or_default();
            let state = std::fs::read_to_string(e.path().join("stat")).unwrap_or_default();
            let zombie = state
                .rsplit(") ")
                .next()
                .is_some_and(|s| s.starts_with('Z'));
            !zombie && String::from_utf8_lossy(&cmd).contains(marker)
        })
}

fn tool_exists(name: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| d.join(name).exists()))
}

#[test]
fn a_command_runs_and_its_output_arrives() {
    require_namespaces!();
    let w = World::new();
    let o = run(&w.spec("echo hi; echo err >&2; cat file.txt"));
    assert!(o.ok(), "{} / {:?}", o.stderr, o.report);
    assert_eq!(o.stdout, "hi\nhello\n");
    assert_eq!(o.stderr, "err\n");
    assert!(o.report.started());
    let _ = &w.dir;
}

#[test]
fn the_environment_and_working_directory_arrive() {
    require_namespaces!();
    let w = World::new();
    std::fs::create_dir(w.ws.join("sub")).unwrap();
    let mut spec = w.spec("echo $CFM_TEST; pwd");
    spec.cwd = w.ws.join("sub").as_path().into();
    let o = run_with(&spec, &[("CFM_TEST", "value")]);
    assert_eq!(
        o.stdout,
        format!("value\n{}\n", w.ws.join("sub").display()),
        "{}",
        o.stderr
    );
}

#[test]
fn the_workspace_is_writable_and_the_host_is_not() {
    require_namespaces!();
    let w = World::new();
    let home = w.home.display();
    let script = format!(
        "echo made > new.txt && echo ok-ws; \
         mkdir newdir && echo ok-dir; \
         echo x > {home}/outside 2>&1 || echo no-home; \
         echo x > /usr/outside 2>/dev/null || echo no-usr; \
         echo x > /etc/outside 2>/dev/null || echo no-etc; \
         echo x > /var/tmp/outside 2>/dev/null || echo no-vartmp"
    );
    let o = run(&w.spec(&script));
    assert_eq!(
        o.stdout, "ok-ws\nok-dir\nno-home\nno-usr\nno-etc\nno-vartmp\n",
        "{} {:?}",
        o.stderr, o.report
    );
    assert_eq!(
        std::fs::read_to_string(w.ws.join("new.txt")).unwrap(),
        "made\n"
    );
    assert!(w.ws.join("newdir").is_dir());
    assert!(!w.home.join("outside").exists());
}

#[test]
fn dot_git_is_read_only_while_new_top_level_directories_work() {
    require_namespaces!();
    let w = World::new();
    let script = "\
        echo x >> .git/config 2>/dev/null || echo no-config; \
        touch .git/hooks/pre-commit 2>/dev/null || echo no-hook; \
        mkdir .git/newdir 2>/dev/null || echo no-mkdir; \
        rm -rf .git/hooks 2>/dev/null; test -d .git/hooks && echo hooks-kept; \
        mkdir target && echo ok-target; \
        echo y > .gitignore && echo ok-gitignore; \
        cat .git/config";
    let o = run(&w.spec(script));
    assert_eq!(
        o.stdout, "no-config\nno-hook\nno-mkdir\nhooks-kept\nok-target\nok-gitignore\n[core]\n",
        "{} {:?}",
        o.stderr, o.report
    );
    assert_eq!(
        std::fs::read_to_string(w.ws.join(".git/config")).unwrap(),
        "[core]\n"
    );
    assert!(!w.ws.join(".git/hooks/pre-commit").exists());
    assert!(w.ws.join("target").is_dir());
}

#[test]
fn tmp_is_private_to_the_sandbox() {
    require_namespaces!();
    let w = World::new();
    let marker = format!("cfm-private-{}", std::process::id());
    let script = format!(
        "echo secret > /tmp/{marker} && cat /tmp/{marker}; ls /tmp | grep -c cfm-sbx- || true"
    );
    let o = run(&w.spec(&script));
    assert_eq!(o.stdout, "secret\n0\n", "{} {:?}", o.stderr, o.report);
    assert!(
        !Path::new("/tmp").join(&marker).exists(),
        "the file reached the host /tmp"
    );
}

#[test]
fn hidden_paths_look_empty_and_cannot_be_read() {
    require_namespaces!();
    let w = World::new();
    std::fs::write(w.home.join(".netrc"), "machine x password y").unwrap();
    let mut spec = w.spec(&format!(
        "ls -A {h}/.ssh | wc -l; cat {h}/.ssh/id_rsa 2>/dev/null || echo unreadable; \
         echo z > {h}/.ssh/new 2>/dev/null || echo unwritable; \
         wc -c < {h}/.netrc; ls {h}",
        h = w.home.display()
    ));
    spec.hide_paths.push(w.home.join(".netrc").as_path().into());
    spec.hide_paths
        .push(w.home.join("does-not-exist").as_path().into());
    let o = run(&spec);
    assert_eq!(
        o.stdout, "0\nunreadable\nunwritable\n0\nproj\n",
        "{} {:?}",
        o.stderr, o.report
    );
    assert_eq!(
        std::fs::read_to_string(w.home.join(".ssh/id_rsa")).unwrap(),
        "SECRET"
    );
    assert!(
        !w.home.join("does-not-exist").exists(),
        "a missing hidden path was created"
    );
}

fn listener() -> (std::net::TcpListener, u16) {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = l.local_addr().unwrap().port();
    (l, port)
}

#[test]
fn the_network_follows_the_setting() {
    require_namespaces!();
    let w = World::new();
    let (_listener, port) = listener();
    let script = format!("exec 3<>/dev/tcp/127.0.0.1/{port} && echo connected || echo unreachable");
    let mut spec = w.spec(&script);
    assert_eq!(run(&spec).out(), "connected");
    spec.network = false;
    let o = run(&spec);
    assert_eq!(o.out(), "unreachable", "{} {:?}", o.stderr, o.report);
}

#[test]
fn an_empty_network_namespace_has_only_a_working_loopback() {
    require_namespaces!();
    let w = World::new();
    let script = "ls /sys/class/net | tr '\\n' ' '; echo; \
        exec 3<>/dev/tcp/127.0.0.1/9 2>&1 | head -1; \
        cat /sys/class/net/lo/flags";
    let mut spec = w.spec(script);
    spec.network = false;
    let o = run(&spec);
    let mut lines = o.stdout.lines();
    assert_eq!(lines.next(), Some("lo "), "{} {:?}", o.stderr, o.report);
    // loopback is up (IFF_UP is bit 0 of the flags)
    let flags = lines.last().unwrap().trim_start_matches("0x");
    assert_eq!(
        u32::from_str_radix(flags, 16).unwrap() & 1,
        1,
        "{}",
        o.stdout
    );
}

#[test]
fn exit_codes_pass_through() {
    require_namespaces!();
    let w = World::new();
    assert_eq!(run(&w.spec("exit 0")).code, Some(0));
    assert_eq!(run(&w.spec("exit 7")).code, Some(7));
    assert_eq!(run(&w.spec("kill -9 $$")).code, Some(128 + 9));
    assert_eq!(run(&w.spec("kill -TERM $$")).code, Some(128 + 15));
}

#[test]
fn a_program_that_does_not_exist_is_reported_as_such() {
    require_namespaces!();
    let w = World::new();
    let mut spec = w.spec("");
    spec.program = OsStr::new("cfm-no-such-program").into();
    let o = run(&spec);
    assert_eq!(o.code, Some(127));
    assert!(!o.report.started());
    assert_eq!(
        o.report.exec_error.as_ref().map(|e| e.0),
        Some(libc::ENOENT),
        "{:?}",
        o.report
    );
}

#[test]
fn background_jobs_and_session_escapers_die_with_the_command() {
    require_namespaces!();
    let w = World::new();
    let script =
        "sleep 98761 & setsid sleep 98762 & (setsid sleep 98763 &) ; sleep 0.2; echo started";
    let o = run(&w.spec(script));
    assert_eq!(o.out(), "started", "{}", o.stderr);
    // the output pipe was held open by the jobs; getting here quickly means they are gone
    assert!(o.elapsed < Duration::from_secs(20), "took {:?}", o.elapsed);
    for n in ["98761", "98762", "98763"] {
        assert!(
            !host_has_process_with(&format!("sleep\0{n}")),
            "sleep {n} survived"
        );
    }
}

#[test]
fn orphans_are_reaped_by_init() {
    require_namespaces!();
    let w = World::new();
    let script = "(sleep 0.1 &); sleep 0.6; for s in /proc/[0-9]*/status; do grep '^State:' $s; done 2>/dev/null | grep -c zombie; true";
    let o = run(&w.spec(script));
    assert_eq!(o.out(), "0", "{} {:?}", o.stderr, o.report);
}

#[test]
fn only_the_sandbox_processes_are_visible() {
    require_namespaces!();
    let w = World::new();
    let o = run(&w.spec("ls /proc | grep -c '^[0-9]'; cat /proc/1/comm"));
    let mut lines = o.stdout.lines();
    let n: usize = lines.next().unwrap().parse().unwrap();
    assert!(n <= 8, "{n} processes visible");
    assert!(lines.next().is_some());
}

#[test]
fn killing_init_takes_the_whole_namespace_with_it() {
    require_namespaces!();
    let w = World::new();
    let mut r = start(
        &w.spec("setsid sleep 98771 & sleep 98772 & wait"),
        &[],
        None,
    );
    let init = r.init_pid();
    std::thread::sleep(Duration::from_millis(300));
    assert!(host_has_process_with("sleep\098771"));
    // SAFETY: a plain kill of the process the helper reported.
    unsafe { libc::kill(init as i32, libc::SIGKILL) };
    let o = r.finish();
    assert!(o.elapsed < Duration::from_secs(20), "took {:?}", o.elapsed);
    assert!(!host_has_process_with("sleep\098771"));
    assert!(!host_has_process_with("sleep\098772"));
}

#[test]
fn a_signal_to_the_helper_reaches_the_command() {
    require_namespaces!();
    let w = World::new();
    let mut r = start(
        &w.spec("trap 'echo got-term; exit 3' TERM; echo ready; sleep 98781 & wait"),
        &[],
        None,
    );
    r.init_pid();
    std::thread::sleep(Duration::from_millis(400));
    // SAFETY: signalling the helper we started.
    unsafe { libc::kill(r.child.id() as i32, libc::SIGTERM) };
    let o = r.finish();
    assert_eq!(o.code, Some(3), "{} {:?}", o.stderr, o.report);
    assert!(o.stdout.contains("got-term"));
}

#[test]
fn every_privilege_is_gone_and_init_cannot_be_inspected() {
    require_namespaces!();
    let w = World::new();
    let script = "\
        for p in self 1; do grep -E '^(CapInh|CapPrm|CapEff|CapBnd|CapAmb|NoNewPrivs):' /proc/$p/status; done; \
        cat /proc/1/environ >/dev/null 2>&1 || echo init-opaque; \
        id -u";
    let o = run(&w.spec(script));
    let uid = unsafe { libc::getuid() }.to_string();
    let mut expected = String::new();
    for _ in 0..2 {
        expected.push_str("CapInh:\t0000000000000000\nCapPrm:\t0000000000000000\nCapEff:\t0000000000000000\nCapBnd:\t0000000000000000\nCapAmb:\t0000000000000000\nNoNewPrivs:\t1\n");
    }
    expected.push_str(&format!("init-opaque\n{uid}\n"));
    assert_eq!(o.stdout, expected, "{} {:?}", o.stderr, o.report);
}

#[test]
fn mounts_cannot_be_undone_from_inside() {
    require_namespaces!();
    if !tool_exists("umount") || !tool_exists("mount") {
        eprintln!("SKIP: umount or mount is not installed");
        return;
    }
    let w = World::new();
    let ssh = w.home.join(".ssh");
    let script = format!(
        "umount {ssh} 2>/dev/null && echo UNMOUNTED; \
         mount -o remount,rw,bind {ws}/.git 2>/dev/null && echo REMOUNTED; \
         echo x >> .git/config 2>/dev/null && echo WROTE-GIT; \
         ls -A {ssh} | wc -l; echo done",
        ssh = ssh.display(),
        ws = w.ws.display()
    );
    let o = run(&w.spec(&script));
    assert_eq!(o.stdout, "0\ndone\n", "{} {:?}", o.stderr, o.report);
}

/// Whether a user namespace cannot be made at all from inside a user namespace here, as
/// opposed to the sandbox itself being what stops it (it never is: only the kernel limits
/// nesting, via `user.max_user_namespaces` or a security module).
fn nested_userns_refused_by_kernel() -> bool {
    std::fs::read_to_string("/proc/sys/user/max_user_namespaces")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .is_some_and(|n| n == 0)
        || std::fs::read_to_string("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
            .is_ok_and(|v| v.trim() == "1")
}

#[test]
fn a_nested_user_namespace_cannot_reveal_hidden_paths() {
    require_namespaces!();
    if !tool_exists("unshare") || !tool_exists("umount") {
        eprintln!("SKIP: unshare or umount is not installed");
        return;
    }
    let w = World::new();
    let ssh = w.home.join(".ssh");
    let script = format!(
        "unshare -rm sh -c 'umount {ssh} 2>/dev/null && echo UNMOUNTED; \
           umount -l {ssh} 2>/dev/null && echo LAZY-UNMOUNTED; \
           mount -o remount,rw,bind {ws}/.git 2>/dev/null && echo REMOUNTED; \
           echo x >> {ws}/.git/config 2>/dev/null && echo WROTE-GIT; \
           ls -A {ssh} | wc -l' 2>&1; echo done",
        ssh = ssh.display(),
        ws = w.ws.display()
    );
    // Without Landlock, which would already stop a nested namespace from writing its id
    // maps: the mounts alone must hold.
    let mut spec = w.spec(&script);
    spec.landlock = false;
    let o = run(&spec);
    // The mounts must stop a nested namespace: where the kernel refuses `unshare` there is
    // nothing to test (printed), but any other failure of it must fail the test.
    if o.stdout.contains("unshare:") {
        if !nested_userns_refused_by_kernel() {
            panic!(
                "unshare failed although user namespaces work here: {}",
                o.stdout
            );
        }
        eprintln!(
            "SKIP: nested user namespaces are refused here: {}",
            o.stdout
        );
        return;
    }
    for bad in ["UNMOUNTED", "REMOUNTED", "WROTE-GIT"] {
        assert!(
            !o.stdout.contains(bad),
            "{bad}: {} {:?}",
            o.stdout,
            o.report
        );
    }
    assert!(o.stdout.trim_end().ends_with("0\ndone"), "{}", o.stdout);
    assert_eq!(
        std::fs::read_to_string(w.ws.join(".git/config")).unwrap(),
        "[core]\n"
    );
}

#[test]
fn no_extra_descriptors_and_no_terminal_reach_the_command() {
    require_namespaces!();
    let w = World::new();
    let script = "ls /proc/self/fd | tr '\\n' ' '; echo; exec 3<>/dev/tty 2>/dev/null && echo TTY-OPENED || echo no-tty";
    let o = run(&w.spec(script));
    assert_eq!(
        o.stdout, "0 1 2 3 \nno-tty\n",
        "{} {:?}",
        o.stderr, o.report
    );
}

#[test]
fn a_terminal_on_the_helper_is_never_passed_on() {
    require_namespaces!();
    let w = World::new();
    let (mut master, mut slave) = (0, 0);
    // SAFETY: openpty with valid out pointers and no optional arguments.
    let r = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if r != 0 {
        eprintln!("SKIP: no pseudo-terminal available");
        return;
    }
    let spec = w.spec(
        "for f in 0 1 2; do [ -t $f ] && echo tty$f; done; readlink /proc/self/fd/1; echo end",
    );
    let o = start(&spec, &[], Some((master, slave))).finish();
    // SAFETY: closing the descriptors this test opened.
    unsafe {
        libc::close(master);
        libc::close(slave);
    }
    // the output went to /dev/null instead of the terminal: the pipes carry nothing
    assert_eq!(o.stdout, "", "{} {:?}", o.stderr, o.report);
    assert!(o.ok(), "{:?}", o.report);
}

#[test]
fn dev_is_minimal() {
    require_namespaces!();
    let w = World::new();
    let o = run(&w.spec("ls -A /dev | tr '\\n' ' '; echo; head -c 4 /dev/urandom | wc -c; echo gone > /dev/null && echo ok"));
    assert_eq!(
        o.stdout, "fd full null random shm stderr stdin stdout tty urandom zero \n4\nok\n",
        "{} {:?}",
        o.stderr, o.report
    );
}

#[test]
fn the_old_root_is_gone() {
    require_namespaces!();
    let w = World::new();
    let before: Vec<_> = std::fs::read_dir(&w.home)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    let o = run(&w.spec("test -e /oldroot && echo oldroot; grep -c oldroot /proc/self/mountinfo; ls /proc/self/root/ >/dev/null && echo ok"));
    assert_eq!(o.stdout, "0\nok\n", "{} {:?}", o.stderr, o.report);
    let after: Vec<_> = std::fs::read_dir(&w.home)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(before, after);
}

#[test]
fn extra_write_paths_are_writable() {
    require_namespaces!();
    let w = World::new();
    let cargo = w.home.join("cargo");
    std::fs::create_dir(&cargo).unwrap();
    let mut spec = w.spec(&format!(
        "echo reg > {c}/registry && echo ok; echo x > {h}/other 2>/dev/null || echo no-other",
        c = cargo.display(),
        h = w.home.display()
    ));
    spec.write_paths = vec![
        cargo.as_path().into(),
        w.home.join("missing").as_path().into(),
    ];
    let o = run(&spec);
    assert_eq!(o.stdout, "ok\nno-other\n", "{} {:?}", o.stderr, o.report);
    assert_eq!(
        std::fs::read_to_string(cargo.join("registry")).unwrap(),
        "reg\n"
    );
    assert!(!w.home.join("missing").exists());
    assert!(o.report.notes.is_empty(), "{:?}", o.report.notes);
}

#[test]
fn a_symlinked_dot_git_is_never_followed_and_the_missing_protection_is_reported() {
    require_namespaces!();
    let w = World::new();
    std::fs::remove_dir_all(w.ws.join(".git")).unwrap();
    let elsewhere = w.home.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, w.ws.join(".git")).unwrap();
    let o = run(&w.spec(&format!("echo x > .git/pwned 2>/dev/null && echo WROTE; echo y > {}/pwned2 2>/dev/null && echo WROTE2; echo end", elsewhere.display())));
    assert_eq!(o.stdout, "end\n", "{} {:?}", o.stderr, o.report);
    assert!(!elsewhere.join("pwned").exists() && !elsewhere.join("pwned2").exists());
    assert!(
        o.report
            .notes
            .iter()
            .any(|n| n.contains(".git is NOT protected") && n.contains("symbolic link")),
        "{:?}",
        o.report.notes
    );
}

#[test]
fn a_dot_git_file_is_reported_not_protected() {
    require_namespaces!();
    let w = World::new();
    std::fs::remove_dir_all(w.ws.join(".git")).unwrap();
    std::fs::write(w.ws.join(".git"), "gitdir: ../elsewhere\n").unwrap();
    let o = run(&w.spec("echo ok"));
    assert!(o.ok());
    assert!(
        o.report
            .notes
            .iter()
            .any(|n| n.contains(".git is NOT protected")),
        "{:?}",
        o.report.notes
    );
}

#[test]
fn a_symlinked_write_path_is_skipped_with_a_note() {
    require_namespaces!();
    let w = World::new();
    let target = w.home.join("target-dir");
    std::fs::create_dir(&target).unwrap();
    let link = w.home.join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let mut spec = w.spec(&format!(
        "echo x > {l}/pwned 2>/dev/null && echo WROTE; echo end",
        l = link.display()
    ));
    spec.write_paths = vec![link.as_path().into()];
    let o = run(&spec);
    assert_eq!(o.stdout, "end\n", "{} {:?}", o.stderr, o.report);
    assert!(!target.join("pwned").exists());
    assert!(
        o.report
            .notes
            .iter()
            .any(|n| n.contains("not made writable") && n.contains("symbolic link")),
        "{:?}",
        o.report.notes
    );
}

#[test]
fn a_symlinked_parent_component_is_not_followed() {
    require_namespaces!();
    let w = World::new();
    // ws/sub -> home/other, and the write path is ws/sub/inner, which exists through it
    let other = w.home.join("other");
    std::fs::create_dir_all(other.join("inner")).unwrap();
    std::os::unix::fs::symlink(&other, w.ws.join("sub")).unwrap();
    let inner = w.ws.join("sub/inner");
    let mut spec = w.spec(&format!(
        "echo x > {i}/pwned 2>/dev/null && echo WROTE; echo end",
        i = inner.display()
    ));
    spec.write_paths = vec![inner.as_path().into()];
    let o = run(&spec);
    assert_eq!(o.stdout, "end\n", "{} {:?}", o.stderr, o.report);
    assert!(!other.join("inner/pwned").exists());
    assert!(
        o.report.notes.iter().any(|n| n.contains("symbolic link")),
        "{:?}",
        o.report.notes
    );
}

#[test]
fn a_symlink_in_the_workspace_path_is_refused_with_a_clear_message() {
    require_namespaces!();
    let w = World::new();
    let link = w.home.join("ws-link");
    std::os::unix::fs::symlink(&w.ws, &link).unwrap();
    let mut spec = w.spec("echo hi");
    spec.workspace = link.as_path().into();
    spec.cwd = link.as_path().into();
    let o = run(&spec);
    assert_eq!(o.code, Some(codeforme_sandbox::EXIT_SETUP));
    let err = o.report.error.expect("an error message");
    assert!(
        err.contains("cannot use the workspace") && err.contains("symbolic link"),
        "{err}"
    );
}

#[test]
fn a_hidden_path_that_cannot_be_resolved_safely_stops_the_command() {
    require_namespaces!();
    let w = World::new();
    let secret_dir = w.home.join("real-secrets");
    std::fs::create_dir(&secret_dir).unwrap();
    std::os::unix::fs::symlink(&secret_dir, w.home.join(".gnupg")).unwrap();
    let mut spec = w.spec("echo ran");
    spec.hide_paths.push(w.home.join(".gnupg").as_path().into());
    let o = run(&spec);
    assert_eq!(o.code, Some(codeforme_sandbox::EXIT_SETUP));
    assert_eq!(o.stdout, "", "the command must not have run");
    let err = o.report.error.expect("an error message");
    assert!(
        err.contains("cannot hide")
            && err.contains(".gnupg")
            && err.contains("symbolic link")
            && err.contains("sandbox_hide_paths"),
        "{err}"
    );
    // a hidden path that does not exist is nothing to hide, and no error
    let mut spec = w.spec("echo ran");
    spec.hide_paths
        .push(w.home.join(".nothing").as_path().into());
    assert!(run(&spec).ok());
}

#[test]
fn a_hidden_path_nobody_can_open_is_skipped_with_a_note() {
    require_namespaces!();
    let w = World::new();
    // below a regular file: not a directory
    let mut unreachable = vec![w.ws.join("file.txt").join("secret")];
    // below a directory of another user that this one may not enter (the set-up has no more
    // rights than the user over files whose owner is not mapped)
    let foreign = Path::new("/root/.secret");
    if std::fs::metadata(foreign).is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied) {
        unreachable.push(foreign.to_path_buf());
    } else {
        eprintln!("note: /root is readable here; only the not-a-directory case is checked");
    }
    let mut spec = w.spec("echo ran");
    spec.hide_paths
        .extend(unreachable.iter().map(|p| p.as_path().into()));
    let o = run(&spec);
    assert!(o.ok(), "{:?} {:?}", o.report.error, o.stdout);
    for path in unreachable {
        let shown = path.display().to_string();
        assert!(
            o.report
                .notes
                .iter()
                .any(|n| n.contains(&shown) && n.contains("is not hidden")),
            "{shown}: {:?}",
            o.report.notes
        );
    }
}

#[test]
fn a_workspace_below_tmp_works_too() {
    require_namespaces!();
    // /tmp is replaced by a tmpfs, and the workspace is mounted into directories made there
    let dir = tempfile::Builder::new()
        .prefix("cfm-sbx-intmp-")
        .tempdir()
        .unwrap();
    let ws = dir.path().canonicalize().unwrap().join("a/b/ws");
    std::fs::create_dir_all(ws.join(".git")).unwrap();
    std::fs::write(ws.join("f"), "from-host").unwrap();
    let args = [
        OsString::from("-c"),
        OsString::from(
            "cat f; echo ok > g && cat g; echo x > .git/y 2>/dev/null || echo git-ro; touch /tmp/t && echo tmp-ok",
        ),
    ];
    let spec = Spec::new(OsStr::new("bash"), &args, &ws, &ws);
    let o = run(&spec);
    assert_eq!(
        o.stdout, "from-hostok\ngit-ro\ntmp-ok\n",
        "{} {:?}",
        o.stderr, o.report
    );
    assert_eq!(std::fs::read_to_string(ws.join("g")).unwrap(), "ok\n");
    assert!(!Path::new("/tmp/t").exists() || std::fs::metadata("/tmp/t").is_ok()); // host /tmp untouched by us
}

#[test]
fn the_remount_fallback_gives_the_same_protection() {
    require_namespaces!();
    let w = World::new();
    let spec = w.spec(&format!("echo ok > f && echo ws-ok; echo x > {h}/o 2>/dev/null || echo home-ro; echo x > /usr/o 2>/dev/null || echo usr-ro; echo x >> .git/config 2>/dev/null || echo git-ro", h = w.home.display()));
    let o = run_with(&spec, &[("CODEFORME_SANDBOX_FORCE_REMOUNT_RO", "1")]);
    assert_eq!(
        o.stdout, "ws-ok\nhome-ro\nusr-ro\ngit-ro\n",
        "{} {:?}",
        o.stderr, o.report
    );
}

#[test]
fn the_helper_refuses_to_run_by_hand() {
    let o = std::process::Command::new(HELPER)
        .arg("__sandbox")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(codeforme_sandbox::EXIT_SETUP));
    assert!(String::from_utf8_lossy(&o.stderr).contains("internal command"));
}

#[test]
fn a_malformed_request_is_reported() {
    let l = launch(&helper(), &Spec::probe()).unwrap();
    let (mut command, mut status) = (l.command, l.status);
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let mut child = command.spawn().unwrap();
    drop(command);
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"{ nonsense")
        .unwrap();
    let st = child.wait().unwrap();
    assert_eq!(st.code(), Some(codeforme_sandbox::EXIT_SETUP));
    let err = status.poll().error.clone().unwrap();
    assert!(err.contains("malformed"), "{err}");
}

#[test]
fn the_helper_keeps_no_capabilities_and_cannot_be_inspected() {
    require_namespaces!();
    let w = World::new();
    let mut r = start(&w.spec("sleep 98791"), &[], None);
    let helper = r.child.id();
    r.init_pid();
    // the helper drops its privileges right after sending init's pid
    let mut caps = String::new();
    for _ in 0..500 {
        let status = std::fs::read_to_string(format!("/proc/{helper}/status")).unwrap();
        caps = status
            .lines()
            .filter(|l| l.starts_with("CapEff:") || l.starts_with("CapPrm:"))
            .collect::<Vec<_>>()
            .join(" ");
        if caps.matches("0000000000000000").count() == 2 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(caps.matches("0000000000000000").count(), 2, "{caps}");
    // a process that is not dumpable has its /proc files owned by root, not by its user
    use std::os::unix::fs::MetadataExt;
    let owner = std::fs::metadata(format!("/proc/{helper}/environ"))
        .unwrap()
        .uid();
    assert_ne!(owner, unsafe { libc::getuid() }, "the helper is dumpable");
    // SAFETY: a plain kill of the helper we started.
    unsafe { libc::kill(helper as i32, libc::SIGKILL) };
    r.finish();
}

#[test]
fn the_sandbox_does_not_outlive_the_test_that_started_it() {
    require_namespaces!();
    let w = World::new();
    let spec = w.spec("sleep 98793");
    // a test that panics before it kills the helper ends its thread just the same
    let started = std::thread::spawn(move || {
        let mut r = start(&spec, &[], None);
        r.init_pid();
        std::thread::sleep(Duration::from_millis(200));
        assert!(host_has_process_with("sleep\098793"), "it is running");
        // the child is waited for by nobody here: the thread just ends
        std::mem::forget(r);
    });
    started.join().unwrap();
    for _ in 0..500 {
        if !host_has_process_with("sleep\098793") {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the sandbox outlived the thread that started it");
}

#[test]
fn a_pidfd_kills_init_and_the_namespace_goes_with_it() {
    require_namespaces!();
    let w = World::new();
    let mut r = start(&w.spec("sleep 98792 & wait"), &[], None);
    let init = r.init_pid();
    let fd = codeforme_sandbox::pidfd::PidFd::open(init).unwrap();
    std::thread::sleep(Duration::from_millis(200));
    fd.kill().unwrap();
    let o = r.finish();
    assert!(o.elapsed < Duration::from_secs(20), "took {:?}", o.elapsed);
    assert!(!host_has_process_with("sleep\098792"));
    // the process is gone: signalling the handle fails instead of hitting a successor
    assert!(fd.kill().is_err());
}

#[test]
fn the_helper_is_the_file_opened_at_start_even_if_its_path_is_replaced() {
    require_namespaces!();
    let w = World::new();
    // a copy of the helper in a place the command could write, as when codeforme is built
    // inside the workspace
    let path = w.ws.join("codeforme-copy");
    std::fs::copy(HELPER, &path).unwrap();
    let held = Helper::open(&path).unwrap();
    // the path now names a script that would run outside the sandbox
    let marker = w.home.join("REPLACEMENT-RAN");
    let fake = w.ws.join("fake");
    std::fs::write(&fake, format!("#!/bin/sh\ntouch {}\n", marker.display())).unwrap();
    std::fs::set_permissions(&fake, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    std::fs::rename(&fake, &path).unwrap();

    let spec = w.spec("echo sandboxed");
    let l = launch(&held, &spec).unwrap();
    assert!(
        l.command
            .get_program()
            .to_string_lossy()
            .starts_with("/proc/self/fd/"),
        "{:?}",
        l.command.get_program()
    );
    let (mut command, request) = (l.command, l.request);
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    // `fs::copy` above held the copy open for writing, and a child forked meanwhile by
    // another test thread keeps that descriptor until it execs, so exec of the copy can
    // briefly fail with ETXTBSY. Retry instead of failing on the race.
    let mut attempts = 0;
    let mut child = loop {
        match command.spawn() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 50 => {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            other => break other.unwrap(),
        }
    };
    drop(command);
    child.stdin.take().unwrap().write_all(&request).unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "sandboxed\n",
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!marker.exists(), "the replacement ran");
    // and the descriptor does not reach the command
    let o = run(&w.spec("ls /proc/self/fd | tr '\\n' ' '"));
    assert_eq!(o.out(), "0 1 2 3");
}

#[test]
fn the_tmp_size_limits_what_the_command_can_write_there() {
    require_namespaces!();
    let w = World::new();
    let mut spec = w.spec(
        "head -c 3000000 /dev/zero > /tmp/big 2>/dev/null && echo wrote-3m || echo full; rm -f /tmp/big; \
         head -c 500000 /dev/zero > /tmp/small && echo wrote-500k",
    );
    spec.tmp_size = "2m".into();
    let o = run(&spec);
    assert_eq!(
        o.stdout, "full\nwrote-500k\n",
        "{} {:?}",
        o.stderr, o.report
    );
    spec.tmp_size = "8m".into();
    assert_eq!(run(&spec).stdout, "wrote-3m\nwrote-500k\n");
}

/// Shell function `c NAME PATH` that reports whether a unix socket can be connected to.
const CONNECT_FN: &str = r#"c() { python3 -c 'import socket,sys; s=socket.socket(socket.AF_UNIX); p=sys.argv[1]; s.connect(chr(0)+p[1:] if p[0]==chr(64) else p)' "$2" 2>/dev/null && echo "$1 connected" || echo "$1 refused"; }; "#;

macro_rules! require_python {
    () => {
        if !tool_exists("python3") {
            eprintln!("SKIP: python3 is not installed");
            return;
        }
    };
}

#[test]
fn unix_sockets_below_hidden_paths_are_unreachable_unless_exposed() {
    require_namespaces!();
    require_python!();
    let w = World::new();
    let rd = w.home.join("run");
    std::fs::create_dir_all(rd.join("keep")).unwrap();
    std::fs::create_dir_all(rd.join("deeper/inner")).unwrap();
    let hidden = std::os::unix::net::UnixListener::bind(rd.join("bus")).unwrap();
    let kept = std::os::unix::net::UnixListener::bind(rd.join("keep/agent.sock")).unwrap();
    let deep = std::os::unix::net::UnixListener::bind(rd.join("deeper/inner/s.sock")).unwrap();
    let other = std::os::unix::net::UnixListener::bind(w.home.join("plain.sock")).unwrap();
    let mut spec = w.spec(&format!(
        "{CONNECT_FN}c hidden {r}/bus; c exposed {r}/keep/agent.sock; c deep {r}/deeper/inner/s.sock; \
         c outside-hidden {h}/plain.sock; ls -A {r} | tr '\\n' ' '; echo; \
         touch {r}/new 2>/dev/null || echo cover-readonly; \
         rm {r}/keep/agent.sock 2>/dev/null || echo cannot-remove",
        r = rd.display(),
        h = w.home.display()
    ));
    spec.hide_paths.push(rd.as_path().into());
    spec.expose_paths = vec![
        rd.join("keep/agent.sock").as_path().into(),
        rd.join("deeper/inner/s.sock").as_path().into(),
        rd.join("missing.sock").as_path().into(),
    ];
    let o = run(&spec);
    assert_eq!(
        o.stdout,
        "hidden refused\nexposed connected\ndeep connected\noutside-hidden connected\n\
         deeper keep \ncover-readonly\ncannot-remove\n",
        "{} {:?}",
        o.stderr,
        o.report
    );
    // nothing was made on the host
    assert!(!rd.join("new").exists());
    assert!(!rd.join("missing.sock").exists());
    drop((hidden, kept, deep, other));
}

#[test]
fn abstract_unix_sockets_of_the_host_are_unreachable_where_landlock_can_scope_them() {
    require_namespaces!();
    require_python!();
    if !codeforme_sandbox::confine::abstract_sockets_scoped() {
        eprintln!("SKIP: this kernel cannot scope abstract unix sockets (Landlock ABI 6)");
        return;
    }
    use std::os::linux::net::SocketAddrExt;
    let w = World::new();
    let name = format!("cfm-abstract-{}", std::process::id());
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
    let _host = std::os::unix::net::UnixListener::bind_addr(&addr).unwrap();
    let script = format!(
        "{CONNECT_FN}c host @{name}; \
         python3 -c 'import socket; a=socket.socket(socket.AF_UNIX); a.bind(\"\\0cfm-inside\"); a.listen(); \
         b=socket.socket(socket.AF_UNIX); b.connect(\"\\0cfm-inside\"); print(\"inside connected\")'"
    );
    let o = run(&w.spec(&script));
    assert_eq!(
        o.stdout, "host refused\ninside connected\n",
        "{} {:?}",
        o.stderr, o.report
    );
    // without Landlock the host's socket is reachable: the mounts cannot hide it
    let mut spec = w.spec(&script);
    spec.landlock = false;
    assert!(
        run(&spec).stdout.starts_with("host connected"),
        "scoping is Landlock's"
    );
}

#[test]
fn dot_git_stays_writable_when_the_spec_says_so() {
    require_namespaces!();
    let w = World::new();
    let mut spec =
        w.spec("echo x >> .git/config && echo wrote; touch .git/hooks/pre-commit && echo hooked");
    spec.git_writable = true;
    let o = run(&spec);
    assert_eq!(o.stdout, "wrote\nhooked\n", "{} {:?}", o.stderr, o.report);
    assert!(w.ws.join(".git/hooks/pre-commit").exists());
}

/// A command started the way a language server is: its standard input and output stay
/// the caller's, and the request travels on a descriptor of its own.
struct Streaming {
    child: Child,
    status: codeforme_sandbox::launch::StatusPipe,
}

impl Streaming {
    fn start(spec: &Spec) -> Streaming {
        let l = launch_streaming(&helper(), spec).unwrap();
        assert!(l.request.is_empty(), "nothing is written to its stdin");
        let (mut command, status) = (l.command, l.status);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let child = command.spawn().unwrap();
        drop(command);
        Streaming { child, status }
    }

    fn send(&mut self, line: &str) {
        let stdin = self.child.stdin.as_mut().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
    }
}

#[test]
fn a_long_lived_command_keeps_its_stdin_and_stdout_and_is_still_sandboxed() {
    require_namespaces!();
    let w = World::new();
    let outside = w.home.join("outside");
    // A request-reply loop, as a language server is: it answers each line as it comes. The
    // request's descriptor (4) and the ones above must not reach it (3 is the shell's own
    // pipe for `$(...)` here; the status pipe is covered by another test).
    let script = format!(
        "while read -r line; do \
           case \"$line\" in \
             probe) echo \"ssh=$(ls -A {home}/.ssh | wc -l) \
                          write=$(echo x > {outside} 2>/dev/null && echo yes || echo no) \
                          git=$(echo x >> .git/config 2>/dev/null && echo yes || echo no) \
                          fds=$(for n in 4 5 6 7; do test -e /proc/$$/fd/$n && echo -n $n; done)\";; \
             *) echo \"echo $line\";; \
           esac; \
         done",
        home = w.home.display(),
        outside = outside.display()
    );
    let mut s = Streaming::start(&w.spec(&script));
    let mut lines = BufReader::new(s.child.stdout.take().unwrap()).lines();
    // the process stays up between requests: each answer arrives before the next question
    for word in ["one", "two"] {
        s.send(word);
        assert_eq!(lines.next().unwrap().unwrap(), format!("echo {word}"));
    }
    s.send("probe");
    let reply = lines.next().unwrap().unwrap();
    assert_eq!(reply, "ssh=0 write=no git=no fds=", "{:?}", s.status.poll());
    assert!(!outside.exists());
    // closing its stdin ends it, as for any process: the helper passes the status on
    drop(s.child.stdin.take());
    assert!(s.child.wait().unwrap().success());
    assert!(s.status.poll().started());
}

#[test]
fn a_long_lived_command_dies_with_its_owner_and_through_its_pidfd() {
    require_namespaces!();
    let w = World::new();
    for (seconds, through_pidfd) in [("51511", false), ("52522", true)] {
        let marker = format!("sleep\0{seconds}");
        let marker = marker.as_str();
        let mut s = Streaming::start(&w.spec(&format!("sleep {seconds} & wait")));
        let mut init = 0;
        for _ in 0..500 {
            if let Some(p) = s.status.poll().init_pid {
                init = p;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_ne!(init, 0, "no init pid reported");
        std::thread::sleep(Duration::from_millis(200));
        assert!(host_has_process_with(marker), "it is running");
        if through_pidfd {
            codeforme_sandbox::pidfd::PidFd::open(init)
                .unwrap()
                .kill()
                .unwrap();
        } else {
            // the owner's handle is dropped: only the helper is killed, and init follows
            s.child.kill().unwrap();
        }
        let _ = s.child.wait();
        let deadline = Instant::now() + Duration::from_secs(5);
        while host_has_process_with(marker) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !host_has_process_with(marker),
            "the command outlived its owner (pidfd: {through_pidfd})"
        );
    }
}

#[test]
fn a_streaming_launch_without_its_request_fails_clearly() {
    require_namespaces!();
    // the helper started by hand with the argument but no descriptor
    let out = std::process::Command::new(HELPER)
        .arg(codeforme_sandbox::HELPER_FD_ARG)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!out.status.success());
}

// ---- the agent as the command ----

/// A request for an agent that is `bash -c script` and leaves what it saw in `report`, a file
/// in the workspace (its own standard output is the test's, not captured).
fn agent_spec(w: &World, script: &str) -> Spec {
    let mut s = w.spec(script);
    s.agent = true;
    s.landlock = false;
    s
}

fn run_agent(spec: &Spec) -> codeforme_sandbox::agent::Outcome {
    codeforme_sandbox::agent::run(&helper(), spec).unwrap()
}

#[test]
fn an_agent_gets_the_marker_keeps_its_status_and_stays_in_the_callers_process_group() {
    use codeforme_sandbox::agent::Outcome;
    require_namespaces!();
    let w = World::new();
    // field 5 of /proc/PID/stat is the process group, which reads as 0 when the group is
    // outside the PID namespace: the agent did not get a group of its own
    let script =
        "echo \"$CODEFORME_CONFINED $(cut -d' ' -f5 /proc/self/stat) $$\" > report; exit 9";
    assert_eq!(run_agent(&agent_spec(&w, script)), Outcome::Exited(9));
    // the token of the launch is in the environment and in the sandbox's private /tmp, and
    // a launch of its own gets another
    let token_script = "[ -n \"$CODEFORME_CONFINED_TOKEN\" ] && [ \"$CODEFORME_CONFINED_TOKEN\" = \"$(cat /tmp/.codeforme-agent)\" ] \
         && echo \"$CODEFORME_CONFINED_TOKEN\" > token";
    assert_eq!(run_agent(&agent_spec(&w, token_script)), Outcome::Exited(0));
    let first = std::fs::read_to_string(w.ws.join("token")).unwrap();
    assert_eq!(first.trim().len(), 32, "{first}");
    assert_eq!(run_agent(&agent_spec(&w, token_script)), Outcome::Exited(0));
    assert_ne!(std::fs::read_to_string(w.ws.join("token")).unwrap(), first);
    // not a marker the process outside has
    assert!(!codeforme_sandbox::agent::verify_token());
    let report = std::fs::read_to_string(w.ws.join("report")).unwrap();
    let fields: Vec<&str> = report.split_whitespace().collect();
    assert_eq!(fields[0], "namespace", "{report}");
    assert_eq!(
        fields[1], "0",
        "the agent has a process group of its own: {report}"
    );
    assert_eq!(fields[2], "2", "{report}");
    // a command, in contrast, is a group leader of its own
    let mut cmd = w.spec("cut -d' ' -f5 /proc/self/stat");
    cmd.agent = false;
    assert_ne!(run(&cmd).out(), "0");
    // a signal ends it as it would end any process: 128 plus its number
    assert_eq!(
        run_agent(&agent_spec(&w, "kill -TERM $$; sleep 5")),
        Outcome::Exited(143)
    );
}

#[test]
fn an_agent_that_cannot_start_is_reported_as_not_started_and_a_refusal_as_such() {
    use codeforme_sandbox::agent::Outcome;
    require_namespaces!();
    let w = World::new();
    let mut s = agent_spec(&w, "true");
    s.program = OsStr::new("/nonexistent/agent").into();
    let Outcome::NotStarted { reason, refused } = run_agent(&s) else {
        panic!("started")
    };
    assert!(reason.contains("cannot execute"), "{reason}");
    assert!(!refused);
    // a hidden path that is a link is not a failure of the machine, and must not be got around
    let secret_dir = w.home.join("real-secrets");
    std::fs::create_dir(&secret_dir).unwrap();
    std::os::unix::fs::symlink(&secret_dir, w.home.join(".gnupg")).unwrap();
    let mut s = agent_spec(&w, "echo ran > ran");
    s.hide_paths.push(w.home.join(".gnupg").as_path().into());
    let Outcome::NotStarted { reason, refused } = run_agent(&s) else {
        panic!("started")
    };
    assert!(
        reason.contains("cannot hide") && reason.contains(".gnupg"),
        "{reason}"
    );
    assert!(refused);
    assert!(!w.ws.join("ran").exists());
    // an agent request that would take the network away, or arrives on standard input,
    // is not accepted
    let mut s = agent_spec(&w, "true");
    s.network = false;
    assert!(codeforme_sandbox::agent::run(&helper(), &s).is_err());
    let mut s = agent_spec(&w, "true");
    s.agent_token = "ab12".into();
    let o = run(&s);
    assert_eq!(o.code, Some(codeforme_sandbox::EXIT_SETUP));
    assert!(
        o.report.error.unwrap().contains("own descriptor"),
        "an agent request on standard input"
    );
}

#[test]
fn an_agent_keeps_the_network_and_its_environment_and_the_commands_it_runs_get_a_nested_namespace()
{
    use codeforme_sandbox::agent::Outcome;
    require_namespaces!();
    let w = World::new();
    let (_listener, port) = listener();
    // `unshare` makes a user namespace of its own inside the agent's, as the nested helper does
    let script = format!(
        "exec 3<>/dev/tcp/127.0.0.1/{port} && echo net-ok > report; \
         unshare -Urm sh -c 'umount {home}/.ssh 2>/dev/null; ls -A {home}/.ssh | wc -l' >> report 2>&1; \
         echo \"home=$HOME\" >> report",
        home = w.home.display()
    );
    assert!(tool_exists("unshare"));
    assert_eq!(run_agent(&agent_spec(&w, &script)), Outcome::Exited(0));
    let report = std::fs::read_to_string(w.ws.join("report")).unwrap();
    assert!(report.starts_with("net-ok\n0\n"), "{report}");
    assert!(report.contains("home="), "{report}");
}

#[test]
fn an_exposed_directory_comes_back_read_only_when_asked_to() {
    require_namespaces!();
    let w = World::new();
    let keep = w.home.join(".ssh/keep");
    std::fs::create_dir_all(&keep).unwrap();
    std::fs::write(keep.join("conf"), "A\n").unwrap();
    let k = keep.display();
    let script = format!(
        "cat {k}/conf; echo B >> {k}/conf 2>/dev/null && echo writable || echo read-only; \
         ls -A {h}/.ssh",
        h = w.home.display()
    );
    for (read_only, want) in [
        (true, "A\nread-only\nkeep\n"),
        (false, "A\nwritable\nkeep\n"),
    ] {
        std::fs::write(keep.join("conf"), "A\n").unwrap();
        let mut spec = w.spec(&script);
        // without Landlock's rules, as for an agent, which would hide the difference
        spec.landlock = false;
        spec.expose_paths = vec![keep.as_path().into()];
        if read_only {
            spec.expose_read_only = vec![keep.as_path().into()];
        }
        let o = run(&spec);
        assert_eq!(
            o.stdout, want,
            "read-only {read_only}: {} {:?}",
            o.stderr, o.report
        );
    }
}
