//! `lbx sync`'s drivers: one round, or `--watch`.
//!
//! The watcher listens on each synced directory, not on the whole tree, so a directory the
//! filters drop (`node_modules`, `target`) costs no watches. After every round the set is
//! brought back in line with the directories the scan found.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use lambox::{Daemon, Error, Result};
use notify::{RecursiveMode, Watcher};
use tokio::sync::mpsc;

use crate::signals;
use crate::sync::{Filter, Options, Summary, Syncer, absolute_dirs, slash_path, touch_key};

/// Turns a burst of file events into one round: it is due `quiet` after the last event, but
/// never later than `max` after the first, so a file written continuously still syncs.
#[derive(Debug)]
pub struct Debounce {
    quiet: Duration,
    max: Duration,
    first: Option<Instant>,
    last: Option<Instant>,
}

impl Debounce {
    pub fn new(quiet: Duration) -> Self {
        Self {
            quiet,
            max: (quiet * 10).max(Duration::from_secs(2)),
            first: None,
            last: None,
        }
    }

    pub fn event(&mut self, now: Instant) {
        self.first.get_or_insert(now);
        self.last = Some(now);
    }

    /// When the pending round is due, if one is pending.
    pub fn deadline(&self) -> Option<Instant> {
        Some((self.last? + self.quiet).min(self.first? + self.max))
    }

    /// Whether a round is due at `now`; if so the burst is consumed.
    pub fn take_if_due(&mut self, now: Instant) -> bool {
        match self.deadline() {
            Some(d) if now >= d => {
                self.first = None;
                self.last = None;
                true
            }
            _ => false,
        }
    }
}

/// The relative path an event names, if a round could be affected by it.
fn relevant(root: &Path, filter: &Filter, path: &Path) -> Option<String> {
    let rel = slash_path(path.strip_prefix(root).ok()?)?;
    if rel.is_empty() || rel.rsplit('/').next() == Some(".gitignore") {
        return Some(rel);
    }
    (!filter.ignored(&rel, path.is_dir())).then_some(rel)
}

/// Take what an event names into `touched`. Returns whether it can change a round. An event
/// with no path is the watcher saying it lost some, and so is a flood: both make the next
/// round compare everything.
pub(crate) fn absorb(
    root: &Path,
    filter: &Filter,
    case_insensitive: bool,
    paths: &[PathBuf],
    touched: &mut HashSet<String>,
    everything: &mut bool,
) -> bool {
    if paths.is_empty() {
        *everything = true;
        return true;
    }
    let seen: Vec<String> = paths
        .iter()
        .filter_map(|p| relevant(root, filter, p))
        .map(|p| touch_key(&p, case_insensitive))
        .collect();
    let any = !seen.is_empty();
    touched.extend(seen);
    if touched.len() > TOUCHED_MAX {
        touched.clear();
        *everything = true;
    }
    any
}

struct Watches {
    watcher: notify::RecommendedWatcher,
    set: HashSet<PathBuf>,
}

impl Watches {
    /// Watch exactly `wanted`. Returns how many were new.
    fn reconcile(&mut self, wanted: Vec<PathBuf>) -> Result<usize> {
        let wanted: HashSet<PathBuf> = wanted.into_iter().collect();
        for gone in self.set.difference(&wanted).cloned().collect::<Vec<_>>() {
            let _ = self.watcher.unwatch(&gone);
            self.set.remove(&gone);
        }
        let mut added = 0;
        for dir in wanted.difference(&self.set.clone()) {
            match self.watcher.watch(dir, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    self.set.insert(dir.clone());
                    added += 1;
                }
                // The directory went away since the scan: the next round sees that.
                Err(e) if matches!(e.kind, notify::ErrorKind::PathNotFound) => {}
                Err(e) if matches!(e.kind, notify::ErrorKind::MaxFilesWatch) => {
                    return Err(Error::Usage(
                        "too many directories to watch: raise the system's watch limit \
                         (fs.inotify.max_user_watches on Linux) or exclude directories with \
                         --exclude"
                            .into(),
                    ));
                }
                Err(e) => {
                    return Err(Error::Invalid(format!(
                        "cannot watch {}: {e}",
                        dir.display()
                    )));
                }
            }
        }
        Ok(added)
    }
}

