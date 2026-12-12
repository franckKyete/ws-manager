//! Apply a [`Policy`] to a child process, natively: `no_new_privs`, user/mount/PID/net
//! namespaces, a minimal pivoted root, rlimits, Landlock (ABI v4) and seccomp.
//! Fail closed: if any step fails the plugin is never exec'd.
//!
//! The plugin sees a tmpfs root holding only bind mounts of the paths in its policy, so
//! host unix sockets (session D-Bus, ssh-agent, docker.sock), which Landlock ABI v4 does
//! not mediate, simply do not exist. Notes for callers:
//! - The environment is cleared; add what the plugin needs *after* [`confine`].
//! - The plugin is PID 1 of its namespace: it ignores SIGTERM unless it installs a
//!   handler and must reap its own children. The spawned process is a thin waiter that
//!   forwards signals to it; killing the waiter kills the plugin.
//! - The waiter dies with the thread that spawned it (`PR_SET_PDEATHSIG`), so spawn from
//!   a thread that lives as long as the host.
//! - DNS (UDP) is blocked; with a `net:port` grant only TCP to that port works.
//! - The `pre_exec` hook allocates after `fork`; this relies on glibc's atfork handling.

use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicI32, Ordering};

use landlock::{
    Access, AccessFs, AccessNet, CompatLevel, Compatible, NetPort, PathBeneath, Ruleset,
    RulesetAttr, RulesetCreated, RulesetCreatedAttr, ABI,
};
use seccompiler::{
    sock_filter, BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition,
    SeccompFilter, SeccompRule,
};
use thiserror::Error;

use crate::policy::Policy;

pub const MIN_LANDLOCK_ABI: u32 = 4;
const CLOSE_RANGE_CLOEXEC: u32 = 4;
const X32_SYSCALL_BIT: u32 = 0x4000_0000;

/// PID 1 of the plugin, for the waiter's signal handler.
static PLUGIN_PID: AtomicI32 = AtomicI32::new(0);

extern "C" fn forward_signal(sig: libc::c_int, info: *mut libc::siginfo_t, _: *mut libc::c_void) {
    let pid = PLUGIN_PID.load(Ordering::SeqCst);
    // A terminal signal reached the plugin along with us: do not deliver it twice.
    // SAFETY: the kernel passes a valid siginfo to an `SA_SIGINFO` handler.
    if pid > 0 && unsafe { (*info).si_code } != libc::SI_KERNEL {
        unsafe { libc::kill(pid, sig) };
    }
}

#[derive(Debug, Error)]
pub enum SandboxError {
    #[error("cannot enforce the sandbox, refusing to start plugins: {}", .0.join("; "))]
    Unsupported(Vec<String>),
    #[error("sandbox setup failed: {0}")]
    Setup(String),
}

fn setup(e: impl std::fmt::Display) -> SandboxError {
    SandboxError::Setup(e.to_string())
}

fn os(r: i64) -> io::Result<()> {
    if r < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn cstr(p: &Path) -> io::Result<CString> {
    use std::os::unix::ffi::OsStrExt;
    CString::new(p.as_os_str().as_bytes()).map_err(io::Error::other)
}

fn mount(
    src: &str,
    target: &Path,
    fstype: &str,
    flags: libc::c_ulong,
    data: &str,
) -> io::Result<()> {
    let (src, fstype, data) = (
        CString::new(src)?,
        CString::new(fstype)?,
        CString::new(data)?,
    );
    let target = cstr(target)?;
    os(unsafe {
        libc::mount(
            src.as_ptr(),
            target.as_ptr(),
            fstype.as_ptr(),
            flags,
            data.as_ptr().cast(),
        ) as i64
    })
}

fn close_range(from: u32, to: u32, flags: u32) {
    if from <= to {
        unsafe { libc::syscall(libc::SYS_close_range, from, to, flags) };
    }
}

fn landlock_abi() -> i64 {
    // landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION)
    unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, 0, 0, 1u32) as i64 }
}

