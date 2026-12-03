use std::collections::BTreeMap;
use std::io;

use anyhow::{Context, Result, ensure};
use landlock::{
    AccessNet, NetPort, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetStatus, Scope,
};
use seccompiler::{
    BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
    SeccompRule, apply_filter,
};

const SOCKETS: [i64; 2] = [libc::SYS_socket, libc::SYS_socketpair];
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

pub fn restrict_gui() -> Result<bool> {
    let mut rules = BTreeMap::new();
    for syscall in SOCKETS {
        rules.insert(
            syscall,
            vec![SeccompRule::new(vec![condition(
                0,
                SeccompCmpOp::Ne,
                libc::AF_UNIX,
            )?])?],
        );
    }
    for syscall in [
        libc::SYS_io_uring_setup,
        libc::SYS_io_uring_enter,
        libc::SYS_io_uring_register,
        libc::SYS_ptrace,
        libc::SYS_pidfd_getfd,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_execve,
        libc::SYS_execveat,
        libc::SYS_sched_setaffinity,
    ] {
        rules.insert(syscall, Vec::new());
    }
    #[cfg(target_arch = "x86_64")]
    deny_x32()?;
    // Filesystem-backed Wayland and portal sockets continue to work. A recent
    // kernel can also keep abstract host sockets outside the GUI's reach.
    let abstract_sockets_scoped = Ruleset::default()
        .scope(Scope::AbstractUnixSocket)
        .and_then(|ruleset| ruleset.create())
        .and_then(|ruleset| ruleset.restrict_self())
        .is_ok_and(|status| status.ruleset == RulesetStatus::FullyEnforced);
    install(rules, SeccompAction::Allow, DENIED)?;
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

pub fn check() -> Result<()> {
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
    let abstract_sockets_scoped = restrict_gui()?;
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
    println!("GUI, supervisor, fetch worker and parser isolation checks passed");
    println!("Abstract host sockets scoped by Landlock: {abstract_sockets_scoped}");
    Ok(())
}
