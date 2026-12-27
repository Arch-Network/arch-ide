//! Run each user compile as an unprivileged process with a private uid.
//!
//! The compile server stays root so it can assign uids, set directory modes,
//! and reap leftover processes. User code never runs as root. If the kernel
//! cannot apply Landlock, or the process cannot drop privileges, the build is
//! refused.

use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::{Mutex, OnceLock};

use anyhow::{anyhow, Context};
use tokio::process::Command as TokioCommand;

const PROGRAMS_DIR: &str = "/app/programs";
const UID_MIN: u32 = 20_000;
const UID_MAX: u32 = 29_999;
const BUILD_CACHE: &str = "/opt/build-cache";

/// Landlock ABI 2 filesystem rights: EXECUTE through REFER (bits 0 through 13).
/// Later kernels accept this same mask. ABI 1 stops at bit 12.
const LANDLOCK_ABI2_FS: u64 = (1 << 14) - 1;

const ACCESS_READ: u64 = (1 << 0) | (1 << 2) | (1 << 3); // EXECUTE | READ_FILE | READ_DIR
const ACCESS_WRITE: u64 = ACCESS_READ
    | (1 << 1) // WRITE_FILE
    | (1 << 4) // REMOVE_DIR
    | (1 << 5) // REMOVE_FILE
    | (1 << 6) // MAKE_CHAR
    | (1 << 7) // MAKE_DIR
    | (1 << 8) // MAKE_REG
    | (1 << 9) // MAKE_SOCK
    | (1 << 10) // MAKE_FIFO
    | (1 << 11) // MAKE_BLOCK
    | (1 << 12) // MAKE_SYM
    | (1 << 13); // REFER

static STATE: OnceLock<Mutex<SandboxState>> = OnceLock::new();
static READY: OnceLock<Result<(), String>> = OnceLock::new();

struct SandboxState {
    by_uuid: HashMap<String, u32>,
    used: HashSet<u32>,
}

#[derive(Clone, Debug)]
pub struct BuildSandbox {
    pub uid: u32,
    pub gid: u32,
    pub project_dir: PathBuf,
}

pub fn programs_dir() -> PathBuf {
    let configured = std::env::var_os("PROGRAMS_DIR").map(PathBuf::from);
    if let Some(path) = configured {
        return path;
    }
    let absolute = PathBuf::from(PROGRAMS_DIR);
    if absolute.exists() || Path::new("/app").is_dir() {
        absolute
    } else {
        PathBuf::from("programs")
    }
}

pub fn isolation_ready() -> Result<(), String> {
    READY
        .get()
        .cloned()
        .unwrap_or_else(|| Err("build isolation has not been initialized".into()))
}

/// Probe Landlock and confirm the server can drop privileges. On failure,
/// builds must be refused rather than run without isolation.
pub fn init() -> anyhow::Result<()> {
    let result = probe_and_prepare();
    let stored = match &result {
        Ok(()) => Ok(()),
        Err(err) => Err(err.to_string()),
    };
    let _ = READY.set(stored);
    result
}

fn probe_and_prepare() -> anyhow::Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(anyhow!(
            "compile server must start as root so each build can drop to an unprivileged user"
        ));
    }
    let abi = landlock_abi()?;
    if abi < 1 {
        return Err(anyhow!("Landlock is not available (abi {abi})"));
    }
    // Confirm a ruleset can be created with the ABI 2 mask we enforce.
    create_ruleset()?;

    // Builds run as unprivileged users and must be able to traverse into the
    // preinstalled toolchain. Listing /root stays denied.
    if Path::new("/root").is_dir() {
        fs::set_permissions("/root", fs::Permissions::from_mode(0o711))?;
    }

    let programs = programs_dir();
    fs::create_dir_all(&programs)?;
    // Execute-only for others: a build can enter its own directory by path
    // but cannot list sibling projects.
    fs::set_permissions(&programs, fs::Permissions::from_mode(0o711))?;
    chown_path(&programs, 0, 0)?;

    // Drop world access on shared caches. Builds receive a private writable
    // copy of anything cargo must update.
    for path in [
        "/opt/arch-sdk",
        "/opt/cargo-vendor",
        "/opt/cargo-home",
        "/opt/build-cache",
        "/root/.cargo",
        "/root/.rustup",
        "/root/.cache",
        "/root/.local",
        "/usr/local/solana",
    ] {
        let path = Path::new(path);
        if path.exists() {
            make_tree_readable_not_writable(path)?;
        }
    }

    let _ = STATE.set(Mutex::new(SandboxState {
        by_uuid: HashMap::new(),
        used: HashSet::new(),
    }));
    tracing::info!("Build isolation ready (Landlock ABI {abi})");
    Ok(())
}

