//! Background inventory loading for the Choose folders page. Folders first on both
//! sides, then file names, each in its own thread, sent to the app in batches. Nothing
//! here touches GTK; stopping kills the rclone processes.

use std::io::{BufRead, BufReader, Read};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gdrive_sync_core::config::{AppConfig, Job};
use gdrive_sync_core::inventory::{
    is_not_found, listing_failure, parse_lsf_fields, parse_lsjson_dirs, remote_dirs_command,
    remote_files_command, walk_local, CsvRecords, Phase, Side,
};

use crate::app::AppMsg;

#[derive(Debug, Clone)]
pub struct FileItem {
    pub path: String,
    pub size: u64,
    pub native_doc: bool,
}

#[derive(Debug)]
pub enum InvEvent {
    Dirs(Side, Vec<String>),
    Files(Side, Vec<FileItem>),
    /// A folder that could not be read (relative path, plain reason).
    FolderError(String, String),
    Phase(Side, bool, Phase),
}

const BATCH: usize = 2000;
const BATCH_TIME: Duration = Duration::from_millis(250);

/// A running inventory. Dropping it stops the work.
pub struct Loader {
    stop: Arc<AtomicBool>,
    children: Arc<Mutex<Vec<Child>>>,
}

impl Drop for Loader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Ok(mut v) = self.children.lock() {
            for c in v.iter_mut() {
                let _ = c.kill();
            }
        }
    }
}

type Emit = Arc<dyn Fn(InvEvent) + Send + Sync>;

impl Loader {
    pub fn start(cfg: &AppConfig, job: &Job, generation: u64, tx: relm4::Sender<AppMsg>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let children: Arc<Mutex<Vec<Child>>> = Arc::default();
        let id = job.id.clone();
        let emit: Emit = {
            let stop = stop.clone();
            Arc::new(move |ev| {
                if !stop.load(Ordering::SeqCst) {
                    tx.emit(AppMsg::Inventory(id.clone(), generation, ev));
                }
            })
        };
        {
            let (cfg, job, stop, children, emit) = (
                cfg.clone(),
                job.clone(),
                stop.clone(),
                children.clone(),
                emit.clone(),
            );
            std::thread::spawn(move || remote(&cfg, &job, &stop, &children, &emit));
        }
        {
            let (root, stop, emit) = (job.local_path.clone(), stop.clone(), emit.clone());
            std::thread::spawn(move || local(&root, &stop, &emit));
        }
        Loader { stop, children }
    }
}

fn spawn(
    cmd: &mut std::process::Command,
    children: &Mutex<Vec<Child>>,
) -> Option<(std::process::ChildStdout, std::process::ChildStderr, usize)> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let out = child.stdout.take()?;
    let err = child.stderr.take()?;
    let mut v = children.lock().ok()?;
    v.push(child);
    Some((out, err, v.len() - 1))
}

/// Wait for a child without holding the lock, so stopping can kill it meanwhile.
fn wait(children: &Mutex<Vec<Child>>, idx: usize) -> bool {
    loop {
        let status = match children.lock() {
            Ok(mut v) => match v.get_mut(idx).map(|c| c.try_wait()) {
                Some(Ok(Some(s))) => Some(s.success()),
                Some(Ok(None)) => None,
                _ => Some(false),
            },
            Err(_) => Some(false),
        };
        if let Some(ok) = status {
            return ok;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn read_stderr(mut err: std::process::ChildStderr) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    })
}