fn write_maps(uid: u32, gid: u32) -> io::Result<()> {
    std::fs::write("/proc/self/setgroups", "deny")?;
    std::fs::write("/proc/self/uid_map", format!("{uid} {uid} 1"))?;
    std::fs::write("/proc/self/gid_map", format!("{gid} {gid} 1"))
}

/// Run the same namespace and mount steps a real launch does, in a throwaway child, so
/// `ws doctor` catches setups where `unshare` works but mounting later would not
/// (for example AppArmor-restricted user namespaces).
fn namespaces_work() -> bool {
    unsafe {
        match libc::fork() {
            0 => {
                let (uid, gid) = (libc::getuid(), libc::getgid());
                let flags = libc::CLONE_NEWUSER
                    | libc::CLONE_NEWNS
                    | libc::CLONE_NEWPID
                    | libc::CLONE_NEWNET;
                let ok = libc::unshare(flags) == 0
                    && write_maps(uid, gid).is_ok()
                    && mount(
                        "none",
                        Path::new("/"),
                        "",
                        libc::MS_REC | libc::MS_PRIVATE,
                        "",
                    )
                    .is_ok()
                    && mount("tmpfs", Path::new("/sys"), "tmpfs", 0, "").is_ok();
                libc::_exit(if ok { 0 } else { 1 })
            }
            -1 => false,
            pid => {
                let mut status = 0;
                libc::waitpid(pid, &mut status, 0) == pid
                    && libc::WIFEXITED(status)
                    && libc::WEXITSTATUS(status) == 0
            }
        }
    }
}

/// Name every missing feature; `ws doctor` shows this list.
pub fn check_support_min(min_abi: u32) -> Result<(), SandboxError> {
    let mut missing = vec![];
    let abi = landlock_abi();
    if abi < i64::from(min_abi) {
        let found = if abi < 0 {
            "unavailable".to_string()
        } else {
            format!("v{abi}")
        };
        missing.push(format!(
            "Landlock ABI v{min_abi} required (kernel has {found})"
        ));
    }
    if !namespaces_work() {
        missing.push("unprivileged user/mount/PID/net namespaces are not usable".to_string());
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(SandboxError::Unsupported(missing))
    }
}

pub fn check_support() -> Result<(), SandboxError> {
    check_support_min(MIN_LANDLOCK_ABI)
}

fn landlock_ruleset(policy: &Policy) -> Result<RulesetCreated, SandboxError> {
    let abi = ABI::V4;
    let read = AccessFs::ReadFile | AccessFs::ReadDir;
    let write = AccessFs::from_write(abi) | read;
    let mut rs = Ruleset::default()
        .set_compatibility(CompatLevel::HardRequirement)
        .handle_access(AccessFs::from_all(abi))
        .map_err(setup)?
        .handle_access(AccessNet::from_all(abi))
        .map_err(setup)?
        .create()
        .map_err(setup)?;
    let sets = [
        (&policy.read_only, read),
        (&policy.read_exec, read | AccessFs::Execute),
        (&policy.read_write, write),
    ];
    for (paths, access) in sets {
        for path in paths {
            // Paths that do not exist on this machine (e.g. /lib64) simply grant nothing.
            let fd = match pin(policy, path) {
                Ok(fd) => Some(fd),
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => return Err(setup(format!("{}: {e}", path.display()))),
            };
            if let Some(fd) = fd {
                // Directory-only rights are invalid on a file rule under HardRequirement.
                let access = if fd.metadata().map_err(setup)?.is_dir() {
                    access
                } else {
                    access
                        & (AccessFs::Execute
                            | AccessFs::ReadFile
                            | AccessFs::WriteFile
                            | AccessFs::Truncate)
                };
                rs = rs.add_rule(PathBeneath::new(fd, access)).map_err(setup)?;
            }
        }
    }
    for port in &policy.net_ports {
        rs = rs
            .add_rule(NetPort::new(*port, AccessNet::ConnectTcp))
            .map_err(setup)?;
    }
    Ok(rs)
}

