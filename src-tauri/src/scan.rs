//! Parallel folder scanner, ported from SquirrelDisk 2 (`src/scan/local.rs`).
//! On Windows a directory listing already carries the file sizes, so no file is opened.

use std::collections::VecDeque;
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

/// Online-only cloud folders (OneDrive, Dropbox...): listing them goes to the network.
#[cfg(windows)]
fn is_cloud_placeholder(md: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    md.file_attributes() & (0x1000 | 0x400000) != 0
}
#[cfg(not(windows))]
fn is_cloud_placeholder(_: &Metadata) -> bool {
    false
}

fn list_dir(path: &Path, ratio: f64, p: &Progress) -> Listing {
    let mut out = Listing::default();
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(_) => {
            p.errors.fetch_add(1, Relaxed);
            return out;
        }
    };
    let at_unix_root = path == Path::new("/");
    for entry in entries {
        let (entry, md) = match entry.and_then(|e| e.metadata().map(|md| (e, md))) {
            Ok(ok) => ok,
            Err(_) => {
                p.errors.fetch_add(1, Relaxed);
                continue;
            }
        };
        // Never follow links/junctions: they would double count or loop.
        if md.file_type().is_symlink() {
            continue;
        }
        let epath = entry.path();
        let mut name = entry.file_name().to_string_lossy().into_owned();
        if at_unix_root {
            name.insert(0, '/'); // the UI expects "/usr" below "(total)"
            if BANNED.contains(&name.as_str()) {
                continue;
            }
        }
        p.items.fetch_add(1, Relaxed);
        if md.is_dir() {
            if !is_cloud_placeholder(&md) {
                out.dirs.push((name, epath));
            }
        } else {
            let size = md.len();
            let so_far = p.bytes.fetch_add(size, Relaxed) + size;
            // Below the cut already, and the total can only grow.
            if (size as f64) < so_far as f64 * ratio {
                out.small += size;
            } else {
                out.files.push((name, size));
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
}
