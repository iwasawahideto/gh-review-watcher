use crate::action;
use crate::config::Config;
use crate::github::{self, PrKind, PullRequest};
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::Write;
use tokio::sync::mpsc;
use tokio::time::{self, Duration};

const REMOVE_AFTER_MISSED_POLLS: u8 = 2;

fn log(msg: &str) {
    if let Ok(mut f) = OpenOptions::new()
        .create(true)
        .append(true)
        .open("/tmp/gh-review-watcher.log")
    {
        let now = chrono::Local::now().format("%H:%M:%S");
        let _ = writeln!(f, "[{now}] {msg}");
    }
}

pub enum WatcherEvent {
    Updated(Vec<PullRequest>),
    Error(String),
}

pub fn spawn_watcher(
    config: Config,
    tx: mpsc::UnboundedSender<WatcherEvent>,
) {
    tokio::spawn(async move {
        let mut known_prs: HashMap<(String, u64), PullRequest> = HashMap::new();
        let mut missed_polls: HashMap<(String, u64), u8> = HashMap::new();
        // Tracks (repo, number, hook_name) to avoid running the same on_poll hook twice per PR
        let mut executed_poll: HashSet<(String, u64, String)> = HashSet::new();
        let mut first_run = true;

        loop {
            match github::fetch_review_requests().await {
                Ok(prs) => {
                    if !first_run {
                        let current_ids: HashSet<(String, u64)> = prs
                            .iter()
                            .map(|pr| (pr.repo().to_string(), pr.number))
                            .collect();

                        let new_prs: Vec<&PullRequest> = prs.iter().filter(|pr| {
                            let key = (pr.repo().to_string(), pr.number);
                            !known_prs.contains_key(&key)
                        }).collect();

                        log(&format!("Poll: {} PRs total, {} new", prs.len(), new_prs.len()));

                        if !new_prs.is_empty() {
                            let actions = config.on_new_pr.clone();
                            let new_prs_owned: Vec<PullRequest> = new_prs
                                .into_iter()
                                .filter(|pr| pr.kind != PrKind::Assignee)
                                .cloned()
                                .collect();
                            if new_prs_owned.is_empty() {
                                log("Skipping hooks: all new PRs are Assignee kind");
                            } else {
                                log(&format!("Running {} hooks for {} new PRs", actions.len(), new_prs_owned.len()));
                                std::thread::spawn(move || {
                                    for pr in &new_prs_owned {
                                        for act in &actions {
                                            action::run_command(&act.command, pr);
                                        }
                                    }
                                });
                            }
                        }

                        // Only update known_prs when the API returns results.
                        // An empty response likely means a transient API failure,
                        // and resetting known_prs would cause all PRs to be
                        // re-detected as "new" on the next successful poll.
                        if !current_ids.is_empty() {
                            let mut gone: Vec<(String, u64)> = Vec::new();
                            let mut missing: Vec<String> = Vec::new();
                            for key in known_prs.keys() {
                                if current_ids.contains(key) {
                                    continue;
                                }
                                let misses = missed_polls.entry(key.clone()).or_insert(0);
                                *misses += 1;
                                if *misses >= REMOVE_AFTER_MISSED_POLLS {
                                    gone.push(key.clone());
                                } else {
                                    missing.push(format!("{}#{}", key.0, key.1));
                                }
                            }
                            missed_polls.retain(|key, _| !current_ids.contains(key));
                            for key in &gone {
                                missed_polls.remove(key);
                            }
                            if !missing.is_empty() {
                                log(&format!("Missing from this poll, keeping until missed {} times in a row: {}", REMOVE_AFTER_MISSED_POLLS, missing.join(", ")));
                            }

                            let removed_prs: Vec<PullRequest> = gone
                                .iter()
                                .filter_map(|key| known_prs.remove(key))
                                .collect();
                            if !removed_prs.is_empty() {
                                let names: Vec<String> = removed_prs
                                    .iter()
                                    .map(|pr| format!("{}#{}", pr.repo(), pr.number))
                                    .collect();
                                log(&format!("Removed after {} missed polls: {}", REMOVE_AFTER_MISSED_POLLS, names.join(", ")));
                            }
                            for pr in &prs {
                                known_prs.insert((pr.repo().to_string(), pr.number), pr.clone());
                            }

                            if !removed_prs.is_empty() && !config.on_remove.is_empty() {
                                log(&format!("Running {} on_remove hooks for {} removed PRs", config.on_remove.len(), removed_prs.len()));
                                let remove_actions = config.on_remove.clone();
                                std::thread::spawn(move || {
                                    for pr in &removed_prs {
                                        for act in &remove_actions {
                                            action::run_command(&act.command, pr);
                                        }
                                    }
                                });
                            }
                        } else {
                            log("Skipping known_prs update: empty API response");
                        }

                        // Run on_poll hooks for all Review PRs (once per PR per hook)
                        if !config.on_poll.is_empty() {
                            let poll_actions = config.on_poll.clone();
                            let review_prs: Vec<PullRequest> = prs
                                .iter()
                                .filter(|pr| pr.kind != PrKind::Assignee)
                                .cloned()
                                .collect();
                            let mut to_run: Vec<(PullRequest, String, String)> = Vec::new();
                            for pr in &review_prs {
                                for act in &poll_actions {
                                    let key = (pr.repo().to_string(), pr.number, act.name.clone());
                                    if !executed_poll.contains(&key) {
                                        executed_poll.insert(key);
                                        to_run.push((pr.clone(), act.name.clone(), act.command.clone()));
                                    }
                                }
                            }
                            // Clean up entries for PRs no longer tracked
                            executed_poll.retain(|(repo, num, _)| {
                                known_prs.contains_key(&(repo.clone(), *num))
                            });
                            if !to_run.is_empty() {
                                log(&format!("Running on_poll hooks for {} PR-hook pairs", to_run.len()));
                                std::thread::spawn(move || {
                                    for (pr, _name, cmd) in &to_run {
                                        action::run_command(cmd, pr);
                                    }
                                });
                            }
                        }
                    } else if prs.is_empty() {
                        log("First run: empty response, retrying before loading known set");
                    } else {
                        log(&format!("First run: {} PRs loaded into known set", prs.len()));
                        known_prs = prs
                            .iter()
                            .map(|pr| ((pr.repo().to_string(), pr.number), pr.clone()))
                            .collect();
                        first_run = false;
                    }

                    let _ = tx.send(WatcherEvent::Updated(prs));
                }
                Err(e) => {
                    log(&format!("Poll error: {e}"));
                    let _ = tx.send(WatcherEvent::Error(e));
                }
            }

            time::sleep(Duration::from_secs(config.interval)).await;
        }
    });
}