fn seccomp_programs() -> Result<Vec<BpfProgram>, SandboxError> {
    type Rules = BTreeMap<i64, Vec<SeccompRule>>;
    let arch: seccompiler::TargetArch = std::env::consts::ARCH.try_into().map_err(setup)?;
    let cond = |arg: u8, op: SeccompCmpOp, v: u64| {
        SeccompCondition::new(arg, SeccompCmpArgLen::Dword, op, v).map_err(setup)
    };
    let rule = |conds: Vec<SeccompCondition>| SeccompRule::new(conds).map_err(setup);
    let mut deny: Rules = [
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_chroot,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_delete_module,
        libc::SYS_kexec_load,
        libc::SYS_bpf,
        libc::SYS_perf_event_open,
        libc::SYS_reboot,
        libc::SYS_setns,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_keyctl,
        libc::SYS_userfaultfd,
        libc::SYS_open_tree,
        libc::SYS_move_mount,
        libc::SYS_fsopen,
        libc::SYS_fsmount,
        libc::SYS_fspick,
        libc::SYS_mount_setattr,
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        libc::SYS_kcmp,
        libc::SYS_personality,
        libc::SYS_open_by_handle_at,
        libc::SYS_name_to_handle_at,
        libc::SYS_pidfd_getfd,
        libc::SYS_syslog,
        libc::SYS_swapon,
        libc::SYS_swapoff,
        libc::SYS_acct,
        libc::SYS_quotactl,
    ]
    .into_iter()
    .map(|nr| (nr, vec![]))
    .collect();

    // Sockets: only AF_UNIX/INET/INET6; INET/INET6 stream-only; no RAW/PACKET/SCTP/MPTCP.
    let (unix, inet, inet6) = (1, 2, 10);
    deny.insert(
        libc::SYS_socket,
        vec![
            rule(vec![
                cond(0, SeccompCmpOp::Ne, unix)?,
                cond(0, SeccompCmpOp::Ne, inet)?,
                cond(0, SeccompCmpOp::Ne, inet6)?,
            ])?,
            rule(vec![cond(1, SeccompCmpOp::MaskedEq(0xf), 3)?])?, // SOCK_RAW
            rule(vec![cond(1, SeccompCmpOp::MaskedEq(0xf), 10)?])?, // SOCK_PACKET
            rule(vec![
                cond(0, SeccompCmpOp::Eq, inet)?,
                cond(1, SeccompCmpOp::MaskedEq(0xf), 2)?,
            ])?, // UDP
            rule(vec![
                cond(0, SeccompCmpOp::Eq, inet6)?,
                cond(1, SeccompCmpOp::MaskedEq(0xf), 2)?,
            ])?,
            rule(vec![cond(2, SeccompCmpOp::Eq, 132)?])?, // IPPROTO_SCTP
            rule(vec![cond(2, SeccompCmpOp::Eq, 262)?])?, // IPPROTO_MPTCP
        ],
    );
    // No terminal input injection.
    deny.insert(
        libc::SYS_ioctl,
        vec![
            rule(vec![cond(1, SeccompCmpOp::Eq, 0x5412)?])?,
            rule(vec![cond(1, SeccompCmpOp::Eq, 0x541c)?])?,
        ],
    );
    // The parent-death signal is what ties the plugin's life to the host: keep it armed.
    deny.insert(
        libc::SYS_prctl,
        vec![rule(vec![cond(
            0,
            SeccompCmpOp::Eq,
            libc::PR_SET_PDEATHSIG as u64,
        )?])?],
    );
    // No nested namespaces via unshare/clone.
    let ns_flags = [
        0x20000u64,
        0x0200_0000,
        0x0400_0000,
        0x0800_0000,
        0x1000_0000,
        0x2000_0000,
        0x4000_0000,
        0x80,
    ];
    for nr in [libc::SYS_unshare, libc::SYS_clone] {
        let rules: Result<Vec<_>, _> = ns_flags
            .iter()
            .map(|f| cond(0, SeccompCmpOp::MaskedEq(*f), *f).and_then(|c| rule(vec![c])))
            .collect();
        deny.insert(nr, rules?);
    }
    let first = SeccompFilter::new(
        deny,
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EPERM as u32),
        arch,
    )
    .and_then(BpfProgram::try_from)
    .map_err(setup)?;
    // clone3 passes its flags in memory, which seccomp cannot inspect: report ENOSYS so
    // libc falls back to clone(2), whose flags are filtered above.
    let clone3: Rules = [(libc::SYS_clone3, vec![])].into_iter().collect();
    let second = SeccompFilter::new(
        clone3,
        SeccompAction::Allow,
        SeccompAction::Errno(libc::ENOSYS as u32),
        arch,
    )
    .and_then(BpfProgram::try_from)
    .map_err(setup)?;
    let mut programs = vec![first, second];
    if cfg!(target_arch = "x86_64") {
        programs.push(deny_x32());
    }
    Ok(programs)
}

