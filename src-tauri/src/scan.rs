//! Parallel folder scanner, ported from SquirrelDisk 2 (`src/scan/local.rs`).
//! On Windows a directory listing already carries the file sizes, so no file is opened.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs::Metadata;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use tauri::Manager;

use crate::MyState;

#[derive(Clone, serde::Serialize)]
struct Payload {
    items: u64,
    total: u64,
    errors: u64,
}

/// What the UI reads: `children` must be sorted, biggest first.
#[derive(serde::Serialize)]
struct Item {
    name: String,
    data: u64,
    children: Vec<Item>,
}

struct Node {
    parent: usize,
    name: String,
    size: u64,
}

#[derive(Default)]
struct Progress {
    items: AtomicU64,
    bytes: AtomicU64,
    errors: AtomicU64,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct Listing {
    dirs: Vec<(String, PathBuf)>,
    files: Vec<(String, u64)>,
    /// Total of the files too small to ever be shown.
    small: u64,
}

struct Queue {
    pending: VecDeque<(usize, PathBuf)>,
    active: usize,
}

const BANNED: [&str; 7] = [
    "/dev", "/mnt", "/cdrom", "/proc", "/media", "/Volumes", "/System",
];

struct Entry {
    name: OsString,
    is_dir: bool,
    /// Online-only (iCloud, OneDrive, Dropbox...): listing such a folder goes to the network.
    online_only: bool,
    size: u64,
}

#[cfg(windows)]
fn is_online_only(md: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    md.file_attributes() & (0x1000 | 0x400000) != 0
}
#[cfg(target_os = "macos")]
fn is_online_only(md: &Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;
    md.st_flags() & bulk::SF_DATALESS != 0
}
#[cfg(not(any(windows, target_os = "macos")))]
fn is_online_only(_: &Metadata) -> bool {
    false
}

fn list_std(path: &Path, p: &Progress) -> std::io::Result<Vec<Entry>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(path)? {
        let (entry, md) = match entry.and_then(|e| e.metadata().map(|md| (e, md))) {
            Ok(ok) => ok,
            Err(_) => {
                p.errors.fetch_add(1, Relaxed);
                continue;
            }
        };
        // Never follow links/junctions: they would double count or loop.
        if !md.file_type().is_symlink() {
            out.push(Entry {
                name: entry.file_name(),
                is_dir: md.is_dir(),
                online_only: is_online_only(&md),
                size: md.len(),
            });
        }
    }
    Ok(out)
}

/// `getattrlistbulk` returns many entries per system call, instead of one `lstat` per file.
#[cfg(target_os = "macos")]
mod bulk {
    use super::{Entry, Path, Progress};
    use std::ffi::{CString, OsStr};
    use std::io::{Error, ErrorKind};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::sync::atomic::Ordering::Relaxed;

    pub const SF_DATALESS: u32 = 0x4000_0000;
    const ATTR_CMN_ERROR: u32 = 0x2000_0000;
    const VDIR: u32 = 2;
    const VLNK: u32 = 5;

    fn u32_at(b: &[u8], at: usize) -> Option<u32> {
        Some(u32::from_ne_bytes(b.get(at..at + 4)?.try_into().ok()?))
    }

    /// One record: length, returned attributes, then the ones that were returned, in order.
    /// Some(Err) is an entry the system could not read, None a record we cannot make sense of.
    fn parse(e: &[u8]) -> Option<Result<(Entry, u32), ()>> {
        let common = u32_at(e, 4)?;
        let file = u32_at(e, 16)?;
        let mut at = 24;
        let mut next = |present: bool| -> Option<u32> {
            if !present {
                return Some(0);
            }
            at += 4;
            u32_at(e, at - 4)
        };
        if next(common & ATTR_CMN_ERROR != 0)? != 0 {
            return Some(Err(()));
        }
        // The name is stored further on: an offset from this field, and a length with its NUL.
        let name_field = if common & ATTR_CMN_ERROR != 0 { 28 } else { 24 };
        let has_name = common & libc::ATTR_CMN_NAME != 0;
        if !has_name {
            return None;
        }
        let start = name_field + next(true)? as usize;
        let len = next(true)? as usize;
        let name = e.get(start..start.checked_add(len)?)?;
        let name = OsStr::from_bytes(name.split(|b| *b == 0).next()?).to_os_string();
        let kind = next(common & libc::ATTR_CMN_OBJTYPE != 0)?;
        let flags = next(common & libc::ATTR_CMN_FLAGS != 0)?;
        let has_size = file & libc::ATTR_FILE_DATALENGTH != 0;
        let (low, high) = (next(has_size)?, next(has_size)?);
        let entry = Entry {
            name,
            is_dir: kind == VDIR,
            online_only: flags & SF_DATALESS != 0,
            size: (u64::from(high) << 32) | u64::from(low),
        };
        Some(Ok((entry, kind)))
    }

