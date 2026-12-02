use std::collections::BTreeMap;
use std::io;

use anyhow::{Context, Result, ensure};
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

pub fn restrict_gui() -> Result<()> {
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
    // The host portal must be able to identify the GUI process.
    install(rules, SeccompAction::Allow, DENIED)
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

pub fn restrict_worker() -> Result<()> {
    make_nondumpable()?;
    let limit = libc::rlimit {
        rlim_cur: 32,
        rlim_max: 32,
    };
    // SAFETY: limit is a valid rlimit for the duration of this call.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) } != 0 {
        return Err(io::Error::last_os_error()).context("limiting worker file descriptors");
    }

    // The single-threaded worker needs memory, pipes, a clock, DNS and TCP.
    // Everything else, including process creation and Unix sockets, defaults to EPERM.
    let mut rules: BTreeMap<_, _> = [
        libc::SYS_read,
        libc::SYS_write,
        libc::SYS_readv,
        libc::SYS_writev,
        libc::SYS_close,
        libc::SYS_fcntl,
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
    let type_mask = (!(libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK)) as u32 as u64;
    let mut socket_rules = Vec::new();
    for family in [libc::AF_INET, libc::AF_INET6] {
        for kind in [libc::SOCK_STREAM, libc::SOCK_DGRAM] {
            socket_rules.push(SeccompRule::new(vec![
                condition(0, SeccompCmpOp::Eq, family)?,
                condition(1, SeccompCmpOp::MaskedEq(type_mask), kind)?,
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

    install(rules, DENIED, SeccompAction::Allow)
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
    Ok(())
}

pub fn check() -> Result<()> {
    let status = std::process::Command::new(std::env::current_exe()?)
        .arg("--check-worker")
        .status()?;
    ensure!(
        status.success(),
        "fetch worker isolation failed its self-check"
    );
    restrict_gui()?;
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
    println!("GUI and fetch worker isolation checks passed");
    Ok(())
}