/// x32 syscalls share x86_64's audit arch but have their own numbers, so they would slip
/// past every number-based rule above. Refuse them all.
fn deny_x32() -> BpfProgram {
    let ins = |code: u32, jt: u8, jf: u8, k: u32| sock_filter {
        code: code as u16,
        jt,
        jf,
        k,
    };
    vec![
        // seccomp_data.nr is at offset 0.
        ins(libc::BPF_LD | libc::BPF_W | libc::BPF_ABS, 0, 0, 0),
        ins(
            libc::BPF_JMP | libc::BPF_JGE | libc::BPF_K,
            0,
            1,
            X32_SYSCALL_BIT,
        ),
        ins(
            libc::BPF_RET | libc::BPF_K,
            0,
            0,
            libc::SECCOMP_RET_ERRNO | libc::EPERM as u32,
        ),
        ins(libc::BPF_RET | libc::BPF_K, 0, 0, libc::SECCOMP_RET_ALLOW),
    ]
}

/// Open `path` for binding or for a Landlock rule. A plugin can plant symlinks below
/// anything it may write, and a policy outlives the moment it was checked: below a writable
/// grant, no component may be a symlink.
fn pin(policy: &Policy, path: &Path) -> io::Result<File> {
    let flags = libc::O_PATH | libc::O_CLOEXEC;
    let open = |p: &Path| {
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(flags)
            .open(p)
    };
    let writable = policy
        .read_write
        .iter()
        .filter(|w| *w != Path::new("/tmp") && *w != path && path.starts_with(w))
        .min_by_key(|w| w.components().count());
    let Some(base) = writable else {
        return open(path);
    };
    let rest = path.strip_prefix(base).map_err(io::Error::other)?;
    let rest = CString::new(rest.as_os_str().as_bytes())?;
    let base = open(base)?;
    // SAFETY: `open_how` is plain data for which zero is a valid value.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = flags as u64;
    how.resolve = libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_BENEATH;
    // SAFETY: a valid directory fd, a NUL-terminated path and a correctly sized struct.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            base.as_raw_fd(),
            rest.as_ptr(),
            &how,
            std::mem::size_of::<libc::open_how>(),
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the kernel just returned this descriptor to us.
    Ok(unsafe { File::from_raw_fd(fd as i32) })
}

/// Bind `src` into the new root at the same path (directories recursively).
fn bind_into(policy: &Policy, root: &Path, src: &Path) -> io::Result<()> {
    let pinned = match pin(policy, src) {
        Ok(file) => file,
        // Missing on this machine: grants nothing.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let meta = pinned.metadata()?;
    let dst = root.join(src.strip_prefix("/").unwrap_or(src));
    if dst.exists() {
        // Already there through a parent's bind. Opening it to "create" it would fail on
        // a file the user may not write, such as `/usr/bin/git`.
    } else if meta.is_dir() {
        std::fs::create_dir_all(&dst)?;
    } else {
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&dst)?;
    }
    // By descriptor, so that nothing can be swapped in between the check and the mount.
    mount(
        &format!("/proc/self/fd/{}", pinned.as_raw_fd()),
        &dst,
        "",
        libc::MS_BIND | libc::MS_REC,
        "",
    )
}