    pub fn list(path: &Path, p: &Progress) -> std::io::Result<Vec<Entry>> {
        let path = CString::new(path.as_os_str().as_bytes())?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
        let fd = unsafe { libc::open(path.as_ptr(), flags) };
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut wanted = libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: libc::ATTR_CMN_RETURNED_ATTRS
                | ATTR_CMN_ERROR
                | libc::ATTR_CMN_NAME
                | libc::ATTR_CMN_OBJTYPE
                | libc::ATTR_CMN_FLAGS,
            volattr: 0,
            dirattr: 0,
            fileattr: libc::ATTR_FILE_DATALENGTH,
            forkattr: 0,
        };
        // u64s, as the records must be aligned
        let mut buf = vec![0u64; 16 * 1024];
        let mut out = Vec::new();
        let mut errors = 0;
        loop {
            let n = unsafe {
                libc::getattrlistbulk(
                    fd.as_raw_fd(),
                    &mut wanted as *mut _ as *mut libc::c_void,
                    buf.as_mut_ptr() as *mut libc::c_void,
                    buf.len() * 8,
                    0,
                )
            };
            if n < 0 {
                return Err(Error::last_os_error());
            }
            if n == 0 {
                p.errors.fetch_add(errors, Relaxed);
                return Ok(out);
            }
            let bytes: &[u8] =
                unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, buf.len() * 8) };
            let mut at = 0;
            for _ in 0..n {
                let record = u32_at(bytes, at)
                    .and_then(|len| bytes.get(at..at + len as usize))
                    .ok_or(ErrorKind::InvalidData)?;
                match parse(record).ok_or(ErrorKind::InvalidData)? {
                    Ok((_, VLNK)) => {}
                    Ok((entry, _)) => out.push(entry),
                    Err(()) => errors += 1,
                }
                at += record.len();
            }
        }
    }
}

fn list(path: &Path, p: &Progress) -> std::io::Result<Vec<Entry>> {
    // Not every file system can list in bulk.
    #[cfg(target_os = "macos")]
    if let Ok(entries) = bulk::list(path, p) {
        return Ok(entries);
    }
    list_std(path, p)
}

fn list_dir(path: &Path, ratio: f64, p: &Progress) -> Listing {
    let mut out = Listing::default();
    let entries = match list(path, p) {
        Ok(entries) => entries,
        Err(_) => {
            p.errors.fetch_add(1, Relaxed);
            return out;
        }
    };
    let at_unix_root = path == Path::new("/");
    for entry in entries {
        let mut name = entry.name.to_string_lossy().into_owned();
        if at_unix_root {
            name.insert(0, '/'); // the UI expects "/usr" below "(total)"
            if BANNED.contains(&name.as_str()) {
                continue;
            }
        }
        p.items.fetch_add(1, Relaxed);
        if entry.is_dir {
            if !entry.online_only {
                out.dirs.push((name, path.join(entry.name)));
            }
        } else {
            let so_far = p.bytes.fetch_add(entry.size, Relaxed) + entry.size;
            // Below the cut already, and the total can only grow.
            if (entry.size as f64) < so_far as f64 * ratio {
                out.small += entry.size;
            } else {
                out.files.push((name, entry.size));
            }
        }
    }
    out
}

fn worker(ratio: f64, p: &Progress, nodes: &Mutex<Vec<Node>>, queue: &Mutex<Queue>, cv: &Condvar) {
    loop {
        let (id, path) = {
            let mut q = queue.lock().unwrap();
            loop {
                if p.cancel.load(Relaxed) {
                    cv.notify_all();
                    return;
                }
                if let Some(job) = q.pending.pop_front() {
                    q.active += 1;
                    break job;
                }
                if q.active == 0 {
                    cv.notify_all();
                    return;
                }
                q = cv.wait(q).unwrap();
            }
        };
        // A bug in one directory must never hang the whole scan.
        let listing = catch_unwind(AssertUnwindSafe(|| list_dir(&path, ratio, p)))
            .unwrap_or_else(|_| {
                p.errors.fetch_add(1, Relaxed);
                Listing::default()
            });
        let mut jobs = Vec::with_capacity(listing.dirs.len());
        {
            let mut nodes = nodes.lock().unwrap();
            nodes[id].size += listing.small;
            for (name, size) in listing.files {
                nodes.push(Node { parent: id, name, size });
            }
            for (name, path) in listing.dirs {
                jobs.push((nodes.len(), path));
                nodes.push(Node { parent: id, name, size: 0 });
            }
        }
        let mut q = queue.lock().unwrap();
        q.pending.extend(jobs);
        q.active -= 1;
        drop(q);
        cv.notify_all();
    }
}

/// Adds the sizes up and drops whatever is below `ratio` of the total.
fn build(mut nodes: Vec<Node>, ratio: f64) -> Item {
    // A parent always comes before its children, so backwards is bottom-up.
    for i in (1..nodes.len()).rev() {
        let (parent, size) = (nodes[i].parent, nodes[i].size);
        nodes[parent].size += size;
    }
    let min = nodes[0].size as f64 * ratio;
    let mut children: Vec<Vec<Item>> = nodes.iter().map(|_| Vec::new()).collect();
    while let (Some(node), Some(mut items)) = (nodes.pop(), children.pop()) {
        items.sort_by(|a, b| b.data.cmp(&a.data));
        let item = Item { name: node.name, data: node.size, children: items };
        if nodes.is_empty() {
            return item;
        }
        if item.data as f64 >= min {
            children[node.parent].push(item);
        }
    }
    unreachable!("the root is always there")
}

