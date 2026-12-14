//! Local file-change detection with debounce.
//!
//! Each job gets a [`JobWatcher`]. It watches every non-excluded directory of the
//! job's local tree individually (non-recursive inotify watches), so excluded trees
//! such as `node_modules` cost no inotify watches and generate no events. New
//! directories are picked up as they appear.
//!
//! Relevant events reset a debounce timer; when it expires the `on_fire` callback
//! runs. [`FollowUpQueue`] decides whether a fire starts a sync now or is queued
//! behind a running one (at most one queued follow-up per job).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use notify::event::{CreateKind, ModifyKind, RenameMode};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::filters::FilterMatcher;

/// File names that never trigger a sync: rclone temporaries and editor swap noise.
fn is_noise(name: &str) -> bool {
    name.ends_with(".partial")
        || name.ends_with(".rclone_tmp")
        || name.starts_with(".~lock.") && name.ends_with('#')
        || name.ends_with('~') && name.starts_with(".#")
}

enum Msg {
    Raw(notify::Result<Event>),
    Stop,
}

/// Status reported by a watcher thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchProblem {
    /// inotify watch limit reached; some folders are not watched.
    WatchLimit(String),
    Other(String),
}

pub struct JobWatcher {
    stop: mpsc::Sender<Msg>,
    watched_dirs: Arc<Mutex<usize>>,
}

impl JobWatcher {
    /// Start watching `root`. `on_fire` runs on the watcher thread after the tree has
    /// been quiet for `debounce`; `on_problem` reports watch errors.
    pub fn start(
        root: PathBuf,
        matcher: FilterMatcher,
        debounce: Duration,
        on_fire: impl Fn() + Send + 'static,
        on_problem: impl Fn(WatchProblem) + Send + 'static,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<Msg>();
        let cb_tx = tx.clone();
        let watcher = notify::recommended_watcher(move |res| {
            let _ = cb_tx.send(Msg::Raw(res));
        })
        .context("creating inotify watcher")?;
        let watcher = Arc::new(Mutex::new(watcher));
        let watched_dirs = Arc::new(Mutex::new(0usize));
        let root = root
            .canonicalize()
            .with_context(|| format!("watching {}", root.display()))?;

        let mut ctx = WatchCtx {
            root,
            matcher,
            watcher,
            watched: watched_dirs.clone(),
            on_problem: Box::new(on_problem),
        };
        ctx.add_tree(&ctx.root.clone());

        thread::Builder::new()
            .name("job-watcher".into())
            .spawn(move || {
                let mut deadline: Option<Instant> = None;
                loop {
                    let timeout = deadline
                        .map(|d| d.saturating_duration_since(Instant::now()))
                        .unwrap_or(Duration::from_secs(3600));
                    match rx.recv_timeout(timeout) {
                        Ok(Msg::Raw(Ok(event))) => {
                            if ctx.handle(&event) {
                                deadline = Some(Instant::now() + debounce);
                            }
                        }
                        Ok(Msg::Raw(Err(e))) => (ctx.on_problem)(classify_error(&e)),
                        Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                        Err(RecvTimeoutError::Timeout) => {
                            if deadline.is_some_and(|d| Instant::now() >= d) {
                                deadline = None;
                                on_fire();
                            }
                        }
                    }
                }
            })
            .context("spawning watcher thread")?;
        Ok(Self {
            stop: tx,
            watched_dirs,
        })
    }

    pub fn watched_dir_count(&self) -> usize {
        *self.watched_dirs.lock().unwrap()
    }
}

impl Drop for JobWatcher {
    fn drop(&mut self) {
        let _ = self.stop.send(Msg::Stop);
    }
}

fn classify_error(e: &notify::Error) -> WatchProblem {
    let text = e.to_string();
    if matches!(e.kind, notify::ErrorKind::MaxFilesWatch)
        || text.contains("No space left on device")
    {
        WatchProblem::WatchLimit(
            "The inotify watch limit was reached, so some folders are not watched for changes. \
             Raise fs.inotify.max_user_watches (sysctl) or exclude large folders."
                .into(),
        )
    } else {
        WatchProblem::Other(text)
    }
}

struct WatchCtx {
    root: PathBuf,
    matcher: FilterMatcher,
    watcher: Arc<Mutex<RecommendedWatcher>>,
    watched: Arc<Mutex<usize>>,
    on_problem: Box<dyn Fn(WatchProblem) + Send>,
}

impl WatchCtx {
    fn rel(&self, p: &Path) -> Option<String> {
        p.strip_prefix(&self.root)
            .ok()
            .map(|r| r.to_string_lossy().replace('\\', "/"))
    }