/// Replace the root with a tmpfs holding only the policy's paths, a fresh /proc and a
/// private /tmp. `/proc` and `/tmp` in the policy are provided fresh, never bound.
fn pivot_into_minimal_root(policy: &Policy, staging: &Path) -> io::Result<()> {
    let cwd = std::env::current_dir().ok();
    mount("tmpfs", staging, "tmpfs", 0, "mode=0755")?;
    let root = staging.join("root");
    std::fs::create_dir_all(&root)?;
    mount(
        &root.display().to_string(),
        &root,
        "",
        libc::MS_BIND | libc::MS_REC,
        "",
    )?;
    let mut paths: Vec<&PathBuf> = [&policy.read_only, &policy.read_exec, &policy.read_write]
        .into_iter()
        .flatten()
        .filter(|p| *p != Path::new("/proc") && *p != Path::new("/tmp"))
        .collect();
    paths.sort_by_key(|p| p.components().count()); // parents before children
    for path in paths {
        bind_into(policy, &root, path)?;
    }
    for (dir, fstype, flags, data) in [
        (
            "proc",
            "proc",
            libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
            "",
        ),
        (
            "tmp",
            "tmpfs",
            libc::MS_NOSUID | libc::MS_NODEV,
            "mode=1777,size=64m",
        ),
    ] {
        std::fs::create_dir_all(root.join(dir))?;
        mount(fstype, &root.join(dir), fstype, flags, data)?;
    }
    std::env::set_current_dir(&root)?;
    os(unsafe { libc::syscall(libc::SYS_pivot_root, c".".as_ptr(), c".".as_ptr()) })?;
    os(i64::from(unsafe {
        libc::umount2(c".".as_ptr(), libc::MNT_DETACH)
    }))?;
    // Keep the caller's cwd when it is inside a granted path; otherwise start at /.
    if cwd.is_none_or(|c| std::env::set_current_dir(c).is_err()) {
        std::env::set_current_dir("/")?;
    }
    Ok(())
}

fn rlimit(resource: libc::__rlimit_resource_t, value: u64) -> io::Result<()> {
    let lim = libc::rlimit {
        rlim_cur: value,
        rlim_max: value,
    };
    os(i64::from(unsafe { libc::setrlimit(resource, &lim) }))
}

struct Prepared {
    /// The spawning process: the waiter must not outlive it.
    host_pid: u32,
    policy: Policy,
    staging: PathBuf,
    seccomp: Vec<BpfProgram>,
}