/// Scans `path`. Blocks; None when cancelled.
fn run(path: &str, ratio: f64, p: &Progress) -> Option<Item> {
    let name = if path == "/" { "(total)" } else { path };
    let nodes = Mutex::new(vec![Node { parent: 0, name: name.into(), size: 0 }]);
    let queue = Mutex::new(Queue { pending: VecDeque::from([(0, path.into())]), active: 0 });
    let cv = Condvar::new();
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).clamp(4, 8);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| worker(ratio, p, &nodes, &queue, &cv));
        }
    });
    if p.cancel.load(Relaxed) {
        return None;
    }
    Some(build(nodes.into_inner().unwrap(), ratio))
}

// Start scan
pub fn start(
    app_handle: tauri::AppHandle,
    state: tauri::State<'_, MyState>,
    path: String,
    ratio: String,
) -> Result<(), ()> {
    println!("Start Scanning {}", path);
    let ratio: f64 = ratio.parse().map_err(|_| ())?;
    let progress = Arc::new(Progress::default());
    if let Some(previous) = state.0.lock().unwrap().replace(progress.cancel.clone()) {
        previous.store(true, Relaxed);
    }

    let done = Arc::new(AtomicBool::new(false));
    let (app, p, finished) = (app_handle.clone(), progress.clone(), done.clone());
    std::thread::spawn(move || {
        while !finished.load(Relaxed) && !p.cancel.load(Relaxed) {
            let payload = Payload {
                items: p.items.load(Relaxed),
                total: p.bytes.load(Relaxed),
                errors: p.errors.load(Relaxed),
            };
            app.emit_all("scan_status", payload).ok();
            std::thread::sleep(Duration::from_millis(100));
        }
    });
    std::thread::spawn(move || {
        let tree = run(&path, ratio, &progress);
        done.store(true, Relaxed);
        if let Some(Ok(tree)) = tree.map(|t| serde_json::to_string(&t)) {
            app_handle.emit_all("scan_completed", format!(r#"{{"tree":{tree}}}"#)).ok();
        }
    });
    Ok(())
}

pub fn stop(state: tauri::State<'_, MyState>) {
    if let Some(cancel) = state.0.lock().unwrap().take() {
        cancel.store(true, Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scans_sorts_and_prunes() {
        let base = std::env::temp_dir().join(format!("sqd-test-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("a/b")).unwrap();
        std::fs::write(base.join("small.bin"), vec![1u8; 1_000]).unwrap();
        std::fs::write(base.join("a/mid.bin"), vec![1u8; 50_000]).unwrap();
        std::fs::write(base.join("a/b/big.bin"), vec![1u8; 200_000]).unwrap();
        let path = base.to_str().unwrap();

        let full = run(path, 0.0, &Progress::default()).unwrap();
        let pruned = run(path, 0.1, &Progress::default()).unwrap();
        let cancelled = Progress::default();
        cancelled.cancel.store(true, Relaxed);
        let stopped = run(path, 0.0, &cancelled);
        std::fs::remove_dir_all(&base).unwrap();

        let names = |i: &Item| i.children.iter().map(|c| c.name.clone()).collect::<Vec<_>>();
        assert_eq!((full.name.as_str(), full.data), (path, 251_000));
        assert_eq!(names(&full), ["a", "small.bin"]);
        assert_eq!(names(&full.children[0]), ["b", "mid.bin"]);
        // What is dropped from the list still counts in the folder sizes.
        assert_eq!((names(&pruned), pruned.data), (vec!["a".to_string()], 251_000));
        assert!(stopped.is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn bulk_listing_matches_std() {
        let base = std::env::temp_dir().join(format!("sqd-test-bulk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("dir")).unwrap();
        // enough entries to need several system calls
        for i in 0..3000 {
            std::fs::write(base.join(format!("\u{e9}\u{1f43f} file {i}")), vec![1u8; i]).unwrap();
        }
        let sparse = std::fs::File::create(base.join("over 4 GB")).unwrap();
        sparse.set_len(5_000_000_000).unwrap();
        std::os::unix::fs::symlink(&base, base.join("loop")).unwrap();

        let sorted = |entries: std::io::Result<Vec<Entry>>| {
            let mut v: Vec<_> = entries
                .unwrap()
                .into_iter()
                // a directory's own size is not used
                .map(|e| (e.name, e.is_dir, e.online_only, if e.is_dir { 0 } else { e.size }))
                .collect();
            v.sort();
            v
        };
        let p = Progress::default();
        let bulk = sorted(bulk::list(&base, &p));
        let std = sorted(list_std(&base, &p));
        let system = (sorted(bulk::list(Path::new("/usr/bin"), &p)), sorted(list_std(Path::new("/usr/bin"), &p)));
        std::fs::remove_dir_all(&base).unwrap();

        assert_eq!(bulk.len(), 3002);
        assert_eq!(bulk, std);
        assert_eq!(system.0, system.1);
    }
}