fn landlock_abi() -> anyhow::Result<i32> {
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0,
            1u32, // LANDLOCK_CREATE_RULESET_VERSION
        )
    };
    if abi < 0 {
        return Err(anyhow!(
            "Landlock version probe failed: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(abi as i32)
}

fn create_ruleset() -> anyhow::Result<i32> {
    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
    }
    let attr = RulesetAttr {
        handled_access_fs: LANDLOCK_ABI2_FS,
    };
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const RulesetAttr,
            std::mem::size_of::<RulesetAttr>(),
            0u32,
        )
    };
    if fd < 0 {
        return Err(anyhow!(
            "Landlock ruleset create failed: {}",
            io::Error::last_os_error()
        ));
    }
    unsafe { libc::close(fd as i32) };
    Ok(fd as i32)
}

/// Assign a uid to this project and create its directory mode 0700.
pub fn prepare_project(uuid: &str) -> anyhow::Result<BuildSandbox> {
    isolation_ready().map_err(|e| anyhow!(e))?;
    let programs = programs_dir();
    let project_dir = programs.join(uuid);
    fs::create_dir_all(project_dir.join("src"))?;
    fs::create_dir_all(project_dir.join("target/deploy"))?;
    fs::create_dir_all(project_dir.join(".cargo-home"))?;
    fs::create_dir_all(project_dir.join(".tmp"))?;
    link_platform_tools(&project_dir)?;

    let uid = assign_uid(uuid, &project_dir)?;
    chown_tree(&project_dir, uid, uid)?;
    fs::set_permissions(&project_dir, fs::Permissions::from_mode(0o700))?;
    seed_target_cache(&project_dir, uid)?;
    write_private_cargo_home(&project_dir, uid)?;
    Ok(BuildSandbox {
        uid,
        gid: uid,
        project_dir,
    })
}

fn assign_uid(uuid: &str, project_dir: &Path) -> anyhow::Result<u32> {
    let mut state = STATE
        .get()
        .ok_or_else(|| anyhow!("sandbox state missing"))?
        .lock()
        .map_err(|_| anyhow!("sandbox state poisoned"))?;
    if let Some(uid) = state.by_uuid.get(uuid).copied() {
        return Ok(uid);
    }
    if let Ok(meta) = fs::metadata(project_dir) {
        let owner = meta.uid();
        if (UID_MIN..=UID_MAX).contains(&owner) && !state.used.contains(&owner) {
            state.used.insert(owner);
            state.by_uuid.insert(uuid.to_string(), owner);
            return Ok(owner);
        }
    }
    for uid in UID_MIN..=UID_MAX {
        if !state.used.contains(&uid) {
            state.used.insert(uid);
            state.by_uuid.insert(uuid.to_string(), uid);
            return Ok(uid);
        }
    }
    Err(anyhow!("no free build user id"))
}

pub fn release_project(uuid: &str) {
    let uid = {
        let Some(lock) = STATE.get() else { return };
        let Ok(mut state) = lock.lock() else { return };
        let uid = state.by_uuid.remove(uuid);
        if let Some(uid) = uid {
            state.used.remove(&uid);
        }
        uid
    };
    if let Some(uid) = uid {
        reap_uid(uid);
    }
}

