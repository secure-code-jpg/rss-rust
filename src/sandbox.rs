use std::collections::BTreeMap;
use std::io;
use std::os::unix::process::CommandExt;

use anyhow::{Context, Result, ensure};
use landlock::{
    AccessNet, NetPort, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus, Scope,
};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, apply_filter,
};

const DENIED: SeccompAction = SeccompAction::Errno(libc::EPERM as u32);

fn condition(argument: u8, comparison: SeccompCmpOp, value: i32) -> Result<SeccompCondition> {
    Ok(SeccompCondition::new(
        argument,
        SeccompCmpArgLen::Dword,
        comparison,
        value as u32 as u64,
    )?)
}

fn install(
    rules: BTreeMap<i64, Vec<SeccompRule>>,
    otherwise: SeccompAction,
    matched: SeccompAction,
) -> Result<()> {
    let program: BpfProgram = SeccompFilter::new(
        rules,
        otherwise,
        matched,
        std::env::consts::ARCH.try_into()?,
    )?
    .try_into()?;
    apply_filter(&program).context("installing the seccomp filter")
}

pub fn pin_to_one_cpu() -> Result<()> {
    let mut available = std::mem::MaybeUninit::<libc::cpu_set_t>::zeroed();
    let size = std::mem::size_of::<libc::cpu_set_t>();
    // SAFETY: available points to a suitably sized CPU set for the current thread.
    if unsafe { libc::sched_getaffinity(0, size, available.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error()).context("reading CPU affinity");
    }
    // SAFETY: sched_getaffinity succeeded and initialized the whole zeroed mask.
    let available = unsafe { available.assume_init() };
    let cpu = (0..libc::CPU_SETSIZE as usize)
        .find(|&cpu| {
            // SAFETY: the CPU index is bounded by the CPU set's size.
            unsafe { libc::CPU_ISSET(cpu, &available) }
        })
        .context("No logical CPU is available")?;
    let mut selected = available;
    // SAFETY: selected is a valid CPU set and cpu is within its bounds.
    unsafe {
        libc::CPU_ZERO(&mut selected);
        libc::CPU_SET(cpu, &mut selected);
        if libc::sched_setaffinity(0, size, &selected) != 0 {
            return Err(io::Error::last_os_error()).context("pinning to one logical CPU");
        }
    }
    Ok(())
}

