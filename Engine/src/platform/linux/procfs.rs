//! What Linux tells through `/proc`: which processes carry a tree's mark,
//! when the machine started, when a process started, and the file this
//! program runs from.

use std::io;
use std::path::PathBuf;

use crate::platform::{hand_on, FileIdentity, Handed};

/// Every live process whose environment holds `entry` (`NAME=value`) —
/// readable in `/proc/<pid>/environ` for this user's own processes — never
/// this process itself.
pub(in crate::platform) fn tree_members(entry: &str) -> Vec<libc::pid_t> {
    let me = std::process::id() as libc::pid_t;
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<libc::pid_t>().ok())
        .filter(|pid| *pid != me && *pid > 0)
        .filter(|pid| {
            std::fs::read(format!("/proc/{pid}/environ")).is_ok_and(|environ| {
                environ
                    .split(|byte| *byte == 0)
                    .any(|held| held == entry.as_bytes())
            })
        })
        .collect()
}

/// The processes of process group `group`, read from `/proc` (a process's
/// group is field 5 of its `stat`, counted after the parenthesised name,
/// which may hold spaces itself).
pub(super) fn group_members(group: libc::pid_t) -> Vec<libc::pid_t> {
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse::<libc::pid_t>().ok())
        .filter(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| {
                    let rest = &stat[stat.rfind(')')? + 2..];
                    rest.split_whitespace().nth(2)?.parse::<libc::pid_t>().ok()
                })
                == Some(group)
        })
        .collect()
}

/// The machine's unique boot identifier (`/proc/sys/kernel/random/boot_id`),
/// immune to NTP clock steps during the same boot.
pub fn boot_id() -> Option<String> {
    let raw = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id = raw.trim();
    (!id.is_empty()).then(|| id.to_string())
}

fn parent_of(pid: u32) -> Option<u32> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &stat[stat.rfind(')')? + 2..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// This process and its ancestors must never be force-stopped: `abyss -migrate`
/// can itself be started from an Abyssal shell or session.
fn protected_ancestors() -> std::collections::HashSet<u32> {
    let mut protected = std::collections::HashSet::new();
    let mut current = std::process::id();
    for _ in 0..64 {
        let Some(parent) = parent_of(current) else {
            break;
        };
        if parent <= 1 || parent == current || !protected.insert(parent) {
            break;
        }
        current = parent;
    }
    protected
}

/// `rune` or `abyss` when `pid` is one of the two product executables.
fn app_kind(pid: u32) -> Option<&'static str> {
    let mut names = Vec::new();
    if let Ok(exe) = std::fs::read_link(format!("/proc/{pid}/exe")) {
        names.push(exe);
    }
    if let Ok(raw) = std::fs::read(format!("/proc/{pid}/cmdline")) {
        if let Some(first) = raw.split(|byte| *byte == 0).next() {
            if !first.is_empty() {
                names.push(PathBuf::from(String::from_utf8_lossy(first).into_owned()));
            }
        }
    }
    if let Ok(comm) = std::fs::read_to_string(format!("/proc/{pid}/comm")) {
        names.push(PathBuf::from(comm.trim()));
    }
    for name in names {
        let cleaned = name
            .to_string_lossy()
            .trim_end_matches(" (deleted)")
            .to_ascii_lowercase();
        let base = std::path::Path::new(&cleaned)
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or(&cleaned);
        let stem = base.strip_suffix(".exe").unwrap_or(base);
        if stem == "rune" {
            return Some("rune");
        }
        if stem == "abyss" {
            return Some("abyss");
        }
    }
    None
}

fn env_path(environ: &[u8], key: &str) -> Option<PathBuf> {
    let prefix = format!("{key}=");
    environ.split(|byte| *byte == 0).find_map(|entry| {
        let entry = std::str::from_utf8(entry).ok()?;
        let value = entry.strip_prefix(&prefix)?;
        (!value.is_empty()).then(|| PathBuf::from(value))
    })
}

