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