pub fn restrict_gui(supervisor_pid: Option<u32>) -> Result<bool> {
    // Desktop IPC, rendering, application storage and the Rust thread runtime.
    let mut rules: BTreeMap<_, _> = [
        libc::SYS_read,
        libc::SYS_write,
        libc::SYS_readv,
        libc::SYS_writev,
        libc::SYS_pread64,
        libc::SYS_pwrite64,
        libc::SYS_close,
        libc::SYS_fcntl,
        libc::SYS_flock,
        libc::SYS_fstat,
        libc::SYS_newfstatat,
        libc::SYS_statx,
        libc::SYS_lseek,
        libc::SYS_openat,
        libc::SYS_faccessat,
        libc::SYS_faccessat2,
        libc::SYS_readlinkat,
        libc::SYS_getdents64,
        libc::SYS_getcwd,
        libc::SYS_mkdirat,
        libc::SYS_unlinkat,
        libc::SYS_renameat,
        libc::SYS_renameat2,
        libc::SYS_fchmod,
        libc::SYS_ftruncate,
        libc::SYS_fsync,
        libc::SYS_fdatasync,
        libc::SYS_brk,
        libc::SYS_mmap,
        libc::SYS_munmap,
        libc::SYS_mprotect,
        libc::SYS_mremap,
        libc::SYS_madvise,
        libc::SYS_memfd_create,
        libc::SYS_pkey_alloc,
        libc::SYS_pkey_free,
        libc::SYS_pkey_mprotect,
        libc::SYS_futex,
        libc::SYS_futex_waitv,
        libc::SYS_sched_getaffinity,
        libc::SYS_sched_yield,
        libc::SYS_restart_syscall,
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigreturn,
        libc::SYS_sigaltstack,
        libc::SYS_set_robust_list,
        libc::SYS_rseq,
        libc::SYS_getuid,
        libc::SYS_geteuid,
        libc::SYS_getgid,
        libc::SYS_getegid,
        libc::SYS_getresuid,
        libc::SYS_getresgid,
        libc::SYS_getpid,
        libc::SYS_gettid,
        libc::SYS_getrandom,
        libc::SYS_clock_gettime,
        libc::SYS_clock_nanosleep,
        libc::SYS_gettimeofday,
        libc::SYS_nanosleep,
        libc::SYS_ppoll,
        libc::SYS_pselect6,
        libc::SYS_epoll_create1,
        libc::SYS_epoll_ctl,
        libc::SYS_epoll_pwait,
        libc::SYS_epoll_pwait2,
        libc::SYS_eventfd2,
        libc::SYS_timerfd_create,
        libc::SYS_timerfd_settime,
        libc::SYS_pipe2,
        libc::SYS_dup,
        libc::SYS_dup3,
        libc::SYS_connect,
        libc::SYS_getsockname,
        libc::SYS_getpeername,
        libc::SYS_getsockopt,
        libc::SYS_setsockopt,
        libc::SYS_sendmsg,
        libc::SYS_recvmsg,
        libc::SYS_sendto,
        libc::SYS_recvfrom,
        libc::SYS_shutdown,
        libc::SYS_wait4,
        libc::SYS_waitid,
        libc::SYS_pidfd_open,
        libc::SYS_exit,
        libc::SYS_exit_group,
    ]
    .into_iter()
    .map(|syscall| (syscall, Vec::new()))
    .collect();
    #[cfg(target_arch = "x86_64")]
    rules.extend(
        [
            libc::SYS_access,
            libc::SYS_poll,
            libc::SYS_mkdir,
            libc::SYS_unlink,
            libc::SYS_readlink,
            libc::SYS_rename,
            libc::SYS_dup2,
            libc::SYS_arch_prctl,
        ]
        .into_iter()
        .map(|syscall| (syscall, Vec::new())),
    );

    for syscall in [libc::SYS_socket, libc::SYS_socketpair] {
        rules.insert(
            syscall,
            vec![SeccompRule::new(vec![condition(
                0,
                SeccompCmpOp::Eq,
                libc::AF_UNIX,
            )?])?],
        );
    }
    let thread_flags = libc::CLONE_VM
        | libc::CLONE_FS
        | libc::CLONE_FILES
        | libc::CLONE_SIGHAND
        | libc::CLONE_THREAD
        | libc::CLONE_SYSVSEM
        | libc::CLONE_SETTLS
        | libc::CLONE_PARENT_SETTID
        | libc::CLONE_CHILD_CLEARTID
        | libc::CLONE_CHILD_SETTID;
    rules.insert(
        libc::SYS_clone,
        vec![SeccompRule::new(vec![condition(
            0,
            SeccompCmpOp::MaskedEq((!thread_flags | libc::CLONE_THREAD) as u32 as u64),
            libc::CLONE_THREAD,
        )?])?],
    );
    // Seccomp cannot inspect clone3's structure. Returning ENOSYS lets libc
    // use clone with the thread flags checked above.
    rules.insert(libc::SYS_clone3, Vec::new());
    install(
        BTreeMap::from([(libc::SYS_clone3, Vec::new())]),
        SeccompAction::Allow,
        SeccompAction::Errno(libc::ENOSYS as u32),
    )?;
    rules.insert(
        libc::SYS_prctl,
        [
            libc::PR_SET_NAME,
            libc::PR_GET_NAME,
            libc::PR_CAPBSET_READ,
            libc::PR_GET_NO_NEW_PRIVS,
        ]
        .into_iter()
        .map(|operation| {
            Ok(SeccompRule::new(vec![condition(
                0,
                SeccompCmpOp::Eq,
                operation,
            )?])?)
        })
        .collect::<Result<Vec<_>>>()?,
    );
    rules.insert(
        libc::SYS_prlimit64,
        vec![SeccompRule::new(vec![
            condition(0, SeccompCmpOp::Eq, 0)?,
            SeccompCondition::new(2, SeccompCmpArgLen::Qword, SeccompCmpOp::Eq, 0)?,
        ])?],
    );
    if let Some(pid) = supervisor_pid {
        rules.insert(
            libc::SYS_kill,
            vec![SeccompRule::new(vec![
                condition(0, SeccompCmpOp::Eq, pid as i32)?,
                condition(1, SeccompCmpOp::Eq, libc::SIGKILL)?,
            ])?],
        );
    }
    rules.insert(
        libc::SYS_tgkill,
        vec![SeccompRule::new(vec![condition(
            0,
            SeccompCmpOp::Eq,
            std::process::id() as i32,
        )?])?],
    );
    #[cfg(target_arch = "x86_64")]
    deny_x32()?;
    // Filesystem-backed Wayland and portal sockets continue to work. A recent
    // kernel can also keep abstract host sockets outside the GUI's reach.
    let abstract_sockets_scoped = Ruleset::default()
        .scope(Scope::AbstractUnixSocket)
        .and_then(|ruleset| ruleset.create())
        .and_then(|ruleset| ruleset.restrict_self())
        .is_ok_and(|status| status.ruleset == RulesetStatus::FullyEnforced);
    install(rules, DENIED, SeccompAction::Allow)?;
    Ok(abstract_sockets_scoped)
}

