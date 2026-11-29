//! Runs the TeX tools (latex, dvipng, dvips, gs) on text from model output.
//! Safety comes from isolation, not from filtering commands: each run gets
//! a fresh private folder (deleted after), no shell escape, a wall-clock
//! limit, a memory limit, a cap on the size of any file it writes and on
//! the folder as a whole.
//!
//! On Linux the kernel keeps what a run may open (Landlock): it reads its
//! own folder, the TeX trees, the texmf.cnf files, the renderer's TeX
//! formats and the system's programs, libraries and fonts, and writes
//! only in its own folder; of the descriptors the renderer holds it gets
//! stdin, stdout and stderr alone. It may still list any folder and see
//! any file's size and time, as Landlock limits opening a file, not asking
//! after it. Without Landlock, TeX does not run on Linux.
//!
//! openin_any=p used to keep TeX from reading by absolute path or in a
//! parent folder, but TeX Live 2026 made it a no-op. It is still set, for
//! older TeX Live; openout_any=p still keeps TeX from writing outside its
//! folder. On macOS nothing else limits what a run reads yet.

use std::fs::File;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

pub const MEMORY: u64 = 1 << 30; // address space of one run
pub const FILE_MAX: u64 = 16 * 1024 * 1024; // largest file a run may write
pub const FOLDER_MAX: u64 = 64 * 1024 * 1024; // all the files of a run together
const POLL: Duration = Duration::from_millis(5);
const SIZE_EVERY: Duration = Duration::from_millis(50);

/// A private folder for one TeX run, removed with everything in it when dropped.
pub struct Workdir {
    pub path: PathBuf,
}

impl Workdir {
    pub fn new() -> std::io::Result<Self> {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let name = format!(
            "typeset-{}-{}-{nanos}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        );
        static SWEPT: std::sync::Once = std::sync::Once::new();
        SWEPT.call_once(|| sweep_stale(&std::env::temp_dir(), STALE_AFTER));
        let path = std::env::temp_dir().join(name);
        std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Workdir { path })
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for Workdir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Older than this, a work folder was left by a renderer that was killed
/// (no run lasts a minute).
const STALE_AFTER: Duration = Duration::from_secs(3600);

/// Deletes this user's work folders in `temp` older than `age`: a renderer
/// killed mid-run (Claude Code quitting, the OOM killer) never drops its
/// Workdir.
fn sweep_stale(temp: &Path, age: Duration) {
    use std::os::unix::fs::MetadataExt;
    let Ok(entries) = std::fs::read_dir(temp) else {
        return;
    };
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let ours = name.strip_prefix("typeset-").is_some_and(|rest| {
            rest.split('-').count() == 3
                && rest
                    .split('-')
                    .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        });
        // Not followed: a link of that name is no folder of ours.
        let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
            continue;
        };
        let old = meta
            .modified()
            .is_ok_and(|at| now.duration_since(at).is_ok_and(|d| d > age));
        if ours && meta.is_dir() && meta.uid() == me && old {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Exited with this status.
    Exited(i32),
    /// Killed by a signal: the memory or file size limit, most often.
    Signalled,
    TimedOut,
    /// Its files grew past FOLDER_MAX.
    TooMuchOutput,
    NotStarted,
}

impl Outcome {
    pub fn ok(self) -> bool {
        self == Outcome::Exited(0)
    }
}

/// In words, for an error a user reads.
impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Outcome::Exited(code) => write!(f, "exited {code}"),
            Outcome::Signalled => f.write_str("stopped at its memory, file size or CPU limit"),
            Outcome::TimedOut => f.write_str("timed out"),
            Outcome::TooMuchOutput => f.write_str("wrote too much"),
            Outcome::NotStarted => f.write_str("could not start"),
        }
    }
}