fn emit(json: bool, line: serde_json::Value) {
    if json {
        println!("{line}");
    }
}

fn report(json: bool, options: &Options, summary: &Summary) {
    let source = crate::sync::display_path(&options.local);
    let target = options.remote.clone();
    emit(json, summary.json(&source, &target));
    for (path, why) in &summary.skipped {
        eprintln!("warning: skipped {path}: {why}");
    }
    if summary.dry_run && !json {
        for p in &summary.remove_paths {
            println!("remove {p}");
        }
        for p in &summary.upload_paths {
            println!("send {p}");
        }
    }
    eprintln!("{}", summary.line());
}

/// One round, then exit.
pub async fn once(daemon: Daemon, options: Options, json: bool) -> Result<i32> {
    let mut syncer = Syncer::connect(daemon, options.clone()).await?;
    let summary = syncer.round("once", HashSet::new(), true).await?;
    report(json, &options, &summary);
    Ok(0)
}

#[derive(Default)]
struct Totals {
    rounds: u64,
    uploaded: u64,
    bytes: u64,
    removed: u64,
    errors: u64,
}

/// Sync, then sync again on every local change until Ctrl-C or SIGTERM.
pub async fn watch(daemon: Daemon, options: Options, quiet: Duration, json: bool) -> Result<i32> {
    let stop = async {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            () = signals::terminate() => {}
        }
    };
    watch_until(daemon, options, quiet, json, stop).await
}

/// More written paths than this between two rounds are a flood (an editor's build, a `git
/// checkout`): the next round compares everything instead of tracking them.
const TOUCHED_MAX: usize = 10_000;