#[cfg(target_arch = "x86_64")]
fn deny_x32() -> Result<()> {
    // The x32 calling convention uses the same audit architecture as x86-64.
    let load = (libc::BPF_LD | libc::BPF_W | libc::BPF_ABS) as u16;
    let jump = (libc::BPF_JMP | libc::BPF_JSET | libc::BPF_K) as u16;
    let ret = (libc::BPF_RET | libc::BPF_K) as u16;
    let number = std::mem::offset_of!(libc::seccomp_data, nr) as u32;
    apply_filter(&[
        seccompiler::sock_filter {
            code: load,
            jt: 0,
            jf: 0,
            k: number,
        },
        seccompiler::sock_filter {
            code: jump,
            jt: 0,
            jf: 1,
            k: 0x4000_0000,
        },
        seccompiler::sock_filter {
            code: ret,
            jt: 0,
            jf: 0,
            k: libc::SECCOMP_RET_ERRNO | libc::EPERM as u32,
        },
        seccompiler::sock_filter {
            code: ret,
            jt: 0,
            jf: 0,
            k: libc::SECCOMP_RET_ALLOW,
        },
    ])
    .context("blocking x32 syscalls")
}

fn make_nondumpable() -> Result<()> {
    // SAFETY: PR_SET_DUMPABLE takes the integer 0 and no pointers.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error()).context("disabling process inspection");
    }
    Ok(())
}

const WORKER_CPU_SECONDS: libc::rlim_t = 5;
const WORKER_EXTRA_ADDRESS_SPACE: libc::rlim_t = 192 * 1024 * 1024;

fn worker_limits() -> Result<()> {
    // Limit growth above the process's starting mappings. A preloaded allocator
    // can reserve a large virtual range before the worker enters main.
    let statm =
        std::fs::read_to_string("/proc/self/statm").context("reading worker address space")?;
    let pages: libc::rlim_t = statm
        .split_whitespace()
        .next()
        .context("missing worker address space")?
        .parse()?;
    // SAFETY: sysconf takes a selector and returns the system page size.
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    ensure!(page_size > 0, "Invalid system page size");
    let virtual_limit = pages
        .saturating_mul(page_size as libc::rlim_t)
        .saturating_add(WORKER_EXTRA_ADDRESS_SPACE);
    cap_resource(libc::RLIMIT_CPU, WORKER_CPU_SECONDS).context("limiting worker CPU time")?;
    cap_resource(libc::RLIMIT_AS, virtual_limit).context("limiting worker virtual memory")?;
    Ok(())
}