/// The environment of every run in `dir`: paranoid file writing (and
/// reading, which TeX Live 2026 ignores), no shell escape, no font metrics,
/// sources or formats made (a missing font or format must fail at once,
/// not start mktexfmt), and temporary files in its own folder, where it
/// may read them back and their size counts.
/// A font that has only a Metafont source (bbm, concrete) gets its bitmap
/// made at each size dvipng or dvips needs: in the run's folder too, as
/// the system's font cache is not the run's to write in, and Landlock
/// would refuse what `test -w` in mktexnam allows.
fn tex_env(command: &mut Command, dir: &Path) {
    for name in ["TEXINPUTS", "TEXMFOUTPUT", "TEXMFCNF", "TEXFORMATS"] {
        command.env_remove(name);
    }
    command.env("TMPDIR", dir);
    command.env("MT_DESTROOT", dir);
    command.envs([
        ("openin_any", "p"),
        ("openout_any", "p"),
        ("shell_escape", "f"),
        ("max_print_line", "10000"),
        ("error_line", "254"),
        ("half_error_line", "238"),
        ("MKTEXTFM", "0"),
        ("MKTEXMF", "0"),
        ("MKTEXFMT", "0"),
    ]);
}

/// The size of the files in `dir` and the folders in it (the bitmap fonts
/// a run makes go in folders of their own). Links are not followed
/// (DirEntry::metadata does not).
fn folder_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|entry| Some((entry.metadata().ok()?, entry)))
        .map(|(meta, entry)| {
            if meta.is_dir() {
                folder_size(&entry.path())
            } else {
                meta.len()
            }
        })
        .sum()
}

/// What a run may read.
#[derive(Debug, Clone, Copy)]
pub enum Reads<'a> {
    /// A TeX tool's run: its own folder, the system's programs, libraries
    /// and fonts, the program's folder and libraries (in a folder of the
    /// user's, the program and, if it is compiled, its libraries alone),
    /// and these folders and files, read-only
    /// (the TeX trees, texmf.cnf files and package files, and whatever else
    /// a caller adds). A path that holds the home or the temporary folder is
    /// left out, as it would open all the user's files or the other runs'.
    /// Only Landlock reads the paths.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Tex(&'a [PathBuf]),
    /// Whatever the renderer may: for kpsewhich alone, which is given the
    /// renderer's own file names and the user's package names, never text
    /// from a reply, and which finds the trees Tex is given.
    Anything,
}

/// Whether a run can be kept to what `Reads::Tex` allows here: on Linux
/// only with Landlock (5.13 or later, and turned on). Without it TeX is
/// off, and a run with `Reads::Tex` does not start.
#[cfg(target_os = "linux")]
pub fn isolates() -> bool {
    landlock::abi() >= 1
}

/// Elsewhere nothing limits what a run reads yet: TeX runs as it did.
#[cfg(not(target_os = "linux"))]
pub fn isolates() -> bool {
    true
}

/// The file in a run's folder that holds what the last run there printed to
/// stderr: the only word dvipng and dvips give of a font they left out,
/// and of why latex stopped before it wrote a log.
pub const STDERR: &str = "stderr";