fn remote(
    cfg: &AppConfig,
    job: &Job,
    stop: &AtomicBool,
    children: &Mutex<Vec<Child>>,
    emit: &Emit,
) {
    let fail =
        |files: bool, msg: String| emit(InvEvent::Phase(Side::Remote, files, Phase::Failed(msg)));
    emit(InvEvent::Phase(Side::Remote, false, Phase::Loading));
    let Some((mut out, err, idx)) = spawn(&mut remote_dirs_command(cfg, job), children) else {
        fail(false, "rclone could not be started.".into());
        fail(true, "rclone could not be started.".into());
        return;
    };
    let err = read_stderr(err);
    let mut json = String::new();
    let _ = out.read_to_string(&mut json);
    let ok = wait(children, idx);
    let stderr = err.join().unwrap_or_default();
    if stop.load(Ordering::SeqCst) {
        return;
    }
    if !ok {
        if is_not_found(&stderr) {
            emit(InvEvent::Phase(Side::Remote, false, Phase::Missing));
            emit(InvEvent::Phase(Side::Remote, true, Phase::Missing));
        } else {
            eprintln!("inventory: listing Drive folders failed: {}", stderr.trim());
            fail(false, listing_failure(&stderr));
            fail(true, listing_failure(&stderr));
        }
        return;
    }
    match parse_lsjson_dirs(&json) {
        Ok(dirs) => {
            for chunk in dirs.chunks(BATCH) {
                emit(InvEvent::Dirs(Side::Remote, chunk.to_vec()));
            }
            emit(InvEvent::Phase(Side::Remote, false, Phase::Done));
        }
        Err(e) => {
            eprintln!("inventory: {e}");
            fail(false, "Try again, or open View Log for details.".into());
            fail(true, "Try again, or open View Log for details.".into());
            return;
        }
    }

    emit(InvEvent::Phase(Side::Remote, true, Phase::Loading));
    let Some((out, err, idx)) = spawn(&mut remote_files_command(cfg, job), children) else {
        fail(true, "rclone could not be started.".into());
        return;
    };
    let err = read_stderr(err);
    let mut csv = CsvRecords::default();
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let mut last = Instant::now();
    for line in BufReader::new(out).lines() {
        let Ok(line) = line else { break };
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let Some(fields) = csv.push_line(&line) else {
            continue;
        };
        let Some(e) = parse_lsf_fields(&fields) else {
            continue;
        };
        if e.is_dir {
            dirs.push(e.path);
        } else {
            files.push(FileItem {
                path: e.path,
                size: e.size.max(0) as u64,
                native_doc: e.native_doc,
            });
        }
        if files.len() + dirs.len() >= BATCH || last.elapsed() >= BATCH_TIME {
            if !dirs.is_empty() {
                emit(InvEvent::Dirs(Side::Remote, std::mem::take(&mut dirs)));
            }
            emit(InvEvent::Files(Side::Remote, std::mem::take(&mut files)));
            last = Instant::now();
        }
    }
    if !dirs.is_empty() {
        emit(InvEvent::Dirs(Side::Remote, dirs));
    }
    emit(InvEvent::Files(Side::Remote, files));
    let ok = wait(children, idx);
    let stderr = err.join().unwrap_or_default();
    if stop.load(Ordering::SeqCst) {
        return;
    }
    if ok {
        emit(InvEvent::Phase(Side::Remote, true, Phase::Done));
    } else {
        eprintln!("inventory: listing Drive files failed: {}", stderr.trim());
        fail(true, listing_failure(&stderr));
    }
}

fn local(root: &std::path::Path, stop: &AtomicBool, emit: &Emit) {
    let stopped = || stop.load(Ordering::SeqCst);
    emit(InvEvent::Phase(Side::Local, false, Phase::Loading));
    let mut dirs = Vec::new();
    let mut errors = Vec::new();
    let res = walk_local(
        root,
        false,
        &stopped,
        &mut |d| dirs.push(d.to_string()),
        &mut |_, _| {},
        &mut |p, e| errors.push((p.to_string(), e)),
    );
    if let Err(e) = res {
        let phase = if e.kind() == std::io::ErrorKind::NotFound {
            Phase::Missing
        } else {
            Phase::Failed("This computer's folder could not be read.".into())
        };
        emit(InvEvent::Phase(Side::Local, false, phase.clone()));
        emit(InvEvent::Phase(Side::Local, true, phase));
        return;
    }
    for chunk in dirs.chunks(BATCH) {
        emit(InvEvent::Dirs(Side::Local, chunk.to_vec()));
    }
    for (p, _) in errors {
        emit(InvEvent::FolderError(
            p,
            "Couldn't read this folder on this computer".into(),
        ));
    }
    emit(InvEvent::Phase(Side::Local, false, Phase::Done));

    emit(InvEvent::Phase(Side::Local, true, Phase::Loading));
    let files = std::cell::RefCell::new(Vec::new());
    let last = std::cell::Cell::new(Instant::now());
    let flush = |force: bool| {
        let mut f = files.borrow_mut();
        if force || f.len() >= BATCH || last.get().elapsed() >= BATCH_TIME {
            emit(InvEvent::Files(Side::Local, std::mem::take(&mut *f)));
            last.set(Instant::now());
        }
    };
    let _ = walk_local(
        root,
        true,
        &stopped,
        &mut |_| {},
        &mut |p, size| {
            files.borrow_mut().push(FileItem {
                path: p.to_string(),
                size,
                native_doc: false,
            });
            flush(false);
        },
        &mut |_, _| {},
    );
    flush(true);
    if !stopped() {
        emit(InvEvent::Phase(Side::Local, true, Phase::Done));
    }
}