fn seed_target_cache(project_dir: &Path, uid: u32) -> anyhow::Result<()> {
    let target = project_dir.join("target");
    let already = target.join(".seeded");
    if already.exists() {
        return Ok(());
    }
    let cache = Path::new(BUILD_CACHE).join("target");
    if cache.is_dir() {
        copy_dir(&cache, &target)?;
        // Cargo dep-info records the warmup target directory. Point those
        // paths at this project's target so the copied artifacts are reused.
        let warmup_target = programs_dir().join("warmup-cache").join("target");
        rewrite_copied_paths(&target, &warmup_target, &target)?;
        // Rewriting updates mtimes. Restore the cache timestamps so Cargo
        // does not treat a dependency as newer than the crate that uses it.
        restore_mtimes(&cache, &target)?;
        // The published cache is read-only. The per-build copy must be
        // writable by the build user.
        make_tree_owner_writable(&target)?;
        chown_tree(&target, uid, uid)?;
    }
    fs::write(&already, b"1")?;
    chown_path(&already, uid, uid)?;
    Ok(())
}

fn write_private_cargo_home(project_dir: &Path, uid: u32) -> anyhow::Result<()> {
    let home = project_dir.join(".cargo-home");
    fs::create_dir_all(&home)?;
    let source = Path::new("/opt/cargo-home/config.toml");
    if source.is_file() {
        fs::copy(source, home.join("config.toml"))?;
    }
    chown_tree(&home, uid, uid)?;
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

/// Apply isolation in the child after fork and before exec.
pub fn configure_command(cmd: &mut TokioCommand, sandbox: &BuildSandbox, timeout_secs: u64) {
    let uid = sandbox.uid;
    let gid = sandbox.gid;
    let project = sandbox.project_dir.clone();
    cmd.process_group(0);
    cmd.env_clear();
    cmd.env("PATH", "/root/.cargo/bin:/usr/local/solana:/usr/local/bin:/usr/bin:/bin");
    cmd.env("HOME", &project);
    cmd.env("TMPDIR", project.join(".tmp"));
    cmd.env("XDG_CACHE_HOME", project.join(".cache"));
    cmd.env("CARGO_HOME", project.join(".cargo-home"));
    cmd.env("CARGO_TARGET_DIR", project.join("target"));
    cmd.env("CARGO_NET_OFFLINE", "true");
    cmd.env("CARGO_NET_GIT_FETCH_WITH_CLI", "false");
    cmd.env("CARGO_BUILD_INCREMENTAL", "true");
    cmd.env("CARGO_PROFILE_RELEASE_INCREMENTAL", "true");
    cmd.env("CARGO_PROFILE_RELEASE_CODEGEN_UNITS", "256");
    cmd.env("CARGO_PROFILE_RELEASE_BUILD_OVERRIDE_DEBUG", "false");
    cmd.env("CARGO_DEP_BYTEMUCK_DERIVE_VERSION", "1.5.0");
    cmd.env("RUST_LOG", "debug");
    cmd.env("RUST_BACKTRACE", "1");
    cmd.env("GIT_TERMINAL_PROMPT", "0");
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null");
    cmd.env("GIT_CONFIG_NOSYSTEM", "1");
    cmd.env("AWS_EC2_METADATA_DISABLED", "true");
    cmd.env("RUSTUP_HOME", "/root/.rustup");
    if let Some(lib) = crate::link_local::preload_path() {
        cmd.env("LD_PRELOAD", lib);
    }
    unsafe {
        cmd.pre_exec(move || apply_child_isolation(uid, gid, &project, timeout_secs));
    }
}

pub fn apply_for_test(
    uid: u32,
    gid: u32,
    project: &std::path::Path,
) -> io::Result<()> {
    apply_child_isolation(uid, gid, project, 60)
}

fn apply_child_isolation(
    uid: u32,
    gid: u32,
    project: &Path,
    timeout_secs: u64,
) -> io::Result<()> {
    close_extra_fds()?;
    set_rlimits(timeout_secs)?;
    // Landlock and seccomp require no_new_privs for unprivileged callers.
    // Set it before dropping uid so the restriction cannot be undone.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    apply_landlock(project)?;
    apply_seccomp()?;
    if unsafe { libc::setgroups(0, std::ptr::null()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::setgid(gid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::setuid(uid) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::geteuid() } == 0 || unsafe { libc::getuid() } != uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "build process failed to drop privileges",
        ));
    }
    Ok(())
}