/// Runs in the child between fork and exec.
fn enter(p: &Prepared) -> io::Result<()> {
    let policy = &p.policy;
    os(i64::from(unsafe {
        libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0)
    }))?;
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let mut flags = libc::CLONE_NEWUSER | libc::CLONE_NEWNS | libc::CLONE_NEWPID;
    if policy.net_ports.is_empty() {
        flags |= libc::CLONE_NEWNET;
    }
    os(i64::from(unsafe { libc::unshare(flags) }))?;
    write_maps(uid, gid)?;
    // Set after the credential changes above, which can clear it. A host that is killed
    // or crashes must take its plugins with it.
    os(i64::from(unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0)
    }))?;
    if unsafe { libc::getppid() } as u32 != p.host_pid {
        return Err(io::Error::other("sandbox host died during setup"));
    }
    mount(
        "none",
        Path::new("/"),
        "",
        libc::MS_REC | libc::MS_PRIVATE,
        "",
    )?;

    // The first child of an unshare(CLONE_NEWPID) is PID 1 of the new namespace. This
    // process stays behind as a thin waiter so the supervisor's handle still works. A
    // pipe lets the child notice if the waiter died before PR_SET_PDEATHSIG took effect.
    let mut fds = [0; 2];
    os(i64::from(unsafe {
        libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC)
    }))?;
    let (r, w) = (fds[0], fds[1]);
    match unsafe { libc::fork() } {
        -1 => return Err(io::Error::last_os_error()),
        0 => unsafe {
            libc::close(w);
        },
        child => unsafe {
            // This fork never execs, so it still has the host's signal handlers: replace
            // them with forwarding, so a graceful SIGTERM reaches the plugin.
            PLUGIN_PID.store(child, Ordering::SeqCst);
            for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGQUIT] {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = forward_signal as *const () as libc::sighandler_t;
                action.sa_flags = libc::SA_SIGINFO;
                libc::sigaction(sig, &action, std::ptr::null_mut());
            }
            // Close every inherited fd except the liveness pipe, notably std's exec-error
            // pipe, so the supervisor's spawn() returns as soon as the plugin has exec'd.
            libc::close(r);
            close_range(3, (w - 1) as u32, 0);
            close_range((w + 1) as u32, u32::MAX, 0);
            let mut status = 0;
            while libc::waitpid(child, &mut status, 0) < 0
                && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
            {}
            libc::_exit(if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else {
                128 + libc::WTERMSIG(status)
            })
        },
    }
    os(i64::from(unsafe {
        libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0)
    }))?;
    let mut probe = libc::pollfd {
        fd: r,
        events: 0,
        revents: 0,
    };
    if unsafe { libc::poll(&mut probe, 1, 0) } > 0 && probe.revents & libc::POLLHUP != 0 {
        return Err(io::Error::other("sandbox waiter died during setup"));
    }

    pivot_into_minimal_root(policy, &p.staging)?;

    let l = &policy.limits;
    rlimit(libc::RLIMIT_AS, l.address_space_bytes)?;
    rlimit(libc::RLIMIT_NPROC, l.nproc)?;
    rlimit(libc::RLIMIT_NOFILE, l.nofile)?;
    if let Some(cpu) = l.cpu_seconds {
        rlimit(libc::RLIMIT_CPU, cpu)?;
    }
    // Anything inherited from the caller must not survive the exec.
    close_range(3, u32::MAX, CLOSE_RANGE_CLOEXEC);
    // Built only now: Landlock rules bind to inodes, so they must be opened inside the
    // pivoted root, not inherited from the parent's mount tree.
    landlock_ruleset(policy)
        .map_err(io::Error::other)?
        .restrict_self()
        .map_err(io::Error::other)?;
    for program in &p.seccomp {
        seccompiler::apply_filter(program).map_err(io::Error::other)?;
    }
    Ok(())
}