/// Runs `argv` in `dir` (stdout to the file `stdout` there, or nowhere;
/// stderr to STDERR there), reading only what `reads` allows, and waits at
/// most `timeout`; on a timeout or too much output the run and anything it
/// started are killed. On Linux a run that cannot be kept to `reads` does
/// not start.
pub fn run(argv: &[&str], dir: &Path, timeout: Duration, stdout: Option<&str>, reads: Reads) -> Outcome {
    let Some((program, args)) = argv.split_first() else {
        return Outcome::NotStarted;
    };
    // Made here, as the child may only make system calls; closed once the
    // child has started.
    #[cfg(target_os = "linux")]
    let rules = match reads {
        Reads::Tex(extra) => match landlock::rules(dir, program, extra) {
            Some(rules) => Some(rules),
            None => return Outcome::NotStarted,
        },
        Reads::Anything => None,
    };
    #[cfg(target_os = "linux")]
    let ruleset = rules.as_ref().map(std::os::fd::AsRawFd::as_raw_fd);
    // Nothing limits what a run reads here yet (see isolates).
    #[cfg(not(target_os = "linux"))]
    let _ = reads;
    let out = match stdout {
        Some(name) => match File::create(dir.join(name)) {
            Ok(file) => Stdio::from(file),
            Err(_) => return Outcome::NotStarted,
        },
        None => Stdio::null(),
    };
    let Ok(err) = File::create(dir.join(STDERR)) else {
        return Outcome::NotStarted;
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(out)
        .stderr(err);
    tex_env(&mut command, dir);
    let cpu = timeout.as_secs() + 2;
    #[cfg(target_os = "linux")]
    let parent = std::process::id() as libc::pid_t;
    // SAFETY: between fork and exec only async-signal-safe calls (setsid,
    // prctl, getppid, setrlimit, landlock_restrict_self, close_range), on
    // values computed before the fork.
    unsafe {
        command.pre_exec(move || {
            libc::setsid(); // its own group, so a kill reaches what it starts
            // Killed with the renderer (the thread that forks it waits for
            // it): no run outlives the time and folder limits kept here.
            #[cfg(target_os = "linux")]
            {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                if libc::getppid() != parent {
                    // The renderer is gone (no allocation after fork).
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
            }
            let limit = |resource, value: u64| {
                let lim = libc::rlimit {
                    rlim_cur: value as libc::rlim_t,
                    rlim_max: value as libc::rlim_t,
                };
                libc::setrlimit(resource, &lim)
            };
            limit(libc::RLIMIT_AS, MEMORY);
            limit(libc::RLIMIT_FSIZE, FILE_MAX);
            limit(libc::RLIMIT_CPU, cpu);
            limit(libc::RLIMIT_CORE, 0);
            #[cfg(target_os = "linux")]
            if let Some(ruleset) = ruleset {
                landlock::enter(ruleset)?;
                // A descriptor the renderer was given open (a pipe from
                // Claude Code, say) would be read through /proc/self/fd,
                // which Landlock does not keep for pipes and sockets: all
                // but stdin, stdout and stderr close at exec.
                if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    let spawned = command.spawn();
    #[cfg(target_os = "linux")]
    drop(rules);
    let Ok(mut child) = spawned else {
        return Outcome::NotStarted;
    };
    let group = child.id() as libc::pid_t;
    let kill = |child: &mut std::process::Child| {
        // SAFETY: a plain kill(2) of the group the child leads.
        unsafe { libc::kill(-group, libc::SIGKILL) };
        let _ = child.kill();
        let _ = child.wait();
    };
    let start = Instant::now();
    let mut measured = start;
    loop {
        match has_ended(group) {
            Some(true) => {
                // Anything it left running goes with it. The child is not
                // reaped yet, so its number, the group's, cannot have gone
                // to another process.
                // SAFETY: as above.
                unsafe { libc::kill(-group, libc::SIGKILL) };
                return match child.wait().map(|status| status.code()) {
                    Ok(Some(code)) => Outcome::Exited(code),
                    _ => Outcome::Signalled,
                };
            }
            Some(false) => {}
            None => {
                kill(&mut child);
                return Outcome::Signalled;
            }
        }
        if start.elapsed() >= timeout {
            kill(&mut child);
            return Outcome::TimedOut;
        }
        if measured.elapsed() >= SIZE_EVERY {
            measured = Instant::now();
            if folder_size(dir) > FOLDER_MAX {
                kill(&mut child);
                return Outcome::TooMuchOutput;
            }
        }
        std::thread::sleep(POLL);
    }
}

/// Whether the child `pid` has ended, leaving it to be reaped (None when
/// that cannot be asked).
fn has_ended(pid: libc::pid_t) -> Option<bool> {
    // SAFETY: an all-zero siginfo_t is valid; waitid fills it in, and with
    // WNOWAIT leaves the child waitable.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let status = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    // With WNOHANG, si_signo stays 0 while the child runs.
    (status == 0).then_some(info.si_signo != 0)
}

/// The start of a file the run wrote (at most `max` bytes), as text.
pub fn read_text(path: &Path, max: u64) -> Option<String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    File::open(path).ok()?.take(max).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Whether `program` is an executable file in a folder of PATH.
pub fn on_path(program: &str) -> bool {
    which(program).is_some()
}

/// The first executable file named `program` in a folder of PATH.
pub fn which(program: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|file| std::fs::metadata(file).is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0))
}

/// Landlock: the kernel keeps a process, and all it starts, to the files
/// its rules allow, for good. The rules are made in the renderer; the child
/// only enters them before it starts the program.
#[cfg(target_os = "linux")]
mod landlock {
    use std::fs::File;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    // From linux/landlock.h.
    const CREATE_RULESET_VERSION: libc::c_uint = 1;
    const RULE_PATH_BENEATH: libc::c_uint = 1;
    const EXECUTE: u64 = 1 << 0;
    const WRITE_FILE: u64 = 1 << 1;
    const READ_FILE: u64 = 1 << 2;
    const READ_DIR: u64 = 1 << 3;
    /// Every right of ABI 1: the four above, and removing and making files,
    /// folders, links, devices, pipes and sockets.
    const ABI_1: u64 = (1 << 13) - 1;
    /// Making a symbolic link, among ABI 1's.
    const MAKE_SYM: u64 = 1 << 12;
    /// Making a device, a Unix socket or a named pipe, among ABI 1's.
    const MAKE_SPECIAL: u64 = (1 << 6) | (1 << 9) | (1 << 10) | (1 << 11);
    /// ABI 2: linking or moving a file into another folder.
    const REFER: u64 = 1 << 13;
    /// ABI 3: cutting a file short.
    const TRUNCATE: u64 = 1 << 14;
    /// The rights a rule on a file, not a folder, may hold.
    const FILE_RIGHTS: u64 = EXECUTE | WRITE_FILE | READ_FILE | TRUNCATE;

    /// ABI 4: binding and connecting TCP sockets.
    const NET_TCP: u64 = (1 << 0) | (1 << 1);
    /// ABI 6: connecting to an abstract Unix socket and signalling a
    /// process outside the run.
    const SCOPES: u64 = (1 << 0) | (1 << 1);

    /// struct landlock_ruleset_attr. A kernel older than a field takes it
    /// when it is 0, so this works with every Landlock version.
    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
        scoped: u64,
    }

    /// struct landlock_path_beneath_attr, which is packed.
    #[repr(C, packed)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: RawFd,
    }

    /// What the programs need besides the TeX trees and their own folder:
    /// libraries, the dynamic linker's cache, the time zone, fonts and paper
    /// sizes, Ghostscript's files, randomness. Not the rest of /etc, nor
    /// /home, /tmp, /var, /run or /proc (/proc/self/environ would show the
    /// renderer's environment).
    const SYSTEM: &[&str] = &[
        "/usr",
        "/lib",
        "/lib32",
        "/lib64",
        "/libx32",
        "/bin",
        "/sbin",
        "/nix/store",
        "/gnu/store",
        "/etc/ld.so.cache",
        "/etc/localtime",
        "/etc/fonts",
        "/etc/paperspecs",
        "/etc/papersize",
        "/etc/ghostscript",
        "/var/lib/ghostscript",
        "/var/cache/fontconfig",
        "/dev/urandom",
        "/dev/zero",
    ];

    /// The Landlock version the kernel has, 0 without it.
    pub fn abi() -> i64 {
        static ABI: OnceLock<i64> = OnceLock::new();
        // SAFETY: with no attribute and size 0 this only asks for the
        // version.
        *ABI.get_or_init(|| unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                std::ptr::null::<RulesetAttr>(),
                0usize,
                CREATE_RULESET_VERSION,
            )
            .max(0)
        })
    }

    /// The rights this kernel can keep: a right it does not know would make
    /// it refuse the whole rule set.
    fn handled(abi: i64) -> u64 {
        let refer = if abi >= 2 { REFER } else { 0 };
        let truncate = if abi >= 3 { TRUNCATE } else { 0 };
        ABI_1 | refer | truncate
    }

    /// The rules of a run of `program` in `dir`: run and read the system's
    /// files and the program's folder (see `own`), read `extra`, read and
    /// write in `dir` alone, use no TCP socket (Linux 6.7), and connect to
    /// no abstract Unix socket nor signal a process outside (6.12). Any
    /// folder may be listed, its files not read: kpathsea finds the path
    /// of the current folder by listing each folder above it, and TeX
    /// takes a folder it opens as an empty file. None when Landlock is
    /// missing or `dir` cannot be allowed.
    pub fn rules(dir: &Path, program: &str, extra: &[PathBuf]) -> Option<OwnedFd> {
        let abi = abi();
        if abi < 1 {
            return None;
        }
        let handled = handled(abi);
        // No network, no abstract socket and no signal outside the run:
        // none of the tools needs one.
        let attr = RulesetAttr {
            handled_access_fs: handled,
            handled_access_net: if abi >= 4 { NET_TCP } else { 0 },
            scoped: if abi >= 6 { SCOPES } else { 0 },
        };
        // SAFETY: attr outlives the call and its size is given.
        let fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &raw const attr,
                std::mem::size_of::<RulesetAttr>(),
                0u32,
            )
        };
        let fd = RawFd::try_from(fd).ok().filter(|fd| *fd >= 0)?;
        // SAFETY: the kernel just opened fd (close-on-exec), owned by no one.
        let rules = unsafe { OwnedFd::from_raw_fd(fd) };
        // Where the program really is (a TeX Live outside /usr, reached by
        // a link on PATH).
        let own = super::which(program)
            .and_then(|path| path.canonicalize().ok())
            .map(|path| own(&path))
            .unwrap_or_default();
        for path in SYSTEM.iter().map(PathBuf::from).chain(own) {
            if is_safe(&path) {
                allow(&rules, &path, (EXECUTE | READ_FILE | READ_DIR) & handled);
            }
        }
        for path in extra.iter().filter(|path| is_safe(path)) {
            allow(&rules, path, (READ_FILE | READ_DIR) & handled);
        }
        allow(&rules, Path::new("/"), READ_DIR & handled);
        allow(
            &rules,
            Path::new("/dev/null"),
            (READ_FILE | WRITE_FILE | TRUNCATE) & handled,
        );
        // No links, named pipes, sockets or devices either: none of the
        // tools makes one, and the renderer opens and reads the files a run
        // leaves (out, stderr, p1.png), where a link would lead out and a
        // named pipe would keep it waiting.
        allow(&rules, dir, handled & !EXECUTE & !MAKE_SYM & !MAKE_SPECIAL).then_some(rules)
    }

    /// What a run of `program` (its real path) may run and read of where it
    /// is: its folder, and the lib and lib64 folders beside that, where a
    /// TeX Live outside /usr keeps its libraries (conda; a program built
    /// to find them in $ORIGIN/../lib). In the home or temporary folder, a
    /// folder without kpsewhich is the user's (~/bin, ~/.local/bin), not
    /// TeX Live's: the program is given, not the user's other files beside
    /// it. A script there (a wrapper that starts TeX Live's) gets nothing
    /// more; a compiled program (gs in a conda environment of the user's)
    /// gets the lib and lib64 folders beside, which ld.so loads it from.
    /// A folder there with kpsewhich in it is given whole, even when both
    /// are wrappers (TeX Live in a container).
    fn own(program: &Path) -> Vec<PathBuf> {
        let Some(folder) = program.parent() else {
            return Vec::new();
        };
        let libraries = folder
            .parent()
            .into_iter()
            .flat_map(|prefix| [prefix.join("lib"), prefix.join("lib64")])
            .filter_map(|path| path.canonicalize().ok());
        let users = guarded().iter().any(|kept| folder.starts_with(kept));
        if users && !folder.join("kpsewhich").is_file() {
            let compiled = is_elf(program).then_some(libraries).into_iter().flatten();
            return std::iter::once(program.to_path_buf()).chain(compiled).collect();
        }
        std::iter::once(folder.to_path_buf()).chain(libraries).collect()
    }

    /// Whether `file` is a compiled program (ELF), not a script.
    pub fn is_elf(file: &Path) -> bool {
        use std::io::Read;
        let mut magic = [0; 4];
        File::open(file)
            .and_then(|mut file| file.read_exact(&mut magic))
            .is_ok()
            && magic == *b"\x7fELF"
    }

    /// Enters `ruleset`, for good: called in the child between fork and
    /// exec, so it makes system calls only.
    pub fn enter(ruleset: RawFd) -> std::io::Result<()> {
        // SAFETY: plain system calls on numbers; no memory is touched.
        unsafe {
            // Landlock asks for it: the program cannot gain rights by exec.
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0
                || libc::syscall(libc::SYS_landlock_restrict_self, ruleset, 0u32) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// Lets the run use `path` and everything under it with `access` (on a
    /// file, those of them a file can have); false when it is not there or
    /// the kernel refuses the rule.
    fn allow(rules: &OwnedFd, path: &Path, access: u64) -> bool {
        let Ok(file) = File::options().read(true).custom_flags(libc::O_PATH).open(path) else {
            return false;
        };
        let is_dir = file.metadata().is_ok_and(|meta| meta.is_dir());
        let attr = PathBeneathAttr {
            allowed_access: if is_dir { access } else { access & FILE_RIGHTS },
            parent_fd: file.as_raw_fd(),
        };
        // SAFETY: attr and the descriptors outlive the call.
        let added = unsafe {
            libc::syscall(
                libc::SYS_landlock_add_rule,
                rules.as_raw_fd(),
                RULE_PATH_BENEATH,
                &raw const attr,
                0u32,
            )
        };
        added == 0
    }

    /// Whether a run may be given `path`: not when the home folder or the
    /// temporary folder lies in it (`/`, or an odd TEXMFHOME), as all the
    /// user's files or the other runs' folders would be open.
    fn is_safe(path: &Path) -> bool {
        let Ok(path) = path.canonicalize() else {
            return false;
        };
        !guarded().iter().any(|kept| kept.starts_with(&path))
    }

    /// The home folder and the temporary folder, their real paths.
    fn guarded() -> &'static [PathBuf] {
        static GUARDED: OnceLock<Vec<PathBuf>> = OnceLock::new();
        GUARDED.get_or_init(|| {
            [std::env::var_os("HOME").map(PathBuf::from), Some(std::env::temp_dir())]
                .into_iter()
                .flatten()
                .filter_map(|path| path.canonicalize().ok())
                .collect()
        })
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use super::{Outcome, Reads, Workdir};
    #[cfg(target_os = "linux")]
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    #[test]
    fn a_work_folder_left_by_a_killed_run_is_swept() {
        let temp = std::env::temp_dir().join(format!("typeset-sweep-test-{}", std::process::id()));
        let stale = temp.join("typeset-1-0-123");
        let fresh = temp.join("typeset-2-0-456");
        let other = temp.join("typeset-notes");
        for dir in [&stale, &fresh, &other] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::thread::sleep(Duration::from_millis(1100));
        std::fs::create_dir_all(fresh.join("f")).unwrap(); // touched now
        super::sweep_stale(&temp, Duration::from_secs(1));
        assert!(!stale.exists());
        assert!(fresh.exists());
        assert!(other.exists(), "not a work folder's name");
        std::fs::remove_dir_all(&temp).unwrap();
    }

    /// What `cat` prints of `file`, run in `dir` as a TeX tool that may
    /// also read `extra`.
    #[cfg(target_os = "linux")]
    fn cat(dir: &Workdir, file: &Path, extra: &[PathBuf]) -> String {
        let (outcome, text) = cat_run(dir, file, extra);
        assert_ne!(outcome, Outcome::NotStarted, "{}", file.display());
        text
    }

    /// As `cat`, with how the run ended, and no check made.
    #[cfg(target_os = "linux")]
    fn cat_run(dir: &Workdir, file: &Path, extra: &[PathBuf]) -> (Outcome, String) {
        let _ = std::fs::remove_file(dir.file("out"));
        let argv = ["cat", &file.to_string_lossy()];
        let outcome = super::run(&argv, &dir.path, Duration::from_secs(5), Some("out"), Reads::Tex(extra));
        let text = String::from_utf8_lossy(&std::fs::read(dir.file("out")).unwrap_or_default()).into_owned();
        (outcome, text)
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_tex_run_reads_its_folder_the_system_and_what_it_is_given() {
        if !super::isolates() {
            eprintln!("note: no Landlock here, the isolation test skipped");
            return;
        }
        let dir = Workdir::new().unwrap();
        let other = Workdir::new().unwrap();
        std::fs::write(dir.file("own"), "own").unwrap();
        std::fs::write(other.file("secret"), "secret").unwrap();
        // A file in the home folder, gone again before anything is checked:
        // read when its folder is given, not when the home folder is. A
        // build with no home to write in (Nix, sbuild) checks the rest.
        let home = std::env::var_os("HOME").and_then(|home| {
            let folder = Path::new(&home).join(format!(".typeset-sandbox-test-{}", std::process::id()));
            let file = folder.join("secret");
            let made = std::fs::create_dir_all(&folder).and_then(|()| std::fs::write(&file, "home"));
            let read = [
                cat_run(&dir, &file, &[]),
                cat_run(&dir, &file, std::slice::from_ref(&folder)),
                cat_run(&dir, &file, &[PathBuf::from(&home)]),
            ];
            let _ = std::fs::remove_dir_all(&folder);
            if let Err(error) = made {
                eprintln!("note: no file could be made in the home folder ({error}), that check skipped");
                return None;
            }
            Some(read.map(|(outcome, text)| {
                assert_ne!(outcome, Outcome::NotStarted);
                text
            }))
        });
        if let Some([alone, given, whole_home]) = home {
            assert_eq!(alone, "", "a file in the home folder is read");
            assert_eq!(given, "home", "a folder in the home folder is given");
            assert_eq!(whole_home, "", "the home folder is never given");
        }
        assert_eq!(cat(&dir, Path::new("own"), &[]), "own");
        let program = super::which("cat").unwrap();
        assert!(!cat(&dir, &program, &[]).is_empty(), "the system's programs are read");
        // Unless it is a link into a store every run reads (NixOS, Guix).
        let hostname = Path::new("/etc/hostname");
        if hostname.canonicalize().is_ok_and(|path| path.starts_with("/etc")) {
            assert_eq!(cat(&dir, hostname, &[]), "");
        }
        assert_eq!(cat(&dir, Path::new("/proc/self/environ"), &[]), "");
        let secret = other.file("secret");
        assert_eq!(cat(&dir, &secret, &[]), "", "another run's folder is read");
        let name = other.path.file_name().unwrap().to_str().unwrap();
        assert_eq!(cat(&dir, &Path::new("..").join(name).join("secret"), &[]), "");
        // A link in the run's own folder leads nowhere it may not read: the
        // kernel checks the file the link names.
        std::os::unix::fs::symlink(&secret, dir.file("link")).unwrap();
        assert_eq!(cat(&dir, Path::new("link"), &[]), "", "a link leads out");
        assert_eq!(cat(&dir, &secret, std::slice::from_ref(&other.path)), "secret");
        assert_eq!(
            cat(&dir, &secret, &[std::env::temp_dir()]),
            "",
            "the temporary folder is never given"
        );
        let anything = super::run(
            &["cat", secret.to_str().unwrap()],
            &dir.path,
            Duration::from_secs(5),
            Some("out"),
            Reads::Anything,
        );
        assert_eq!(anything, Outcome::Exited(0));
        assert_eq!(std::fs::read_to_string(dir.file("out")).unwrap(), "secret");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_program_outside_the_system_reads_its_folder_only_when_it_is_tex_lives() {
        if !super::isolates() {
            eprintln!("note: no Landlock here, the isolation test skipped");
            return;
        }
        // A program in a folder of its own, its library in the lib folder
        // beside it, and a file of the user's beside the program.
        let dir = Workdir::new().unwrap();
        let prefix = dir
            .path
            .with_file_name(format!("typeset-prefix-test-{}", std::process::id()));
        let (bin, lib) = (prefix.join("bin"), prefix.join("lib"));
        let program = bin.join("prog");
        let made = (|| {
            use std::os::unix::fs::PermissionsExt;
            std::fs::create_dir_all(&bin)?;
            std::fs::create_dir_all(&lib)?;
            std::fs::write(lib.join("libprog"), "library")?;
            std::fs::write(bin.join("notes"), "notes")?;
            std::fs::write(&program, "#!/bin/sh\ncat \"$(dirname \"$0\")/$1\"\n")?;
            std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
        })();
        let read = |file: &str| {
            let argv = [program.to_str().unwrap(), file];
            let outcome = super::run(&argv, &dir.path, Duration::from_secs(5), Some("out"), Reads::Tex(&[]));
            let text = std::fs::read_to_string(dir.file("out")).unwrap_or_default();
            (outcome, text)
        };
        // In the temporary folder, without kpsewhich: the user's folder.
        let users = [read("notes"), read("../lib/libprog")];
        // With kpsewhich beside it: TeX Live's.
        let tex_lives = std::fs::write(bin.join("kpsewhich"), "").map(|()| [read("notes"), read("../lib/libprog")]);
        let _ = std::fs::remove_dir_all(&prefix);
        made.unwrap();
        let [(started, notes), (_, library)] = users;
        assert_ne!(started, Outcome::NotStarted);
        assert_eq!(notes, "", "a file beside a program in the user's folder is read");
        assert_eq!(library, "");
        let [(_, notes), (_, library)] = tex_lives.unwrap();
        assert_eq!(notes, "notes");
        assert_eq!(library, "library", "the program's libraries are not read");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_compiled_program_in_a_users_folder_reads_its_libraries_alone() {
        if !super::isolates() {
            eprintln!("note: no Landlock here, the isolation test skipped");
            return;
        }
        // The system's cat, copied into a prefix of the user's (as gs in a
        // conda environment), with a library beside its folder and a file
        // of the user's beside it.
        let Some(cat) = super::which("cat").and_then(|path| path.canonicalize().ok()) else {
            eprintln!("note: no cat here, the test skipped");
            return;
        };
        if !super::landlock::is_elf(&cat) {
            eprintln!("note: cat is no compiled program here, the test skipped");
            return;
        }
        let dir = Workdir::new().unwrap();
        let prefix = dir
            .path
            .with_file_name(format!("typeset-compiled-test-{}", std::process::id()));
        let (bin, lib) = (prefix.join("bin"), prefix.join("lib"));
        let program = bin.join(cat.file_name().unwrap());
        let made = (|| {
            std::fs::create_dir_all(&bin)?;
            std::fs::create_dir_all(&lib)?;
            std::fs::write(lib.join("libprog"), "library")?;
            std::fs::write(bin.join("notes"), "notes")?;
            std::fs::copy(&cat, &program).map(drop)
        })();
        let read = |file: &Path| {
            let argv = [program.to_str().unwrap(), file.to_str().unwrap()];
            let outcome = super::run(&argv, &dir.path, Duration::from_secs(5), Some("out"), Reads::Tex(&[]));
            (outcome, std::fs::read_to_string(dir.file("out")).unwrap_or_default())
        };
        let (library, notes) = (read(&lib.join("libprog")), read(&bin.join("notes")));
        let _ = std::fs::remove_dir_all(&prefix);
        made.unwrap();
        assert_eq!(
            library,
            (Outcome::Exited(0), "library".into()),
            "its libraries are not read"
        );
        assert_eq!(notes.1, "", "a file beside a program in the user's folder is read");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_tex_run_writes_only_in_its_folder() {
        if !super::isolates() {
            eprintln!("note: no Landlock here, the isolation test skipped");
            return;
        }
        let dir = Workdir::new().unwrap();
        let outside = dir
            .path
            .with_file_name(format!("typeset-outside-{}", std::process::id()));
        let touch = ["touch", "made", outside.to_str().unwrap()];
        let outcome = super::run(&touch, &dir.path, Duration::from_secs(5), None, Reads::Tex(&[]));
        let made_outside = outside.exists();
        let _ = std::fs::remove_file(&outside);
        assert!(!outcome.ok(), "{outcome}");
        assert!(dir.file("made").is_file());
        assert!(!made_outside, "a file is made outside the run's folder");
        // As a shell or Ghostscript does to throw output away.
        let null = ["sh", "-c", "echo x >/dev/null"];
        let outcome = super::run(&null, &dir.path, Duration::from_secs(5), None, Reads::Tex(&[]));
        assert_eq!(outcome, Outcome::Exited(0));
        // Nor a link in its own folder, which the renderer would follow.
        let link = ["ln", "-s", "/etc/passwd", "link"];
        let outcome = super::run(&link, &dir.path, Duration::from_secs(5), None, Reads::Tex(&[]));
        assert!(!outcome.ok(), "{outcome}");
        assert!(dir.file("link").symlink_metadata().is_err(), "a link is made");
        // Nor a named pipe in place of a file the renderer opens, which
        // would keep it waiting.
        let fifo = ["mkfifo", "p1.png"];
        let outcome = super::run(&fifo, &dir.path, Duration::from_secs(5), None, Reads::Tex(&[]));
        assert!(!outcome.ok(), "{outcome}");
        assert!(dir.file("p1.png").symlink_metadata().is_err(), "a named pipe is made");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_tex_run_opens_no_tcp_connection() {
        if super::landlock::abi() < 4 {
            eprintln!("note: Landlock here keeps no network (before Linux 6.7), the test skipped");
            return;
        }
        if !super::on_path("bash") {
            eprintln!("note: no bash here, the network test skipped");
            return;
        }
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = Workdir::new().unwrap();
        let connect = format!("echo x >/dev/tcp/127.0.0.1/{port}");
        let argv = ["bash", "-c", &connect];
        let refused = super::run(&argv, &dir.path, Duration::from_secs(5), None, Reads::Tex(&[]));
        let free = super::run(&argv, &dir.path, Duration::from_secs(5), None, Reads::Anything);
        assert!(!refused.ok(), "{refused}");
        assert_eq!(free, Outcome::Exited(0), "the test's own connection fails");
        // Only the free run's connection reached the listener.
        assert!(listener.accept().is_ok());
        assert!(listener.accept().is_err(), "a TeX run connected");
    }
}