    /// Watch `dir` and all non-excluded directories below it.
    fn add_tree(&mut self, dir: &Path) {
        let mut stack = vec![dir.to_path_buf()];
        let mut limit_hit = false;
        while let Some(d) = stack.pop() {
            if let Some(rel) = self.rel(&d) {
                if !rel.is_empty() && self.matcher.is_excluded(&rel, true) {
                    continue;
                }
            }
            match self
                .watcher
                .lock()
                .unwrap()
                .watch(&d, RecursiveMode::NonRecursive)
            {
                Ok(()) => *self.watched.lock().unwrap() += 1,
                Err(e) => {
                    let p = classify_error(&e);
                    if matches!(p, WatchProblem::WatchLimit(_)) {
                        if !limit_hit {
                            (self.on_problem)(p);
                        }
                        limit_hit = true;
                    }
                    continue;
                }
            }
            if let Ok(rd) = std::fs::read_dir(&d) {
                for e in rd.flatten() {
                    // file_type() does not follow symlinks; bisync does not follow them either.
                    if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                        stack.push(e.path());
                    }
                }
            }
        }
    }

    /// Process one event; returns true if it should (re)arm the debounce timer.
    fn handle(&mut self, event: &Event) -> bool {
        if matches!(event.kind, EventKind::Access(_) | EventKind::Other) {
            return false;
        }
        let mut relevant = false;
        for path in &event.paths {
            let Some(rel) = self.rel(path) else { continue };
            if rel.is_empty() {
                continue;
            }
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if is_noise(name) {
                continue;
            }
            let is_dir = match event.kind {
                EventKind::Create(CreateKind::Folder) => true,
                EventKind::Remove(notify::event::RemoveKind::Folder) => true,
                _ => path.is_dir(),
            };
            let appeared = matches!(
                event.kind,
                EventKind::Create(_)
                    | EventKind::Modify(ModifyKind::Name(
                        RenameMode::To | RenameMode::Both | RenameMode::Any
                    ))
            );
            if is_dir && appeared && path.exists() {
                self.add_tree(path);
            }
            if !self.matcher.is_excluded(&rel, is_dir) {
                relevant = true;
            }
        }
        relevant
    }
}

/// Coalesces triggers so at most one follow-up run is queued per job.
#[derive(Debug, Default)]
pub struct FollowUpQueue {
    pending: HashSet<String>,
}

impl FollowUpQueue {
    /// A trigger fired. Returns true if the sync should start now; if a run is in
    /// progress the trigger is remembered as a single follow-up instead.
    pub fn on_trigger(&mut self, job_id: &str, running: bool) -> bool {
        if running {
            self.pending.insert(job_id.to_string());
            false
        } else {
            self.pending.remove(job_id);
            true
        }
    }

    /// Call on every status poll. Returns true when a queued follow-up should start.
    pub fn take_ready(&mut self, job_id: &str, running: bool) -> bool {
        !running && self.pending.remove(job_id)
    }

    pub fn is_pending(&self, job_id: &str) -> bool {
        self.pending.contains(job_id)
    }

    pub fn forget(&mut self, job_id: &str) {
        self.pending.remove(job_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filters::{FilterMode, FilterRule};
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn wait_for(cond: impl Fn() -> bool, max: Duration) -> bool {
        let start = Instant::now();
        while start.elapsed() < max {
            if cond() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        cond()
    }

    #[test]
    fn debounces_and_respects_exclusions() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        std::fs::create_dir_all(root.join("skip/deep")).unwrap();
        std::fs::create_dir_all(root.join("keep")).unwrap();
        let rules = vec![
            FilterRule::exclude_folder("skip"),
            FilterRule::pattern(crate::filters::Action::Exclude, "*.tmp"),
        ];
        let matcher = FilterMatcher::new(FilterMode::Exclude, &rules, "RCLONE_TEST");
        let fires = Arc::new(AtomicUsize::new(0));
        let f = fires.clone();
        let w = JobWatcher::start(
            root.clone(),
            matcher,
            Duration::from_millis(300),
            move || {
                f.fetch_add(1, Ordering::SeqCst);
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(
            w.watched_dir_count(),
            2,
            "root and keep/ only; skip/ and skip/deep are not watched"
        );

        // Excluded changes never fire.
        std::fs::write(root.join("skip/deep/a.txt"), "x").unwrap();
        std::fs::write(root.join("junk.tmp"), "x").unwrap();
        std::fs::write(root.join("x.partial"), "x").unwrap();
        thread::sleep(Duration::from_millis(700));
        assert_eq!(fires.load(Ordering::SeqCst), 0);

        // A burst of changes fires exactly once after the quiet period.
        for i in 0..5 {
            std::fs::write(root.join(format!("keep/f{i}.txt")), "x").unwrap();
            thread::sleep(Duration::from_millis(50));
        }
        assert!(wait_for(
            || fires.load(Ordering::SeqCst) == 1,
            Duration::from_secs(3)
        ));
        thread::sleep(Duration::from_millis(600));
        assert_eq!(fires.load(Ordering::SeqCst), 1);

        // New directories are watched automatically.
        std::fs::create_dir_all(root.join("newdir")).unwrap();
        assert!(wait_for(
            || fires.load(Ordering::SeqCst) == 2,
            Duration::from_secs(3)
        ));
        std::fs::write(root.join("newdir/inner.txt"), "x").unwrap();
        assert!(wait_for(
            || fires.load(Ordering::SeqCst) == 3,
            Duration::from_secs(3)
        ));
        assert_eq!(w.watched_dir_count(), 3);

        drop(w);
        std::fs::write(root.join("after-stop.txt"), "x").unwrap();
        thread::sleep(Duration::from_millis(600));
        assert_eq!(fires.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn follow_up_queue_holds_one_run() {
        let mut q = FollowUpQueue::default();
        assert!(q.on_trigger("a", false), "idle job starts immediately");
        assert!(!q.on_trigger("a", true), "running job queues");
        assert!(!q.on_trigger("a", true), "second trigger coalesces");
        assert!(q.is_pending("a"));
        assert!(!q.take_ready("a", true), "still running");
        assert!(q.take_ready("a", false), "starts once idle");
        assert!(!q.take_ready("a", false), "only one follow-up");
    }

    #[test]
    fn noise_names() {
        assert!(is_noise("file.bin.partial"));
        assert!(is_noise(".~lock.report.odt#"));
        assert!(!is_noise("report.odt"));
    }
}