/// Make `cmd` start inside the sandbox. `staging` is an existing, empty directory outside
/// any grant (it is only used as a mount point inside the plugin's private mount
/// namespace). Everything that can fail is checked or built here; the child still fails
/// closed (never execs) if the kernel refuses a step.
pub fn confine(cmd: &mut Command, policy: &Policy, staging: &Path) -> Result<(), SandboxError> {
    check_support()?;
    landlock_ruleset(policy)?; // dry run: surface configuration errors before forking
    let prepared = Prepared {
        host_pid: std::process::id(),
        policy: policy.clone(),
        staging: staging.to_path_buf(),
        seccomp: seccomp_programs()?,
    };
    cmd.env_clear().env("PATH", "/usr/local/bin:/usr/bin:/bin");
    for key in ["TERM", "LANG", "LC_ALL"] {
        if let Some(v) = std::env::var_os(key) {
            cmd.env(key, v);
        }
    }
    unsafe {
        cmd.pre_exec(move || enter(&prepared));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::process::{Output, Stdio};
    use std::time::{Duration, Instant};

    struct Fixture {
        tmp: tempfile::TempDir,
        policy: Policy,
    }

    impl Fixture {
        fn staging(&self) -> PathBuf {
            let s = self.tmp.path().join("stage");
            std::fs::create_dir_all(&s).unwrap();
            s
        }
        fn confined(&self, program: &str, args: &[&str]) -> Command {
            let mut cmd = Command::new(program);
            cmd.args(args);
            confine(&mut cmd, &self.policy, &self.staging()).unwrap();
            cmd
        }
        fn run(&self, script: &str) -> Output {
            self.confined("/bin/bash", &["-c", script])
                .output()
                .unwrap()
        }
        fn data(&self) -> PathBuf {
            self.tmp.path().join("data")
        }
    }

    fn setup() -> Fixture {
        // Not under /tmp: the plugin gets a private tmpfs there. Next to the test binary.
        let exe = std::env::current_exe().unwrap();
        let base = exe.parent().unwrap().parent().unwrap();
        let tmp = tempfile::tempdir_in(base).unwrap();
        std::fs::create_dir_all(tmp.path().join("data")).unwrap();
        let policy = Policy::baseline(Path::new("/usr/bin"), &tmp.path().join("data"));
        Fixture { tmp, policy }
    }

    #[test]
    fn a_symlink_planted_below_a_writable_grant_stops_the_launch() {
        let mut f = setup();
        let docs = f.data().join("sub/docs");
        let outside = f.tmp.path().join("outside");
        std::fs::create_dir_all(&docs).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        f.policy.read_only.push(docs.clone());
        assert!(f.run("true").status.success());
        // What a plugin with that writable grant can do between two launches.
        std::fs::remove_dir(&docs).unwrap();
        std::os::unix::fs::symlink(&outside, &docs).unwrap();
        let mut cmd = Command::new("/usr/bin/true");
        assert!(confine(&mut cmd, &f.policy, &f.staging()).is_err());
    }

    #[test]
    fn a_granted_file_inside_a_granted_directory_still_starts() {
        let mut f = setup();
        // Root-owned, and already visible through the baseline's `/usr`.
        f.policy.read_exec.push("/usr/bin/true".into());
        let out = f.confined("/usr/bin/true", &[]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
    }

    #[test]
    fn unsupported_kernel_fails_closed_naming_the_missing_feature() {
        let err = check_support_min(99).unwrap_err().to_string();
        assert!(err.contains("Landlock ABI v99 required"), "{err}");
    }

    #[test]
    fn reads_outside_grants_fail_and_granted_reads_work() {
        let mut f = setup();
        let (granted, denied) = (f.tmp.path().join("granted"), f.tmp.path().join("denied"));
        for d in [&granted, &denied] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("secret"), "hunter2").unwrap();
        }
        f.policy.read_only.push(granted.clone());
        let ok = f.run(&format!("cat {}/secret", granted.display()));
        assert_eq!(String::from_utf8_lossy(&ok.stdout), "hunter2");
        let no = f.run(&format!("cat {}/secret", denied.display()));
        assert!(!no.status.success());
    }

    #[test]
    fn writes_only_in_data_dir_and_private_tmp() {
        let f = setup();
        let outside = f.tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        assert!(f
            .run(&format!("echo x > {}/f", f.data().display()))
            .status
            .success());
        assert!(!f
            .run(&format!("echo x > {}/f", outside.display()))
            .status
            .success());
        let name = format!("ws-sandbox-test-{}", std::process::id());
        assert!(f
            .run(&format!("echo x > /tmp/{name} && cat /tmp/{name}"))
            .status
            .success());
        assert!(
            !Path::new("/tmp").join(name).exists(),
            "/tmp must be private"
        );
    }

    #[test]
    fn network_is_unreachable_without_a_grant_and_port_scoped_with_one() {
        let mut f = setup();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let connect = format!("exec 3<>/dev/tcp/127.0.0.1/{port}");
        assert!(!f.run(&connect).status.success(), "empty netns");
        f.policy.net_ports.push(port);
        assert!(f.run(&connect).status.success(), "granted port");
        let other = format!(
            "exec 3<>/dev/tcp/127.0.0.1/{}",
            port.wrapping_add(1).max(1024)
        );
        assert!(
            !f.run(&other).status.success(),
            "any other port stays denied"
        );
    }

    #[test]
    fn pid_namespace_rlimits_no_new_privs_and_exit_code_apply() {
        let mut f = setup();
        f.policy.limits.nofile = 64;
        let out = f.run("echo $$ $(ulimit -n) $(grep NoNewPrivs /proc/self/status | cut -f2)");
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1 64 1");
        assert_eq!(f.run("exit 7").status.code(), Some(7));
    }

    #[test]
    fn environment_is_cleared_and_host_files_and_sockets_do_not_exist() {
        let f = setup();
        std::env::set_var("WS_TEST_SECRET", "leak");
        let out =
            f.run("echo \"[$WS_TEST_SECRET][$SSH_AUTH_SOCK]\"; ls /run /home /etc 2>&1 | head -3");
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.starts_with("[][]"), "{text}");
        assert!(
            text.contains("No such file") || !text.contains("passwd"),
            "{text}"
        );
    }

    #[test]
    fn spawn_returns_promptly_and_killing_the_waiter_kills_the_plugin() {
        let f = setup();
        let started = Instant::now();
        let mut child = f
            .confined("/bin/sleep", &["30"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "spawn() must not wait for the plugin"
        );
        child.kill().unwrap(); // SIGKILL the waiter; PDEATHSIG must take the plugin down too
        let mut stdout = child.stdout.take().unwrap();
        let start = Instant::now();
        std::io::Read::read_to_end(&mut stdout, &mut Vec::new()).unwrap(); // EOF once nobody holds it
        child.wait().unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn the_sandbox_dies_with_the_thread_that_spawned_it() {
        let f = setup();
        let mut cmd = f.confined("/bin/sleep", &["30"]);
        let mut child = std::thread::spawn(move || cmd.spawn().unwrap())
            .join()
            .unwrap();
        let start = Instant::now();
        child.wait().unwrap();
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    /// Re-run by the tests below, inside the sandbox.
    #[test]
    fn escape_probe_child() {
        let Some(sock) = std::env::var_os("WS_ESCAPE_PROBE") else {
            return;
        };
        let errno = || io::Error::last_os_error().raw_os_error();
        // ptrace: ESRCH normally, EPERM under seccomp.
        let r = unsafe { libc::ptrace(libc::PTRACE_ATTACH, 0x7fff_fffe, 0, 0) };
        assert_eq!((r, errno()), (-1, Some(libc::EPERM)));
        for (domain, ty) in [
            (libc::AF_INET, libc::SOCK_RAW),
            (libc::AF_PACKET, libc::SOCK_DGRAM),
            (libc::AF_INET, libc::SOCK_DGRAM),
            (libc::AF_NETLINK, libc::SOCK_DGRAM),
        ] {
            let s = unsafe { libc::socket(domain, ty, 0) };
            assert_eq!(
                (s, errno()),
                (-1, Some(libc::EPERM)),
                "socket({domain},{ty})"
            );
        }
        // A host unix socket (D-Bus, ssh-agent, docker) is not in the plugin's root.
        let err = std::os::unix::net::UnixStream::connect(&sock).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        // The parent-death signal cannot be disarmed, nor the filters bypassed via x32.
        assert_eq!(
            (
                unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, 0, 0, 0, 0) },
                errno()
            ),
            (-1, Some(libc::EPERM))
        );
        #[cfg(target_arch = "x86_64")]
        assert_eq!(
            (
                unsafe { libc::syscall(i64::from(X32_SYSCALL_BIT) | libc::SYS_getpid) },
                errno()
            ),
            (-1, Some(libc::EPERM))
        );
        // TIOCSTI and nested namespaces are refused.
        assert_eq!(unsafe { libc::ioctl(0, libc::TIOCSTI, &b'x') }, -1);
        assert_eq!(
            (unsafe { libc::unshare(libc::CLONE_NEWUSER) }, errno()),
            (-1, Some(libc::EPERM))
        );
    }

    #[test]
    fn escape_routes_are_closed_inside_the_sandbox() {
        let mut f = setup();
        let exe = std::env::current_exe().unwrap();
        f.policy.read_exec.push(exe.parent().unwrap().into());
        // Short (a socket path is limited to 108 bytes) and in no policy path.
        let sock_dir = tempfile::tempdir_in("/dev/shm").unwrap();
        let sock_path = sock_dir.path().join("host.sock");
        let _host_socket = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
        let probe = |confined: bool| {
            let mut cmd = if confined {
                f.confined(exe.to_str().unwrap(), &[])
            } else {
                Command::new(&exe)
            };
            cmd.args([
                "--exact",
                "sandbox::tests::escape_probe_child",
                "--nocapture",
            ]);
            cmd.env("WS_ESCAPE_PROBE", &sock_path).output().unwrap()
        };
        let out = probe(true);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        assert!(
            !probe(false).status.success(),
            "control: the same probe fails without the sandbox"
        );
    }
}