fn close_extra_fds() -> io::Result<()> {
    // Keep stdin, stdout, stderr. The parent passes only those pipes.
    let max = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    let max = if max < 0 { 1024 } else { max.min(4096) } as i32;
    for fd in 3..max {
        unsafe { libc::close(fd) };
    }
    Ok(())
}

fn set_rlimits(timeout_secs: u64) -> io::Result<()> {
    set_limit(libc::RLIMIT_NPROC, 256)?;
    set_limit(libc::RLIMIT_NOFILE, 1024)?;
    set_limit(libc::RLIMIT_FSIZE, 1024 * 1024 * 1024)?;
    set_limit(libc::RLIMIT_CPU, timeout_secs.saturating_add(30))?;
    // Virtual address space. rustc maps more than its resident size, so this
    // is a ceiling rather than the task memory limit.
    set_limit(libc::RLIMIT_AS, 6 * 1024 * 1024 * 1024)?;
    Ok(())
}

fn set_limit(resource: libc::__rlimit_resource_t, value: u64) -> io::Result<()> {
    let limit = libc::rlimit {
        rlim_cur: value,
        rlim_max: value,
    };
    if unsafe { libc::setrlimit(resource, &limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn apply_landlock(project: &Path) -> io::Result<()> {
    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
    }
    #[repr(C)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    let attr = RulesetAttr {
        handled_access_fs: LANDLOCK_ABI2_FS,
    };
    let ruleset = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr as *const RulesetAttr,
            std::mem::size_of::<RulesetAttr>(),
            0u32,
        )
    } as i32;
    if ruleset < 0 {
        return Err(io::Error::last_os_error());
    }

    let read_paths = [
        "/usr",
        "/lib",
        "/lib64",
        "/bin",
        "/sbin",
        "/etc",
        "/opt/arch-sdk",
        "/opt/cargo-vendor",
        "/opt/cargo-home",
        "/opt/build-cache",
        "/root/.cargo",
        "/root/.rustup",
        "/root/.cache",
        "/root/.local",
        "/usr/local",
        "/dev/null",
        "/dev/zero",
        "/dev/urandom",
        "/dev/random",
        "/proc",
        "/sys",
    ];
    for path in read_paths {
        add_path_rule(ruleset, path, ACCESS_READ)?;
    }
    // Parent directories need execute permission so the build can reach its
    // own project path. Read and list stay denied.
    // /proc is readable so compiler children can open /proc/self. The server
    // stays root, and procfs permission checks still deny a build user access
    // to the server environment, memory, and file descriptors.
    for path in ["/", "/app", "/app/programs", "/opt", "/root", "/dev"] {
        add_path_rule(ruleset, path, 1 << 0)?; // EXECUTE
    }
    add_path_rule(ruleset, project, ACCESS_WRITE)?;

    if unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset, 0u32) } != 0 {
        let err = io::Error::last_os_error();
        unsafe { libc::close(ruleset) };
        return Err(err);
    }
    unsafe { libc::close(ruleset) };
    Ok(())
}