/// The home directory a live `rune`/`abyss` process uses, resolved the same
/// way the binaries resolve it, so force-stop only targets the home whose
/// locks are busy and never unrelated sessions in another home.
fn app_process_home(pid: u32) -> Option<PathBuf> {
    let kind = app_kind(pid)?;
    let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    let home = env_path(&environ, "HOME");
    let rune_home = env_path(&environ, "RUNE_HOME");
    let abyssal_home = env_path(&environ, "ABYSSAL_HOME");
    let raw = if kind == "rune" {
        rune_home.or_else(|| home.map(|base| base.join(".rune")))?
    } else if let Some(home) = abyssal_home {
        home
    } else if let Some(candidate) = rune_home {
        let looks_abyssal = candidate.join(".atoryn-abyssal-owner.json").exists()
            || candidate.join("abyssal.db").exists()
            || candidate.join("abyssal.toml").exists();
        let looks_legacy =
            candidate.join("rune.db").exists() || candidate.join("rune.toml").exists();
        if looks_abyssal || !looks_legacy {
            candidate
        } else {
            home.map(|base| base.join(".atoryn").join("abyssal"))?
        }
    } else {
        home.map(|base| base.join(".atoryn").join("abyssal"))?
    };
    Some(crate::jail::canonical_spelling(&raw))
}

/// PIDs holding one of the given lock files, plus live `rune`/`abyss`
/// processes (windows and hosts) using the same home. Killing only the host
/// lets a live window reconnect and spawn a replacement host immediately, so
/// the force-stop targets the whole app-side owner set.
pub fn lock_holder_pids(paths: &[std::path::PathBuf]) -> Vec<u32> {
    use std::os::unix::fs::MetadataExt;
    let me = std::process::id();
    let protected = protected_ancestors();
    let mut wanted = std::collections::HashSet::new();
    let mut homes = std::collections::HashSet::new();
    for path in paths {
        if let Some(home) = path.parent().and_then(std::path::Path::parent) {
            homes.insert(crate::jail::canonical_spelling(home));
        }
        if let Ok(meta) = std::fs::metadata(path) {
            let dev = meta.dev();
            let major = libc::major(dev);
            let minor = libc::minor(dev);
            wanted.insert(format!("{:02x}:{:02x}:{}", major, minor, meta.ino()));
        }
    }
    let mut pids = Vec::new();
    if !wanted.is_empty() {
        if let Ok(raw) = std::fs::read_to_string("/proc/locks") {
            for line in raw.lines() {
                let fields: Vec<&str> = line.split_whitespace().collect();
                if fields.len() < 6 {
                    continue;
                }
                // `1: FLOCK ADVISORY WRITE <pid> <major>:<minor>:<inode> <start> <end>`
                if !matches!(fields.get(1), Some(&"FLOCK" | &"POSIX")) {
                    continue;
                }
                if !wanted.contains(fields[5]) {
                    continue;
                }
                if let Ok(pid) = fields[4].parse::<u32>() {
                    if !protected.contains(&pid) {
                        pids.push(pid);
                    }
                }
            }
        }
    }
    if !homes.is_empty() {
        if let Ok(entries) = std::fs::read_dir("/proc") {
            for entry in entries.flatten() {
                let Some(pid) = entry
                    .file_name()
                    .to_str()
                    .and_then(|s| s.parse::<u32>().ok())
                else {
                    continue;
                };
                if pid <= 1 || pid == me || protected.contains(&pid) {
                    continue;
                }
                if app_process_home(pid).is_some_and(|home| homes.contains(&home)) {
                    pids.push(pid);
                }
            }
        }
    }
    pids.sort_unstable();
    pids.dedup();
    pids
}

#[cfg(test)]
mod lock_tests {
    use super::lock_holder_pids;

