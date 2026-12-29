//! Independent of the build watch set, including when no builds exist.
use super::*;
use crate::upgrade::landing::{Landing, lock};

pub(super) struct Worker {
    pub stop: Arc<AtomicBool>,
    key: (String, crate::config::ForgeConfig),
    thread: thread::JoinHandle<()>,
}
impl Worker {
    pub fn join(self) {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.thread().unpark();
        let _ = self.thread.join();
    }
}

impl Supervisor {
    pub(super) fn sync_upgrades(&mut self) {
        let Some(holder) = self.holder.clone() else {
            return;
        };
        let key = (self.config.base_branch.clone(), self.config.forge.clone());
        if self
            .upgrades
            .as_ref()
            .is_some_and(|w| w.key == key && !w.thread.is_finished())
        {
            return;
        }
        if let Some(w) = self.upgrades.take() {
            w.join();
        }
        let mut retry = self.retry_upgrade;
        if !retry && !self.config.forge.is_enabled() {
            return;
        }
        let root = self.repo_root.clone();
        let config = self.config.clone();
        let layout = self.layout.clone();
        let home = self.skill_home.clone();
        let interval = Duration::from_secs(
            self.forge_poll_interval_override
                .unwrap_or(config.forge.poll_interval_seconds),
        );
        let log = self.log_sink.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let signal = stop.clone();
        let handle = thread::Builder::new()
            .name("mechanical-upgrade".into())
            .spawn(move || {
                while !signal.load(Ordering::SeqCst) {
                    let mut busy = false;
                    let mut pass = || -> Result<()> {
                        let mut board = Board::open(&board_db_path(&root))?;
                        if retry && let Some(layout) = &layout {
                            let notice = skill_upgrade_notice::notify_skill_upgrade_if_pending(
                                &mut board,
                                &holder,
                                layout,
                                &crate::skills::SkillDistribution::embedded(),
                                env!("CARGO_PKG_VERSION"),
                                home.as_deref(),
                                signal.clone(),
                            );
                            busy =
                                matches!(notice.outcome, skill_upgrade_notice::NoticeOutcome::Busy);
                            retry = notice.outcome.retry();
                            if let Some(line) = notice.log_line() {
                                log.log(line)
                            }
                        }
                        if !config.forge.is_enabled() || board.pending_upgrades()?.is_empty() {
                            return Ok(());
                        }
                        let Some(lock) = lock(&root, Duration::ZERO)? else {
                            return Ok(());
                        };
                        for mut p in board.pending_upgrades()? {
                            let mut ctx = Landing {
                                route: crate::upgrade::EscalationRoute::Intake,
                                escalation_reason: None,
                                shared: layout
                                    .as_ref()
                                    .is_some_and(|l| l.kind() == crate::config::LayoutKind::Shared),
                                root: &root,
                                config: &config,
                                board: Some(&mut board),
                                holder: Some(&holder),
                                stop: signal.clone(),
                                lock: &lock,
                            };
                            ctx.guard()?;
                            if let Err(e) = ctx.poll(&mut p) {
                                log.log(format!("[ab up] {}: {e:#}", p.branch))
                            }
                        }
                        Ok(())
                    };
                    if let Err(e) = pass() {
                        log.log(format!("[ab up] upgrade poll: {e:#}"))
                    }
                    if !retry && !config.forge.is_enabled() {
                        break;
                    }
                    thread::park_timeout(if busy {
                        Duration::from_secs(1)
                    } else {
                        interval
                    });
                }
            });
        match handle {
            Ok(thread) => {
                self.retry_upgrade = false;
                self.upgrades = Some(Worker { stop, key, thread });
            }
            Err(e) => self.log_sink.log(format!("[ab up] upgrade worker: {e}")),
        }
    }
}