fn add_path_rule(ruleset: i32, path: impl AsRef<Path>, access: u64) -> io::Result<()> {
    let path = path.as_ref();
    if !path.exists() {
        return Ok(());
    }
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let meta = fs::metadata(path)?;
    let allowed = if meta.is_dir() {
        access
    } else {
        // Directory-only rights are rejected on files.
        access & ((1 << 0) | (1 << 1) | (1 << 2) | (1 << 13))
    };
    #[repr(C)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }
    let beneath = PathBeneathAttr {
        allowed_access: allowed,
        parent_fd: fd,
    };
    let rc = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset,
            1u32, // LANDLOCK_RULE_PATH_BENEATH
            &beneath as *const PathBeneathAttr,
            0u32,
        )
    };
    unsafe { libc::close(fd) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn apply_seccomp() -> io::Result<()> {
    // x86_64 only. The production image is linux/amd64. Other architectures
    // refuse the build rather than run without the filter.
    #[cfg(not(target_arch = "x86_64"))]
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "build seccomp filter is defined for x86_64",
        ));
    }
    #[cfg(target_arch = "x86_64")]
    {
        apply_seccomp_x86_64()
    }
}

#[cfg(target_arch = "x86_64")]
fn apply_seccomp_x86_64() -> io::Result<()> {
    // Classic BPF. Deny inet sockets and a set of privileged syscalls.
    // socket(2) is checked against AF_INET and AF_INET6.
    const AUDIT_ARCH_X86_64: u32 = 0xC000_003E;
    const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
    const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
    const SECCOMP_RET_KILL: u32 = 0x8000_0000;
    let errno_perm = SECCOMP_RET_ERRNO | (libc::EPERM as u32);

    // BPF instructions are assembled below.
    let mut filter: Vec<libc::sock_filter> = Vec::new();
    let mut push = |code: u16, jt: u8, jf: u8, k: u32| {
        filter.push(libc::sock_filter { code, jt, jf, k });
    };

    // Load arch. Kill on mismatch.
    push(0x20, 0, 0, 4); // LD W ABS offsetof(seccomp_data, arch)
    push(0x15, 1, 0, AUDIT_ARCH_X86_64); // JEQ arch, skip kill
    push(0x06, 0, 0, SECCOMP_RET_KILL);
    // Load syscall number.
    push(0x20, 0, 0, 0); // LD W ABS offsetof(seccomp_data, nr)

    let deny_nrs: &[u32] = &[
        101, // ptrace
        155, // pivot_root
        165, // mount
        166, // umount2
        167, // swapon
        168, // swapoff
        169, // reboot
        175, // init_module
        176, // delete_module
        246, // kexec_load
        272, // unshare
        298, // perf_event_open
        308, // setns
        310, // process_vm_readv
        311, // process_vm_writev
        313, // finit_module
        321, // bpf
        323, // userfaultfd
        425, // io_uring_setup
        426, // io_uring_enter
        427, // io_uring_register
    ];
    // For each denied syscall: if nr matches, return EPERM.
    for nr in deny_nrs {
        push(0x15, 0, 1, *nr); // JEQ nr, next is deny, else skip deny
        push(0x06, 0, 0, errno_perm);
    }

    // socket: nr == 41. If so, inspect domain in args[0].
    // Layout: after the compares, if nr != 41 jump to allow. If domain is
    // AF_INET (2) or AF_INET6 (10) or AF_PACKET (17), deny.
    push(0x15, 0, 6, 41); // JEQ socket? next block : jump 6 to allow
    push(0x20, 0, 0, 16); // LD W ABS offsetof(seccomp_data, args[0]) low 32 bits
    push(0x15, 3, 0, 2); // AF_INET -> deny
    push(0x15, 2, 0, 10); // AF_INET6 -> deny
    push(0x15, 1, 0, 17); // AF_PACKET -> deny
    push(0x06, 0, 0, SECCOMP_RET_ALLOW);
    push(0x06, 0, 0, errno_perm);
    push(0x06, 0, 0, SECCOMP_RET_ALLOW);

    let prog = libc::sock_fprog {
        len: filter.len() as u16,
        filter: filter.as_mut_ptr(),
    };
    let rc = unsafe { libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &prog) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn kill_process_group(pid: u32) {
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

pub fn reap_uid(uid: u32) {
    let Ok(entries) = fs::read_dir("/proc") else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        let status = fs::read_to_string(entry.path().join("status")).unwrap_or_default();
        let mut real_uid = None;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                real_uid = rest.split_whitespace().next().and_then(|v| v.parse::<u32>().ok());
                break;
            }
        }
        if real_uid == Some(uid) {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}

fn link_platform_tools(project_dir: &Path) -> anyhow::Result<()> {
    // cargo-build-sbf looks for platform-tools under $HOME/.cache/solana.
    // HOME is the project directory, so point that path at the read-only
    // image cache instead of letting the build download tools.
    let cache = project_dir.join(".cache");
    fs::create_dir_all(&cache)?;
    let link = cache.join("solana");
    let target = Path::new("/root/.cache/solana");
    if target.is_dir() && !link.exists() {
        std::os::unix::fs::symlink(target, &link)?;
    }
    Ok(())
}

/// Return an internal directory to root ownership so later builds cannot
/// read or modify it through a reused user id.
pub fn lock_private_dir(path: &Path) -> anyhow::Result<()> {
    if !path.exists() {
        return Ok(());
    }
    chown_tree(path, 0, 0)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn make_tree_owner_writable(path: &Path) -> anyhow::Result<()> {
    let mut stack = vec![path.to_path_buf()];
    while let Some(current) = stack.pop() {
        let meta = fs::symlink_metadata(&current)?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let mode = meta.permissions().mode();
        let new_mode = if meta.is_dir() {
            mode | 0o700
        } else if mode & 0o111 != 0 {
            mode | 0o700
        } else {
            mode | 0o600
        };
        fs::set_permissions(&current, fs::Permissions::from_mode(new_mode))?;
        if meta.is_dir() {
            for entry in fs::read_dir(&current)? {
                stack.push(entry?.path());
            }
        }
    }
    Ok(())
}

fn make_tree_readable_not_writable(path: &Path) -> anyhow::Result<()> {
    let mut stack = vec![path.to_path_buf()];
    while let Some(current) = stack.pop() {
        let meta = fs::symlink_metadata(&current)
            .with_context(|| format!("stat {}", current.display()))?;
        // chmod follows symlinks. Skip them so a dangling toolchain link
        // cannot abort isolation setup, and so the link target is not
        // rewritten through a path outside this tree.
        if meta.file_type().is_symlink() {
            continue;
        }
        let mode = meta.permissions().mode();
        let new_mode = if meta.is_dir() {
            (mode | 0o555) & !0o222
        } else if mode & 0o111 != 0 {
            (mode | 0o555) & !0o222
        } else {
            (mode | 0o444) & !0o222
        };
        fs::set_permissions(&current, fs::Permissions::from_mode(new_mode))
            .with_context(|| format!("chmod {}", current.display()))?;
        if meta.is_dir() {
            for entry in fs::read_dir(&current)? {
                stack.push(entry?.path());
            }
        }
    }
    Ok(())
}

fn chown_tree(path: &Path, uid: u32, gid: u32) -> anyhow::Result<()> {
    let mut stack = vec![path.to_path_buf()];
    while let Some(current) = stack.pop() {
        chown_path(&current, uid, gid)?;
        let meta = fs::symlink_metadata(&current)?;
        if meta.is_dir() {
            for entry in fs::read_dir(&current)? {
                stack.push(entry?.path());
            }
        }
    }
    Ok(())
}

fn chown_path(path: &Path, uid: u32, gid: u32) -> anyhow::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())?;
    if unsafe { libc::lchown(c_path.as_ptr(), uid, gid) } != 0 {
        return Err(anyhow!(
            "chown {} failed: {}",
            path.display(),
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn restore_mtimes(from: &Path, to: &Path) -> anyhow::Result<()> {
    let mut stack = vec![from.to_path_buf()];
    while let Some(current) = stack.pop() {
        let meta = fs::symlink_metadata(&current)?;
        if meta.is_dir() {
            for entry in fs::read_dir(&current)? {
                stack.push(entry?.path());
            }
            continue;
        }
        if !meta.is_file() {
            continue;
        }
        let relative = current.strip_prefix(from)?;
        let dest = to.join(relative);
        if let (Ok(modified), Ok(file)) = (meta.modified(), fs::File::open(&dest)) {
            file.set_modified(modified)?;
        }
    }
    Ok(())
}

fn rewrite_copied_paths(root: &Path, from: &Path, to: &Path) -> anyhow::Result<()> {
    let from = from.to_string_lossy();
    let to = to.to_string_lossy();
    if from == to {
        return Ok(());
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(current) = stack.pop() {
        let meta = fs::symlink_metadata(&current)?;
        if meta.is_dir() {
            for entry in fs::read_dir(&current)? {
                stack.push(entry?.path());
            }
            continue;
        }
        if !meta.is_file() || meta.len() > 8 * 1024 * 1024 {
            continue;
        }
        let Ok(text) = fs::read_to_string(&current) else {
            continue;
        };
        if text.contains(from.as_ref()) {
            fs::write(&current, text.replace(from.as_ref(), to.as_ref()))?;
        }
    }
    Ok(())
}

fn copy_dir(from: &Path, to: &Path) -> anyhow::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
        let entry = entry?;
        let dest = to.join(entry.file_name());
        let meta = entry.metadata()?;
        if meta.is_dir() {
            copy_dir(&entry.path(), &dest)?;
        } else if meta.is_file() {
            fs::copy(entry.path(), &dest)?;
            // Cargo treats a dependency as dirty when its mtime is newer than
            // the crate that depends on it. Preserve the original order.
            if let Ok(modified) = meta.modified() {
                let dest_file = fs::File::open(&dest)?;
                dest_file.set_modified(modified)?;
            }
        }
    }
    Ok(())
}

/// Best-effort lock of the warmup cache after the server builds it as root.
pub fn publish_build_cache(from_target: &Path) -> anyhow::Result<()> {
    let dest = Path::new(BUILD_CACHE).join("target");
    if dest.exists() {
        fs::remove_dir_all(&dest)?;
    }
    merge_build_cache(from_target)
}

/// Add another warmup target tree to the read-only cache without dropping
/// artifacts that a different feature set already produced.
pub fn merge_build_cache(from_target: &Path) -> anyhow::Result<()> {
    let dest = Path::new(BUILD_CACHE).join("target");
    fs::create_dir_all(Path::new(BUILD_CACHE))?;
    copy_dir(from_target, &dest)?;
    make_tree_readable_not_writable(Path::new(BUILD_CACHE))?;
    Ok(())
}

pub fn build_cache_ready() -> bool {
    Path::new(BUILD_CACHE).join("target").is_dir()
}

/// Run a command under the build sandbox and wait for it. Used by tests and
/// by the IDL helper path.
pub fn run_sandboxed(
    sandbox: &BuildSandbox,
    program: &str,
    args: &[&str],
    timeout_secs: u64,
) -> anyhow::Result<std::process::Output> {
    let mut cmd = StdCommand::new(program);
    cmd.args(args).current_dir(&sandbox.project_dir);
    let uid = sandbox.uid;
    let gid = sandbox.gid;
    let project = sandbox.project_dir.clone();
    cmd.env_clear();
    cmd.env("PATH", "/root/.cargo/bin:/usr/local/solana:/usr/local/bin:/usr/bin:/bin");
    cmd.env("HOME", &project);
    cmd.env("TMPDIR", project.join(".tmp"));
    cmd.env("CARGO_HOME", project.join(".cargo-home"));
    cmd.env("CARGO_TARGET_DIR", project.join("target"));
    cmd.env("RUSTUP_HOME", "/root/.rustup");
    unsafe {
        cmd.pre_exec(move || apply_child_isolation(uid, gid, &project, timeout_secs));
    }
    let output = cmd.output()?;
    Ok(output)
}