fn cap_resource(resource: libc::__rlimit_resource_t, maximum: libc::rlim_t) -> io::Result<()> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: limit is a valid, writable rlimit for the duration of this call.
    if unsafe { libc::getrlimit(resource, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    limit.rlim_max = limit.rlim_max.min(maximum);
    limit.rlim_cur = limit.rlim_cur.min(limit.rlim_max);
    // SAFETY: limit is a valid rlimit for the duration of this call.
    if unsafe { libc::setrlimit(resource, &limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn restrict_worker() -> Result<()> {
    worker_limits()?;
    restrict_worker_policy(None, false)
}

pub fn restrict_downloader() -> Result<()> {
    worker_limits()?;
    restrict_worker_policy(None, true)
}

pub fn restrict_supervisor(launcher_pid: u32) -> Result<()> {
    restrict_worker_policy(Some(launcher_pid), false)?;
    restrict_parser_network()
}

fn restrict_worker_policy(launcher_pid: Option<u32>, downloader: bool) -> Result<()> {
    make_nondumpable()?;
    cap_resource(libc::RLIMIT_NOFILE, 32).context("limiting worker file descriptors")?;

    install(
        worker_rules(launcher_pid, downloader)?,
        DENIED,
        SeccompAction::Allow,
    )
}

fn worker_rules(
    launcher_pid: Option<u32>,
    downloader: bool,
) -> Result<BTreeMap<i64, Vec<SeccompRule>>> {
    // The single-threaded worker needs memory, pipes, a clock, DNS and TCP.
    // Everything else, including process creation and Unix sockets, defaults to EPERM.
    let mut rules: BTreeMap<_, _> = [
        libc::SYS_read,
        libc::SYS_write,
        libc::SYS_readv,
        libc::SYS_writev,
        libc::SYS_close,
        libc::SYS_fstat,
        libc::SYS_munmap,
        libc::SYS_mremap,
        libc::SYS_madvise,
        libc::SYS_brk,
        libc::SYS_futex,
        libc::SYS_sched_yield,
        libc::SYS_getpid,
        libc::SYS_gettid,
        libc::SYS_getrandom,
        libc::SYS_clock_gettime,
        libc::SYS_gettimeofday,
        libc::SYS_clock_nanosleep,
        libc::SYS_nanosleep,
        libc::SYS_rt_sigaction,
        libc::SYS_rt_sigprocmask,
        libc::SYS_rt_sigreturn,
        libc::SYS_sigaltstack,
        libc::SYS_exit,
        libc::SYS_exit_group,
        libc::SYS_ppoll,
        libc::SYS_pselect6,
        libc::SYS_epoll_create1,
        libc::SYS_epoll_ctl,
        libc::SYS_epoll_pwait,
        libc::SYS_connect,
        libc::SYS_bind,
        libc::SYS_sendto,
        libc::SYS_recvfrom,
        libc::SYS_sendmsg,
        libc::SYS_recvmsg,
        libc::SYS_sendmmsg,
        libc::SYS_recvmmsg,
        libc::SYS_setsockopt,
        libc::SYS_getsockopt,
        libc::SYS_getsockname,
        libc::SYS_getpeername,
        libc::SYS_shutdown,
        libc::SYS_pkey_alloc,
        libc::SYS_pkey_free,
    ]
    .into_iter()
    .map(|syscall| (syscall, Vec::new()))
    .collect();
    #[cfg(target_arch = "x86_64")]
    rules.insert(libc::SYS_poll, Vec::new());

    for syscall in [libc::SYS_mmap, libc::SYS_mprotect, libc::SYS_pkey_mprotect] {
        rules.insert(
            syscall,
            vec![SeccompRule::new(vec![condition(
                2,
                SeccompCmpOp::MaskedEq(libc::PROT_EXEC as u64),
                0,
            )?])?],
        );
    }
    rules.insert(
        libc::SYS_prctl,
        vec![SeccompRule::new(vec![
            condition(0, SeccompCmpOp::Eq, libc::PR_SET_NO_NEW_PRIVS)?,
            condition(1, SeccompCmpOp::Eq, 1)?,
        ])?],
    );
    rules.insert(
        libc::SYS_seccomp,
        vec![SeccompRule::new(vec![
            condition(0, SeccompCmpOp::Eq, libc::SECCOMP_SET_MODE_FILTER as i32)?,
            condition(1, SeccompCmpOp::Eq, 0)?,
        ])?],
    );
    rules.insert(
        libc::SYS_fcntl,
        [libc::F_GETFD, libc::F_SETFD, libc::F_GETFL, libc::F_SETFL]
            .into_iter()
            .map(|operation| {
                Ok(SeccompRule::new(vec![condition(
                    1,
                    SeccompCmpOp::Eq,
                    operation,
                )?])?)
            })
            .collect::<Result<Vec<_>>>()?,
    );

    let type_mask = (!(libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK)) as u32 as u64;
    let mut socket_rules = Vec::new();
    for (kind, protocol) in [
        (libc::SOCK_STREAM, libc::IPPROTO_TCP),
        (libc::SOCK_DGRAM, libc::IPPROTO_UDP),
    ] {
        for protocol in [0, protocol] {
            socket_rules.push(SeccompRule::new(vec![
                condition(0, SeccompCmpOp::Eq, libc::AF_INET)?,
                condition(1, SeccompCmpOp::MaskedEq(type_mask), kind)?,
                condition(2, SeccompCmpOp::Eq, protocol)?,
            ])?);
        }
    }
    rules.insert(libc::SYS_socket, socket_rules);
    rules.insert(
        libc::SYS_ioctl,
        [libc::FIONBIO, libc::FIONREAD]
            .into_iter()
            .map(|request| {
                Ok(SeccompRule::new(vec![condition(
                    1,
                    SeccompCmpOp::Eq,
                    request as i32,
                )?])?)
            })
            .collect::<Result<Vec<_>>>()?,
    );

    if downloader {
        for syscall in [
            libc::SYS_landlock_create_ruleset,
            libc::SYS_landlock_add_rule,
            libc::SYS_landlock_restrict_self,
        ] {
            rules.insert(syscall, Vec::new());
        }
    }
    if let Some(pid) = launcher_pid {
        rules.insert(libc::SYS_wait4, Vec::new());
        rules.insert(
            libc::SYS_kill,
            vec![SeccompRule::new(vec![
                condition(0, SeccompCmpOp::Eq, pid as i32)?,
                condition(1, SeccompCmpOp::Eq, libc::SIGKILL)?,
            ])?],
        );
    }

    Ok(rules)
}

pub fn prepare_child(command: &mut std::process::Command) {
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: the post-fork hook captures only the parent PID and makes
    // async-signal-safe system calls without allocating or taking locks.
    // Only standard I/O can survive exec, including when other jobs are active.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            if libc::syscall(
                libc::SYS_close_range,
                3u32,
                u32::MAX,
                libc::CLOSE_RANGE_CLOEXEC,
            ) != 0
            {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

pub fn restrict_launcher() -> Result<()> {
    make_nondumpable()?;
    cap_resource(libc::RLIMIT_NOFILE, 64).context("limiting launcher file descriptors")?;

    // This filter is inherited across exec. Worker startup needs the dynamic
    // loader and read-only configuration, and the downloader needs IPv4.
    let mut rules = worker_rules(None, true)?;
    for syscall in [
        libc::SYS_execve,
        libc::SYS_getppid,
        libc::SYS_sched_getaffinity,
        libc::SYS_sched_setaffinity,
        libc::SYS_set_tid_address,
        libc::SYS_set_robust_list,
        libc::SYS_rseq,
        libc::SYS_pread64,
        libc::SYS_newfstatat,
        libc::SYS_statx,
        libc::SYS_faccessat,
        libc::SYS_faccessat2,
        libc::SYS_readlinkat,
        libc::SYS_lseek,
        libc::SYS_pipe2,
        libc::SYS_dup3,
        libc::SYS_close_range,
        libc::SYS_wait4,
        libc::SYS_waitid,
    ] {
        rules.insert(syscall, Vec::new());
    }
    #[cfg(target_arch = "x86_64")]
    for syscall in [
        libc::SYS_access,
        libc::SYS_readlink,
        libc::SYS_arch_prctl,
        libc::SYS_dup2,
    ] {
        rules.insert(syscall, Vec::new());
    }
    let write_flags =
        (libc::O_ACCMODE | libc::O_CREAT | libc::O_TRUNC | (libc::O_TMPFILE & !libc::O_DIRECTORY))
            as u64;
    let read_only = |arg| -> Result<_> {
        Ok(vec![SeccompRule::new(vec![condition(
            arg,
            SeccompCmpOp::MaskedEq(write_flags),
            libc::O_RDONLY,
        )?])?])
    };
    rules.insert(libc::SYS_openat, read_only(2)?);
    #[cfg(target_arch = "x86_64")]
    rules.insert(libc::SYS_open, read_only(1)?);

    // exec must be able to map libraries. Worker policies constrain later mappings.
    for syscall in [libc::SYS_mmap, libc::SYS_mprotect, libc::SYS_pkey_mprotect] {
        rules.insert(syscall, Vec::new());
    }
    rules.insert(
        libc::SYS_socketpair,
        vec![SeccompRule::new(vec![condition(
            0,
            SeccompCmpOp::Eq,
            libc::AF_UNIX,
        )?])?],
    );
    rules.insert(
        libc::SYS_prlimit64,
        vec![SeccompRule::new(vec![condition(0, SeccompCmpOp::Eq, 0)?])?],
    );
    rules.entry(libc::SYS_prctl).or_default().extend([
        SeccompRule::new(vec![
            condition(0, SeccompCmpOp::Eq, libc::PR_SET_PDEATHSIG)?,
            condition(1, SeccompCmpOp::Eq, libc::SIGKILL)?,
        ])?,
        SeccompRule::new(vec![
            condition(0, SeccompCmpOp::Eq, libc::PR_SET_DUMPABLE)?,
            condition(1, SeccompCmpOp::Eq, 0)?,
        ])?,
    ]);
    rules.insert(
        libc::SYS_kill,
        vec![SeccompRule::new(vec![
            condition(0, SeccompCmpOp::Gt, 0)?,
            condition(0, SeccompCmpOp::Le, i32::MAX)?,
            condition(1, SeccompCmpOp::Eq, libc::SIGKILL)?,
        ])?],
    );
    // Rust Command uses a standard SIGCHLD fork for a pre-exec callback.
    let fork_flags = libc::CLONE_CHILD_CLEARTID | libc::CLONE_CHILD_SETTID;
    rules.insert(
        libc::SYS_clone,
        vec![SeccompRule::new(vec![condition(
            0,
            SeccompCmpOp::MaskedEq(!fork_flags as u32 as u64),
            libc::SIGCHLD,
        )?])?],
    );
    rules.insert(libc::SYS_clone3, Vec::new());
    install(
        BTreeMap::from([(libc::SYS_clone3, Vec::new())]),
        SeccompAction::Allow,
        SeccompAction::Errno(libc::ENOSYS as u32),
    )?;
    install(rules, DENIED, SeccompAction::Allow)
}

pub fn restrict_download_ports(ports: impl IntoIterator<Item = u16>) {
    // Older kernels and some container profiles lack these Landlock rights.
    let Ok(mut rules) = Ruleset::default()
        .handle_access(AccessNet::BindTcp | AccessNet::ConnectTcp | AccessNet::ConnectSendUdp)
        .and_then(|rules| rules.create())
    else {
        return;
    };
    for port in ports {
        let rule = if port == 53 {
            NetPort::new(port, AccessNet::ConnectTcp | AccessNet::ConnectSendUdp)
        } else {
            NetPort::new(port, AccessNet::ConnectTcp)
        };
        match rules.add_rule(rule) {
            Ok(updated) => rules = updated,
            Err(_) => return,
        }
    }
    let _ = rules.restrict_self();
}

pub fn restrict_parser_network() -> Result<()> {
    // Offline roles finish startup and then close off all socket operations.
    let rules = [
        libc::SYS_socket,
        libc::SYS_socketpair,
        libc::SYS_connect,
        libc::SYS_bind,
        libc::SYS_sendto,
        libc::SYS_recvfrom,
        libc::SYS_sendmsg,
        libc::SYS_recvmsg,
        libc::SYS_sendmmsg,
        libc::SYS_recvmmsg,
        libc::SYS_setsockopt,
        libc::SYS_getsockopt,
        libc::SYS_getsockname,
        libc::SYS_getpeername,
        libc::SYS_shutdown,
    ]
    .into_iter()
    .map(|syscall| (syscall, Vec::new()))
    .collect();
    install(rules, SeccompAction::Allow, DENIED).context("isolating the feed parser")
}

fn socket_allowed(family: i32) -> bool {
    // SAFETY: socket returns a new descriptor on success. No buffers are passed.
    let descriptor = unsafe { libc::socket(family, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0) };
    if descriptor < 0 {
        return false;
    }
    // SAFETY: descriptor is owned by this function.
    unsafe { libc::close(descriptor) };
    true
}

pub fn check_worker() -> Result<()> {
    restrict_worker()?;
    ensure!(
        socket_allowed(libc::AF_INET),
        "worker could not create TCP socket"
    );
    ensure!(
        !socket_allowed(libc::AF_INET6),
        "download worker can create IPv6 sockets"
    );
    ensure!(
        !socket_allowed(libc::AF_UNIX),
        "worker can create desktop sockets"
    );
    ensure!(
        std::fs::File::open("/etc/passwd").is_err(),
        "worker could read an unrelated file"
    );
    ensure!(
        std::fs::OpenOptions::new()
            .write(true)
            .open("/etc/hosts")
            .is_err(),
        "worker could write a DNS configuration file"
    );
    ensure!(
        std::fs::File::open("/etc/resolv.conf").is_err(),
        "worker can read files after startup"
    );
    restrict_parser_network()?;
    ensure!(
        !socket_allowed(libc::AF_INET),
        "parser can create IPv4 sockets"
    );
    ensure!(
        !socket_allowed(libc::AF_INET6),
        "parser can create IPv6 sockets"
    );
    Ok(())
}

pub fn check_supervisor() -> Result<()> {
    restrict_supervisor(std::process::id())?;
    ensure!(
        !socket_allowed(libc::AF_INET),
        "supervisor can create IP sockets"
    );
    ensure!(
        !socket_allowed(libc::AF_UNIX),
        "supervisor can create Unix sockets"
    );
    ensure!(
        std::fs::File::open("/etc/hosts").is_err(),
        "supervisor can open files"
    );
    Ok(())
}

pub fn check_launcher() -> Result<()> {
    restrict_launcher()?;
    ensure!(
        !socket_allowed(libc::AF_INET6),
        "launcher can create IPv6 sockets"
    );
    ensure!(
        !socket_allowed(libc::AF_UNIX),
        "launcher can create desktop sockets"
    );
    ensure!(
        std::fs::File::open("/proc/self/status").is_ok(),
        "launcher cannot monitor workers"
    );
    ensure!(
        std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/null")
            .is_err(),
        "launcher can open files for writing"
    );
    Ok(())
}

pub fn check() -> Result<()> {
    ensure!(
        std::process::Command::new(std::env::current_exe()?)
            .arg("--check-launcher")
            .status()?
            .success(),
        "launcher isolation failed its self-check"
    );
    ensure!(
        std::process::Command::new(std::env::current_exe()?)
            .arg("--check-supervisor")
            .status()?
            .success(),
        "supervisor isolation failed its self-check"
    );
    let status = std::process::Command::new(std::env::current_exe()?)
        .arg("--check-worker")
        .status()?;
    ensure!(
        status.success(),
        "fetch worker isolation failed its self-check"
    );
    let abstract_sockets_scoped = restrict_gui(None)?;
    ensure!(
        socket_allowed(libc::AF_UNIX),
        "GUI cannot create desktop sockets"
    );
    ensure!(
        !socket_allowed(libc::AF_INET),
        "GUI can create IPv4 sockets"
    );
    ensure!(
        !socket_allowed(libc::AF_INET6),
        "GUI can create IPv6 sockets"
    );
    println!("GUI, supervisor, launcher, fetch worker and parser isolation checks passed");
    println!("Abstract host sockets scoped by Landlock: {abstract_sockets_scoped}");
    Ok(())
}