    #[test]
    fn proc_locks_reports_the_pid_holding_a_flock() {
        let dir = std::env::temp_dir().join(format!(
            "abyss-proc-lock-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.lock");
        let lock = crate::lock::exclusive(&path, crate::lock::Wait::No).unwrap();
        let pids = lock_holder_pids(std::slice::from_ref(&path));
        assert!(
            pids.contains(&std::process::id()),
            "held flock must report this pid: {pids:?}"
        );
        drop(lock);
        let after = lock_holder_pids(std::slice::from_ref(&path));
        assert!(
            !after.contains(&std::process::id()),
            "released flock must disappear: {after:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn force_stop_terminates_child_holding_a_lock_file() {
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "abyss-proc-kill-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session_9.lock");
        std::fs::write(&path, b"").unwrap();
        let mut child = std::process::Command::new("python3")
            .arg("-c")
            .arg("import fcntl,sys,time; f=open(sys.argv[1],'w'); fcntl.flock(f, fcntl.LOCK_EX); time.sleep(30)")
            .arg(&path)
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut held = Vec::new();
        while std::time::Instant::now() < deadline {
            held = lock_holder_pids(std::slice::from_ref(&path));
            if !held.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!held.is_empty(), "child should hold the lock");
        crate::platform::terminate_process_pids(&[child.id()], 500);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(
            lock_holder_pids(std::slice::from_ref(&path)).is_empty(),
            "lock released after force stop"
        );
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn force_stop_also_targets_the_parent_app_that_respawns_the_host() {
        let dash = ["/usr/bin/dash", "/bin/dash"]
            .into_iter()
            .find(|path| std::path::Path::new(path).is_file());
        let Some(dash) = dash else { return };
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let root = std::env::temp_dir().join(format!(
            "abyss-proc-respawn-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        let home = root.join(".rune");
        std::fs::create_dir_all(home.join("run")).unwrap();
        let rune = root.join("rune");
        std::fs::copy(dash, &rune).unwrap();
        let lock_path = home.join("run/session_9.Host.lock");
        std::fs::write(&lock_path, b"").unwrap();
        let script = "while :; do python3 -c 'import fcntl,sys,time; f=open(sys.argv[1],\"a\"); fcntl.flock(f, fcntl.LOCK_EX); time.sleep(30)' \"$1\" & wait $!; done";
        let mut parent = {
            let mut attempt = 0;
            loop {
                match std::process::Command::new(&rune)
                    .arg("-c")
                    .arg(script)
                    .arg("rune")
                    .arg(&lock_path)
                    .env("HOME", &root)
                    .env_remove("RUNE_HOME")
                    .env_remove("ABYSSAL_HOME")
                    .spawn()
                {
                    Ok(child) => break child,
                    Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) && attempt < 20 => {
                        attempt += 1;
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(error) => panic!("spawn test rune parent: {error}"),
                }
            }
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut pids = Vec::new();
        while std::time::Instant::now() < deadline {
            pids = lock_holder_pids(std::slice::from_ref(&lock_path));
            if pids.contains(&parent.id()) && pids.len() >= 2 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            pids.contains(&parent.id()),
            "live rune window must be included: {pids:?}"
        );
        let child_pid = pids
            .iter()
            .copied()
            .find(|pid| *pid != parent.id() && *pid != std::process::id())
            .expect("host child pid");
        // Reproduce the reported bug: killing only the host lets the window
        // respawn it and keep the lock held.
        crate::platform::terminate_process_pids(&[child_pid], 500);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut respawned = Vec::new();
        while std::time::Instant::now() < deadline {
            respawned = lock_holder_pids(std::slice::from_ref(&lock_path));
            if respawned
                .iter()
                .any(|pid| *pid != parent.id() && *pid != child_pid)
                && respawned.contains(&parent.id())
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            respawned.contains(&parent.id())
                && respawned
                    .iter()
                    .any(|pid| *pid != parent.id() && *pid != child_pid),
            "parent should respawn a replacement host: {respawned:?}"
        );
        crate::platform::terminate_process_pids(&respawned, 500);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if lock_holder_pids(std::slice::from_ref(&lock_path)).is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(
            lock_holder_pids(std::slice::from_ref(&lock_path)).is_empty(),
            "window and host are both gone, so the lock cannot respawn"
        );
        let _ = parent.wait();
        let _ = std::fs::remove_dir_all(&root);
    }
}

/// Current resident set size (RSS) of this process in bytes (`/proc/self/statm`).
pub fn process_rss_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    (page_size > 0).then(|| pages.saturating_mul(page_size as u64))
}

/// Return free glibc arena pages back to the OS (`malloc_trim(0)`).
/// No-op on musl (whose allocator already releases free pages promptly).
pub fn trim_heap() {
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::malloc_trim(0);
    }
}

/// Lightweight handle tracking a workspace directory via `O_PATH | O_DIRECTORY | O_CLOEXEC`
/// so a live rename (`mv a/b/c a/b/e`) is reported immediately through `/proc/self/fd`.
pub struct WorkspaceHandle {
    original: std::path::PathBuf,
    fd: Option<std::fs::File>,
}

impl WorkspaceHandle {
    pub fn open(path: &std::path::Path) -> Self {
        use std::os::unix::fs::OpenOptionsExt;
        let original = crate::platform::canonical(path).unwrap_or_else(|_| path.to_path_buf());
        let fd = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(&original)
            .ok();
        Self { original, fd }
    }

    pub fn original(&self) -> &std::path::Path {
        &self.original
    }

    pub fn check(&self) -> crate::platform::WorkspaceState {
        use std::os::fd::AsRawFd;
        let Some(fd) = &self.fd else {
            return if self.original.is_dir() {
                crate::platform::WorkspaceState::Same
            } else {
                crate::platform::WorkspaceState::Missing
            };
        };
        let link = format!("/proc/self/fd/{}", fd.as_raw_fd());
        let Ok(target) = std::fs::read_link(link) else {
            return crate::platform::WorkspaceState::Missing;
        };
        let raw = target.to_string_lossy();
        if raw.ends_with(" (deleted)") {
            return crate::platform::WorkspaceState::Missing;
        }
        if target == self.original {
            crate::platform::WorkspaceState::Same
        } else {
            crate::platform::WorkspaceState::Moved(target)
        }
    }
}

/// When this machine started: nothing a process of an earlier boot left can
/// still be in use. `None` when the system does not say.
pub fn boot_time() -> Option<std::time::SystemTime> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let secs: u64 = stat
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    Some(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
}

/// When process `pid` began, in the kernel's ticks since boot (`/proc/<pid>/stat`
/// field 22): with the pid, the process's identity — a number the kernel hands
/// out again later never comes back with the same start. `None` once it is
/// gone.
pub fn process_started(pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name is in parentheses and may hold spaces and parentheses
    // itself: the fields are counted from the last `)`, where field 3 begins.
    let rest = &stat[stat.rfind(')')? + 2..];
    rest.split_whitespace().nth(19)?.parse().ok()
}

/// A descriptor on the program this process runs, open across `exec`: the
/// way back to this build for a successor that cannot take the home over —
/// still there once a release has replaced the file it was started from, and
/// on any machine, with no copy of the program kept anywhere. Started
/// through a loader, the program is the file opened as it started — the
/// kernel's `exe` is the loader then ([`super::started`]).
pub fn own_program() -> io::Result<Handed> {
    match super::started::through() {
        Some(through) => match &through.file {
            Some(file) => hand_on(file.try_clone()?),
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "this program's file was replaced before it could be opened",
            )),
        },
        None => hand_on(std::fs::File::open("/proc/self/exe")?),
    }
}

/// The path that runs the program `handed` holds ([`own_program`]), when it
/// is one: a regular file this user may execute.
pub fn program_at(handed: Handed) -> io::Result<PathBuf> {
    let fd = handed.0;
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if fd < 0 || unsafe { libc::fstat(fd, &mut stat) } != 0 {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no previous program was handed on",
        ));
    }
    if stat.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "what was handed on is not a program",
        ));
    }
    Ok(PathBuf::from(format!("/proc/self/fd/{fd}")))
}