/// [`watch`], stopped by `stop` instead of a signal.
pub async fn watch_until(
    daemon: Daemon,
    options: Options,
    quiet: Duration,
    json: bool,
    stop: impl std::future::Future<Output = ()>,
) -> Result<i32> {
    let started = Instant::now();
    let root = options.local.clone();
    let (tx, mut rx) = mpsc::unbounded_channel::<Vec<PathBuf>>();
    let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        match res {
            Ok(event) if !event.kind.is_access() => {
                let _ = tx.send(event.paths);
            }
            // The platform lost events: sync everything to be sure.
            Err(_) => {
                let _ = tx.send(Vec::new());
            }
            Ok(_) => {}
        }
    })
    .map_err(|e| Error::Invalid(format!("cannot start the file watcher: {e}")))?;
    let mut watches = Watches {
        watcher,
        set: HashSet::new(),
    };
    watches.reconcile(vec![root.clone()])?;

    let mut syncer = Syncer::connect(daemon, options.clone()).await?;
    let mut debounce = Debounce::new(quiet);
    let mut totals = Totals::default();
    let mut trigger = "initial";
    // What the watcher saw written since the last round; `everything` when it lost events.
    let mut touched: HashSet<String> = HashSet::new();
    let mut everything = true;
    let mut retry_at: Option<Instant> = Some(Instant::now());
    let mut backoff = Duration::from_secs(1);
    // A skipped path is reported when it first appears or changes, not after every round.
    let mut reported_skips: Vec<(String, String)> = Vec::new();
    let ci = options.host.case_insensitive;
    let mut filter = options.filter()?;
    let shown = crate::sync::display_path(&root);
    eprintln!("watching {shown} (Ctrl-C stops)");
    emit(
        json,
        serde_json::json!({"event": "watching", "source": shown,
                            "target": options.remote, "debounce_ms": quiet.as_millis() as u64}),
    );

    tokio::pin!(stop);
    loop {
        let due = [debounce.deadline(), retry_at].into_iter().flatten().min();
        tokio::select! {
            () = &mut stop => break,
            Some(paths) = rx.recv() => {
                if absorb(&root, &filter, ci, &paths, &mut touched, &mut everything) {
                    debounce.event(Instant::now());
                }
            }
            () = async {
                match due {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            } => {
                let now = Instant::now();
                let burst = debounce.take_if_due(now);
                let retry = retry_at.is_some_and(|at| now >= at);
                if !burst && !retry {
                    continue;
                }
                retry_at = None;
                // Take in the events already queued. Ones that arrive during the round are
                // handled after it, and start the next round.
                while let Ok(paths) = rx.try_recv() {
                    absorb(&root, &filter, ci, &paths, &mut touched, &mut everything);
                }
                let racy = everything;
                let outcome = tokio::select! {
                    () = &mut stop => break,
                    r = syncer.round(trigger, touched.clone(), racy) => r,
                };
                match outcome {
                    Ok(summary) => {
                        backoff = Duration::from_secs(1);
                        touched.clear();
                        everything = false;
                        let first = totals.rounds == 0;
                        totals.rounds += 1;
                        totals.uploaded += summary.uploaded;
                        totals.bytes += summary.bytes;
                        totals.removed += summary.removed;
                        if first
                            || summary.uploaded + summary.removed > 0
                            || summary.skipped != reported_skips
                        {
                            report(json, &options, &summary);
                        }
                        reported_skips = summary.skipped.clone();
                        trigger = "change";
                        filter = options.filter()?;
                        let dirs = absolute_dirs(&root, &syncer.directories());
                        if watches.reconcile(dirs)? > 0 && !first {
                            debounce.event(Instant::now());
                        } else if first && watches.set.len() > 1 {
                            // Directories were watched only now: catch what changed meanwhile.
                            debounce.event(Instant::now());
                        }
                    }
                    Err(e) if e.retryable() => {
                        totals.errors += 1;
                        eprintln!("sync failed, retrying in {} s: {e}", backoff.as_secs());
                        emit(json, serde_json::json!({
                            "event": "error", "message": e.to_string(), "retryable": true,
                            "retry_in_seconds": backoff.as_secs(),
                        }));
                        everything = true;
                        retry_at = Some(Instant::now() + backoff);
                        backoff = (backoff * 2).min(Duration::from_secs(15));
                        trigger = "retry";
                    }
                    Err(e) => return Err(e),
                }
            }
        }
    }
    let seconds = started.elapsed().as_secs_f64();
    eprintln!(
        "stopped after {} rounds in {seconds:.0} s: sent {} files ({}), removed {}",
        totals.rounds,
        totals.uploaded,
        crate::progress::human(totals.bytes),
        totals.removed
    );
    emit(
        json,
        serde_json::json!({
            "event": "stopped", "rounds": totals.rounds, "uploaded": totals.uploaded,
            "bytes": totals.bytes, "removed": totals.removed, "errors": totals.errors,
            "seconds": seconds,
        }),
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_is_due_after_the_quiet_period_and_not_before() {
        let t0 = Instant::now();
        let mut d = Debounce::new(Duration::from_millis(200));
        assert!(d.deadline().is_none() && !d.take_if_due(t0));
        d.event(t0);
        d.event(t0 + Duration::from_millis(150));
        // The second event moved the deadline: 150 + 200.
        assert!(!d.take_if_due(t0 + Duration::from_millis(349)));
        assert!(d.take_if_due(t0 + Duration::from_millis(350)));
        // Consumed: nothing pending until the next event.
        assert!(d.deadline().is_none());
        assert!(!d.take_if_due(t0 + Duration::from_secs(60)));
    }

    #[test]
    fn a_continuous_stream_of_events_still_fires_at_the_maximum_wait() {
        let t0 = Instant::now();
        let mut d = Debounce::new(Duration::from_millis(200));
        for i in 0..40 {
            d.event(t0 + Duration::from_millis(i * 100));
        }
        // Events 100 ms apart never leave 200 ms of quiet; the cap is 2 s after the first.
        assert_eq!(d.deadline(), Some(t0 + Duration::from_secs(2)));
        assert!(!d.take_if_due(t0 + Duration::from_millis(1999)));
        assert!(d.take_if_due(t0 + Duration::from_secs(2)));
    }

    #[test]
    fn the_maximum_wait_grows_with_a_long_quiet_period() {
        let mut d = Debounce::new(Duration::from_secs(1));
        let t0 = Instant::now();
        d.event(t0);
        assert_eq!(d.deadline(), Some(t0 + Duration::from_secs(1)));
        assert_eq!(d.max, Duration::from_secs(10));
    }
}