/// The file this process was started from, whatever is installed at its
/// path now — compared with [`FileIdentity::of_path`] of the installed path,
/// it tells that a release replaced it.
pub fn running_program() -> io::Result<FileIdentity> {
    match super::started::through() {
        Some(through) => Ok(through.identity),
        None => FileIdentity::of_path(std::path::Path::new("/proc/self/exe")),
    }
}

/// The path this process's program is installed at — where a release puts
/// the next build — as the kernel names it, without the " (deleted)" it
/// gains once that file was replaced.
pub fn installed_program() -> io::Result<PathBuf> {
    if let Some(through) = super::started::through() {
        return Ok(through.program.clone());
    }
    let exe = std::env::current_exe()?;
    Ok(PathBuf::from(
        exe.as_os_str()
            .to_string_lossy()
            .trim_end_matches(" (deleted)"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{spawn_detached, terminate_group, terminate_tree, Launch, TREE_VAR};

    #[test]
    fn the_running_program_is_the_installed_one_until_replaced() {
        let running = running_program().unwrap();
        let installed = installed_program().unwrap();
        assert_eq!(FileIdentity::of_path(&installed).unwrap(), running);
    }

    #[test]
    fn a_tree_is_stopped_whole_even_what_left_its_group() {
        let dir = std::env::temp_dir().join(format!("abyss-tree-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let escaped_file = dir.join("escaped");
        let alive = |pid: i32| {
            std::fs::read_to_string(format!("/proc/{pid}/stat"))
                .ok()
                .and_then(|stat| stat[stat.rfind(')')? + 2..].chars().next())
                .is_some_and(|state| state != 'Z')
        };
        let run = |mark: &str| {
            let script = format!(
                "setsid sleep 300 & echo $! > {}; sleep 300",
                escaped_file.display()
            );
            let log = std::fs::File::create(dir.join("log")).unwrap();
            let child = spawn_detached(
                &Launch::new("/bin/bash")
                    .args(["-c", &script])
                    .env(TREE_VAR, mark),
                log,
            )
            .unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let escaped = loop {
                if let Some(pid) = std::fs::read_to_string(&escaped_file)
                    .ok()
                    .and_then(|t| t.trim().parse::<i32>().ok())
                {
                    let detached = std::fs::read_to_string(format!("/proc/{pid}/stat"))
                        .ok()
                        .is_some_and(|stat| {
                            let Some(end) = stat.rfind(')') else {
                                return false;
                            };
                            let fields: Vec<_> = stat[end + 2..].split_whitespace().collect();
                            fields.get(2).and_then(|v| v.parse::<i32>().ok()) == Some(pid)
                                && fields.get(3).and_then(|v| v.parse::<i32>().ok()) == Some(pid)
                        });
                    if detached {
                        break pid;
                    }
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "setsid did not detach the child"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            };
            let _ = std::fs::remove_file(&escaped_file);
            (child, escaped)
        };
        let bystander = std::process::Command::new("/bin/sleep")
            .arg("300")
            .env(TREE_VAR, "someone-else")
            .spawn()
            .unwrap();

        // The group signal alone: the escaped process lives on.
        let mark = crate::platform::new_tree_mark();
        let (mut child, escaped) = run(&mark);
        terminate_group(child.id(), 200);
        let _ = child.wait();
        assert!(alive(escaped), "setsid really left the group");
        terminate_tree(0, Some(&mark), 500);
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!alive(escaped), "the mark reached what the group did not");

        // The tree: both at once.
        let mark = crate::platform::new_tree_mark();
        let (mut child, escaped) = run(&mark);
        terminate_tree(child.id(), Some(&mark), 500);
        let _ = child.wait();
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!alive(escaped));

        let mut bystander = bystander;
        assert!(
            bystander.try_wait().unwrap().is_none(),
            "another tree is never touched"
        );
        let _ = bystander.kill();
        let _ = bystander.wait();
        assert_ne!(
            crate::platform::new_tree_mark(),
            crate::platform::new_tree_mark()
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
