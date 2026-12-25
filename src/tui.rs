use crate::daemon;
use crate::db;
use crate::quota;
use crate::switcher;
use crate::types::{Account, AccountStatus, AccountTier, DaemonConfig, SwitchResult, WatchFamily};
use anyhow::Result;
use chrono::{DateTime, Local, Utc};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState};
use ratatui::Terminal;
use std::collections::{HashMap, VecDeque};
use std::io::{self, Stdout};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

const MAX_LOGS: usize = 6;

enum AppEvent {
    Key(KeyEvent),
    PoolPolled {
        accounts: Vec<Account>,
        elapsed_ms: u64,
        save_err: Option<String>,
        app_active_email: Option<String>,
        epoch: u64,
    },
    ActivePolled {
        account: Account,
        elapsed_ms: u64,
        save_err: Option<String>,
    },
    SwitchCompleted {
        target_id: String,
        from_email: Option<String>,
        is_auto: bool,
        result: Result<(SwitchResult, Box<Account>), String>,
    },
}

struct TerminalGuard;

impl TerminalGuard {
    fn enter() -> Result<Terminal<CrosstermBackend<Stdout>>> {
        enable_raw_mode()?;
        let mut stdout = io::stdout();
        execute!(stdout, EnterAlternateScreen)?;
        let backend = CrosstermBackend::new(stdout);
        let mut terminal = Terminal::new(backend)?;
        terminal.clear()?;
        Ok(terminal)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen);
    }
}

struct AppState {
    accounts: Vec<Account>,
    table_state: TableState,
    config: DaemonConfig,
    last_poll_ms: Option<u64>,
    is_active_polling: bool,
    is_pool_polling: bool,
    is_switching: bool,
    switch_epoch: u64,
    failed_cooldowns: HashMap<String, Instant>,
    drained_cooldowns: HashMap<String, Instant>,
    logs: VecDeque<String>,
    should_quit: bool,
}

impl AppState {
    fn new(accounts: Vec<Account>, config: DaemonConfig) -> Self {
        let mut table_state = TableState::default();
        if !accounts.is_empty() {
            let active_idx = accounts.iter().position(|a| a.is_active).unwrap_or(0);
            table_state.select(Some(active_idx));
        }
        let mut logs = VecDeque::with_capacity(MAX_LOGS);
        logs.push_back(format!(
            "[{}] Loaded {} accounts from DB",
            Local::now().format("%H:%M:%S"),
            accounts.len()
        ));
        Self {
            accounts,
            table_state,
            config,
            last_poll_ms: None,
            is_active_polling: false,
            is_pool_polling: false,
            is_switching: false,
            switch_epoch: 0,
            failed_cooldowns: HashMap::new(),
            drained_cooldowns: HashMap::new(),
            logs,
            should_quit: false,
        }
    }

    fn push_log(&mut self, msg: impl Into<String>) {
        let ts = Local::now().format("%H:%M:%S");
        if self.logs.len() >= MAX_LOGS {
            self.logs.pop_front();
        }
        self.logs.push_back(format!("[{ts}] {}", msg.into()));
    }

    fn select_next(&mut self) {
        if self.accounts.is_empty() {
            self.table_state.select(None);
            return;
        }
        let next = match self.table_state.selected() {
            Some(i) if i + 1 < self.accounts.len() => i + 1,
            Some(_) => 0,
            None => 0,
        };
        self.table_state.select(Some(next));
    }

    fn select_prev(&mut self) {
        if self.accounts.is_empty() {
            self.table_state.select(None);
            return;
        }
        let prev = match self.table_state.selected() {
            Some(0) | None => self.accounts.len() - 1,
            Some(i) => i - 1,
        };
        self.table_state.select(Some(prev));
    }

    fn selected_account(&self) -> Option<&Account> {
        self.table_state
            .selected()
            .and_then(|i| self.accounts.get(i))
    }

    fn active_account(&self) -> Option<&Account> {
        self.accounts.iter().find(|a| a.is_active)
    }

    fn toggle_auto_switch(&mut self) {
        self.config.auto_switch = !self.config.auto_switch;
        let state = if self.config.auto_switch { "ON" } else { "OFF" };
        self.push_log(format!("Auto-Switch toggled {state}"));
    }

    fn cycle_watch_family(&mut self) {
        self.config.watch_family = self.config.watch_family.cycle();
        self.push_log(format!("Watch family: {}", self.config.watch_family));
    }

    fn sync_active_email(&mut self, email: Option<&str>) {
        let Some(target_email) = email else {
            return;
        };
        if self
            .accounts
            .iter()
            .any(|a| a.email.eq_ignore_ascii_case(target_email))
        {
            for acc in &mut self.accounts {
                acc.is_active = acc.email.eq_ignore_ascii_case(target_email);
            }
        }
    }

    fn apply_pool_results(&mut self, polled: Vec<Account>, app_active_email: Option<&str>) {
        let selected_id = self.selected_account().map(|a| a.id.clone());
        let active_id = self.active_account().map(|a| a.id.clone());
        self.accounts = polled;

        if let Some(email) = app_active_email {
            self.sync_active_email(Some(email));
        } else if let Some(ref aid) = active_id {
            for acc in &mut self.accounts {
                acc.is_active = &acc.id == aid;
            }
        }

        if let Some(ref sid) = selected_id {
            if let Some(idx) = self.accounts.iter().position(|a| &a.id == sid) {
                self.table_state.select(Some(idx));
                return;
            }
        }
        if self.accounts.is_empty() {
            self.table_state.select(None);
        } else if self
            .table_state
            .selected()
            .map(|i| i >= self.accounts.len())
            .unwrap_or(true)
        {
            self.table_state.select(Some(0));
        }
    }

    fn apply_active_result(&mut self, updated: Account) {
        if let Some(existing) = self.accounts.iter_mut().find(|a| a.id == updated.id) {
            let was_active = existing.is_active;
            *existing = updated;
            existing.is_active = was_active;
        }
    }

    fn apply_switch_success(&mut self, target_id: &str, updated: Account) {
        for acc in &mut self.accounts {
            if acc.id == target_id {
                *acc = updated.clone();
                acc.is_active = true;
            } else {
                acc.is_active = false;
            }
        }
    }

    fn ready_blocked_counts(&self) -> (usize, usize) {
        let ready = self.accounts.iter().filter(|a| a.status.is_ready()).count();
        let blocked = self
            .accounts
            .iter()
            .filter(|a| a.status.is_blocked())
            .count();
        (ready, blocked)
    }
}

fn sync_active_from_app_storage(db_path: &Path, accounts: &mut [Account]) {
    if let Some(email) = switcher::read_active_email_from_app_storage() {
        if accounts
            .iter()
            .any(|a| a.email.eq_ignore_ascii_case(&email))
        {
            for acc in accounts.iter_mut() {
                acc.is_active = acc.email.eq_ignore_ascii_case(&email);
            }
            let _ = db::set_active_by_email(db_path, &email);
        }
    }
}

fn spawn_pool_poll(
    client: reqwest::Client,
    db_path: PathBuf,
    accounts: Vec<Account>,
    epoch: u64,
    tx: mpsc::UnboundedSender<AppEvent>,
) {
    tokio::spawn(async move {
        let start = Instant::now();
        let polled = quota::poll_all_accounts(&client, &accounts).await;
        let elapsed_ms = start.elapsed().as_millis() as u64;
        let app_active_email = switcher::read_active_email_from_app_storage();
        let save_err = db::save_accounts_batch(&db_path, &polled)
            .err()
            .map(|e| e.to_string());
        let _ = tx.send(AppEvent::PoolPolled {
            accounts: polled,
            elapsed_ms,
            save_err,
            app_active_email,
            epoch,
        });
    });
}

fn spawn_active_poll(
    client: reqwest::Client,
    db_path: PathBuf,
    active: Account,
    tx: mpsc::UnboundedSender<AppEvent>,
) {
    tokio::spawn(async move {
        let start = Instant::now();
        let polled = quota::poll_account(&client, &active).await;
        let elapsed_ms = start.elapsed().as_millis() as u64;
        let save_err = db::save_account_state(&db_path, &polled)
            .err()
            .map(|e| e.to_string());
        let _ = tx.send(AppEvent::ActivePolled {
            account: polled,
            elapsed_ms,
            save_err,
        });
    });
}

fn spawn_switch(
    client: reqwest::Client,
    db_path: PathBuf,
    target: Account,
    from_email: Option<String>,
    auto_resume: bool,
    is_auto: bool,
    tx: mpsc::UnboundedSender<AppEvent>,
) {
    let target_id = target.id.clone();
    tokio::spawn(async move {
        let result = match switcher::switch_to_account_with_refresh(
            &client,
            &target,
            from_email.as_deref(),
            auto_resume,
        )
        .await
        {
            Ok((sr, updated_acc)) => {
                if let Err(e) = db::save_account_state(&db_path, &updated_acc) {
                    Err(format!("Switch succeeded, DB state save failed: {e}"))
                } else if let Err(e) = db::set_active_account(&db_path, &target_id) {
                    Err(format!("Switch succeeded, DB active update failed: {e}"))
                } else {
                    Ok((sr, Box::new(updated_acc)))
                }
            }
            Err(e) => Err(e.to_string()),
        };

        let _ = tx.send(AppEvent::SwitchCompleted {
            target_id,
            from_email,
            is_auto,
            result,
        });
    });
}

fn spawn_verified_auto_switch(
    client: reqwest::Client,
    db_path: PathBuf,
    candidate: Account,
    from_email: Option<String>,
    config: DaemonConfig,
    tx: mpsc::UnboundedSender<AppEvent>,
) {
    let target_id = candidate.id.clone();
    tokio::spawn(async move {
        let verified = quota::poll_account(&client, &candidate).await;
        let _ = db::save_account_state(&db_path, &verified);
        let still_ok = verified.status.is_ready()
            && verified
                .quota
                .as_ref()
                .map(|q| {
                    !q.is_forbidden.unwrap_or(false)
                        && q.min_remaining_for_family(config.watch_family)
                            > config.switch_threshold_pct
                })
                .unwrap_or(false);

        if !still_ok {
            let _ = tx.send(AppEvent::SwitchCompleted {
                target_id,
                from_email,
                is_auto: true,
                result: Err(format!(
                    "Candidate {} failed live verification ({})",
                    verified.email, verified.status
                )),
            });
            return;
        }

        let result = match switcher::switch_to_account_with_refresh(
            &client,
            &verified,
            from_email.as_deref(),
            config.auto_resume,
        )
        .await
        {
            Ok((sr, updated_acc)) => {
                if let Err(e) = db::save_account_state(&db_path, &updated_acc) {
                    Err(format!("Switch succeeded, DB state save failed: {e}"))
                } else if let Err(e) = db::set_active_account(&db_path, &target_id) {
                    Err(format!("Switch succeeded, DB active update failed: {e}"))
                } else {
                    Ok((sr, Box::new(updated_acc)))
                }
            }
            Err(e) => Err(e.to_string()),
        };

        let _ = tx.send(AppEvent::SwitchCompleted {
            target_id,
            from_email,
            is_auto: true,
            result,
        });
    });
}

fn maybe_trigger_auto_switch(
    client: &reqwest::Client,
    state: &mut AppState,
    db_path: &PathBuf,
    tx: &mpsc::UnboundedSender<AppEvent>,
) {
    if !state.config.auto_switch || state.is_switching {
        return;
    }
    let now = Instant::now();
    state
        .failed_cooldowns
        .retain(|_, t| now.duration_since(*t).as_secs() < 120);
    state
        .drained_cooldowns
        .retain(|_, t| now.duration_since(*t).as_secs() < 300);

    let Some(active) = state.active_account().cloned() else {
        return;
    };
    let Some(reason) = daemon::should_auto_switch(
        &active,
        state.config.switch_threshold_pct,
        state.config.watch_family,
    ) else {
        return;
    };

    let mut excluded_emails: Vec<String> = state.drained_cooldowns.keys().cloned().collect();
    for acc in &state.accounts {
        if state.failed_cooldowns.contains_key(&acc.id) {
            excluded_emails.push(acc.email.clone());
        }
    }
    if let Ok((Some(pinned), _)) = db::get_proxy_pin(db_path) {
        if !excluded_emails
            .iter()
            .any(|e| e.eq_ignore_ascii_case(&pinned))
        {
            excluded_emails.push(pinned);
        }
    }

    let Some(candidate) = daemon::pick_best_candidate_with_strategy(
        &state.accounts,
        Some(&active.id),
        state.config.prefer_pro,
        state.config.switch_threshold_pct,
        state.config.watch_family,
        daemon::SwitchStrategy::HighestQuota,
        &excluded_emails,
    )
    .cloned() else {
        state.push_log(format!(
            "Auto-switch needed ({reason}) for {}, no READY {} candidate",
            active.email, state.config.watch_family
        ));
        return;
    };

    state.is_switching = true;
    state.switch_epoch += 1;
    state.push_log(format!(
        "Auto-switch ({reason}): {} -> {} (verifying...)",
        active.email, candidate.email
    ));
    spawn_verified_auto_switch(
        client.clone(),
        db_path.clone(),
        candidate,
        Some(active.email),
        state.config.clone(),
        tx.clone(),
    );
}

fn trigger_next_best_switch(
    client: &reqwest::Client,
    state: &mut AppState,
    db_path: &PathBuf,
    tx: &mpsc::UnboundedSender<AppEvent>,
) {
    if state.is_switching {
        state.push_log("Switch already in progress...");
        return;
    }
    let exclude_id = state.active_account().map(|a| a.id.as_str());
    let mut excluded_emails = Vec::new();
    if let Ok((Some(pinned), _)) = db::get_proxy_pin(db_path) {
        excluded_emails.push(pinned);
    }
    let Some(candidate) = daemon::pick_best_candidate_with_strategy(
        &state.accounts,
        exclude_id,
        state.config.prefer_pro,
        state.config.switch_threshold_pct,
        state.config.watch_family,
        daemon::SwitchStrategy::HighestQuota,
        &excluded_emails,
    )
    .cloned() else {
        state.push_log(format!(
            "No READY candidate found for {} family",
            state.config.watch_family
        ));
        return;
    };

    let from_email = state.active_account().map(|a| a.email.clone());
    state.is_switching = true;
    state.switch_epoch += 1;
    state.push_log(format!(
        "Next-best ({}) -> {}",
        state.config.watch_family, candidate.email
    ));
    spawn_switch(
        client.clone(),
        db_path.clone(),
        candidate,
        from_email,
        state.config.auto_resume,
        false,
        tx.clone(),
    );
}

/// Launch the interactive ratatui + crossterm TUI dashboard.
pub async fn run_tui(db_path: PathBuf, config: DaemonConfig) -> Result<()> {
    let mut accounts = db::load_accounts(&db_path)?;
    sync_active_from_app_storage(&db_path, &mut accounts);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()?;

    let mut terminal = TerminalGuard::enter()?;
    let mut state = AppState::new(accounts, config);

    let (tx, mut rx) = mpsc::unbounded_channel::<AppEvent>();
    let running = Arc::new(AtomicBool::new(true));
    let running_input = Arc::clone(&running);
    let tx_input = tx.clone();

    let input_handle = std::thread::spawn(move || {
        while running_input.load(Ordering::Relaxed) {
            if event::poll(Duration::from_millis(50)).unwrap_or(false) {
                if let Ok(Event::Key(key)) = event::read() {
                    if key.kind == KeyEventKind::Press && tx_input.send(AppEvent::Key(key)).is_err()
                    {
                        break;
                    }
                }
            }
        }
    });

    if !state.accounts.is_empty() {
        state.is_pool_polling = true;
        state.push_log("Initial concurrent quota refresh started...");
        spawn_pool_poll(
            client.clone(),
            db_path.clone(),
            state.accounts.clone(),
            state.switch_epoch,
            tx.clone(),
        );
    }

    let mut active_tick =
        tokio::time::interval(Duration::from_secs(state.config.active_poll_secs.max(1)));
    let mut pool_tick =
        tokio::time::interval(Duration::from_secs(state.config.pool_poll_secs.max(5)));
    active_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    pool_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    active_tick.tick().await;
    pool_tick.tick().await;

    terminal.draw(|f| render_ui(f, &mut state))?;

    loop {
        tokio::select! {
            Some(ev) = rx.recv() => {
                match ev {
                    AppEvent::Key(key) => {
                        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
                            state.should_quit = true;
                        } else {
                            match key.code {
                                KeyCode::Char('q') | KeyCode::Esc => {
                                    state.should_quit = true;
                                }
                                KeyCode::Char('j') | KeyCode::Down => {
                                    state.select_next();
                                }
                                KeyCode::Char('k') | KeyCode::Up => {
                                    state.select_prev();
                                }
                                KeyCode::Char('a') => {
                                    state.toggle_auto_switch();
                                }
                                KeyCode::Char('f') => {
                                    state.cycle_watch_family();
                                }
                                KeyCode::Char('n') => {
                                    trigger_next_best_switch(&client, &mut state, &db_path, &tx);
                                }
                                KeyCode::Char('r') => {
                                    if state.is_pool_polling {
                                        state.push_log("Refresh already in progress...");
                                    } else if !state.accounts.is_empty() {
                                        state.is_pool_polling = true;
                                        state.push_log("Refreshing all accounts concurrently...");
                                        spawn_pool_poll(
                                            client.clone(),
                                            db_path.clone(),
                                            state.accounts.clone(),
                                            state.switch_epoch,
                                            tx.clone(),
                                        );
                                    }
                                }
                                KeyCode::Enter | KeyCode::Char('s') => {
                                    if state.is_switching {
                                        state.push_log("Switch already in progress...");
                                    } else if let Some(target) = state.selected_account().cloned() {
                                        let from_email = state.active_account().map(|a| a.email.clone());
                                        state.is_switching = true;
                                        state.switch_epoch += 1;
                                        state.push_log(format!("Switching to {}...", target.email));
                                        spawn_switch(
                                            client.clone(),
                                            db_path.clone(),
                                            target,
                                            from_email,
                                            state.config.auto_resume,
                                            false,
                                            tx.clone(),
                                        );
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    AppEvent::PoolPolled { accounts, elapsed_ms, save_err, app_active_email, epoch } => {
                        state.is_pool_polling = false;
                        state.last_poll_ms = Some(elapsed_ms);
                        let count = accounts.len();
                        let active_override = if !state.is_switching && state.switch_epoch == epoch {
                            if let Some(ref email) = app_active_email {
                                let _ = db::set_active_by_email(&db_path, email);
                            }
                            app_active_email.as_deref()
                        } else {
                            None
                        };
                        state.apply_pool_results(accounts, active_override);
                        if let Some(err) = save_err {
                            state.push_log(format!("Polled {count} accounts in {elapsed_ms}ms (DB save err: {err})"));
                        } else {
                            state.push_log(format!("Polled {count} accounts concurrently in {elapsed_ms}ms"));
                        }
                        maybe_trigger_auto_switch(&client, &mut state, &db_path, &tx);
                    }
                    AppEvent::ActivePolled { account, elapsed_ms, save_err } => {
                        state.is_active_polling = false;
                        state.last_poll_ms = Some(elapsed_ms);
                        let email = account.email.clone();
                        state.apply_active_result(account);
                        if let Some(err) = save_err {
                            state.push_log(format!("Active poll {email} in {elapsed_ms}ms (DB err: {err})"));
                        } else {
                            state.push_log(format!("Active poll {email} in {elapsed_ms}ms"));
                        }
                        maybe_trigger_auto_switch(&client, &mut state, &db_path, &tx);
                    }
                    AppEvent::SwitchCompleted { target_id, from_email, is_auto, result } => {
                        state.is_switching = false;
                        match result {
                            Ok((sr, updated_acc)) => {
                                state.switch_epoch += 1;
                                if is_auto {
                                    if let Some(ref from) = from_email {
                                        state
                                            .drained_cooldowns
                                            .insert(from.to_ascii_lowercase(), Instant::now());
                                    }
                                }
                                state.apply_switch_success(&target_id, *updated_acc);
                                state.push_log(format!(
                                    "Switched -> {} in {}ms ({})",
                                    sr.switched_to, sr.elapsed_ms, sr.message
                                ));
                            }
                            Err(err) => {
                                state.failed_cooldowns.insert(target_id, Instant::now());
                                state.push_log(format!("Switch failed: {err}"));
                            }
                        }
                    }
                }
            }
            _ = active_tick.tick() => {
                if !state.is_active_polling && !state.is_switching {
                    if let Some(active) = state.active_account().cloned() {
                        state.is_active_polling = true;
                        spawn_active_poll(client.clone(), db_path.clone(), active, tx.clone());
                    }
                }
            }
            _ = pool_tick.tick() => {
                if !state.is_pool_polling && !state.is_switching && !state.accounts.is_empty() {
                    state.is_pool_polling = true;
                    spawn_pool_poll(
                        client.clone(),
                        db_path.clone(),
                        state.accounts.clone(),
                        state.switch_epoch,
                        tx.clone(),
                    );
                }
            }
        }

        if state.should_quit {
            break;
        }
        terminal.draw(|f| render_ui(f, &mut state))?;
    }

    running.store(false, Ordering::Relaxed);
    drop(terminal);
    let _ = input_handle.join();
    Ok(())
}

fn fmt_quota_bar(val: Option<f64>) -> String {
    let Some(v) = val else {
        return "     -    ".to_string();
    };
    let clamped = v.clamp(0.0, 100.0);
    let filled = ((clamped / 20.0).round() as usize).min(5);
    let empty = 5 - filled;
    let bar = format!("{}{}", "█".repeat(filled), "░".repeat(empty));
    format!("{bar} {clamped:3.0}%")
}

fn format_reset_countdown_at(reset: Option<&str>, now: DateTime<Utc>) -> String {
    let Some(raw) = reset else {
        return "-".to_string();
    };
    let Ok(dt) = DateTime::parse_from_rfc3339(raw) else {
        return "-".to_string();
    };
    let secs = dt.with_timezone(&Utc).signed_duration_since(now).num_seconds();
    if secs <= 0 {
        return "now".to_string();
    }
    let mins = secs / 60;
    if mins >= 24 * 60 {
        let days = mins / (24 * 60);
        let hours = (mins % (24 * 60)) / 60;
        format!("{days}d{hours}h")
    } else if mins >= 60 {
        let hours = mins / 60;
        let rem_m = mins % 60;
        format!("{hours}h{rem_m}m")
    } else {
        format!("{mins}m")
    }
}

fn quota_color(val: Option<f64>) -> Color {
    match val {
        Some(v) if v > 50.0 => Color::Green,
        Some(v) if v >= 15.0 => Color::Yellow,
        Some(_) => Color::Red,
        None => Color::DarkGray,
    }
}

fn status_style(status: &AccountStatus) -> Style {
    match status {
        AccountStatus::Ready => Style::default().fg(Color::Green).add_modifier(Modifier::BOLD),
        AccountStatus::ValidationRequired | AccountStatus::Expired | AccountStatus::Forbidden => {
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
        }
        AccountStatus::RateLimited => Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
        AccountStatus::Unknown => Style::default().fg(Color::DarkGray),
    }
}

fn tier_style(tier: &AccountTier) -> Style {
    match tier {
        AccountTier::Ultra => Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
        AccountTier::Pro => Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
        AccountTier::Free => Style::default().fg(Color::Gray),
        AccountTier::Unknown => Style::default().fg(Color::DarkGray),
    }
}

fn family_color(family: WatchFamily) -> Color {
    match family {
        WatchFamily::Both => Color::Cyan,
        WatchFamily::Gemini => Color::Blue,
        WatchFamily::Claude => Color::Magenta,
    }
}

fn render_ui(f: &mut ratatui::Frame, state: &mut AppState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(4),
            Constraint::Length(6),
        ])
        .split(f.area());

    render_summary_bar(f, chunks[0], state);
    render_accounts_table(f, chunks[1], state);
    render_detail_bar(f, chunks[2], state);
    render_footer(f, chunks[3], state);
}

fn render_summary_bar(f: &mut ratatui::Frame, area: Rect, state: &AppState) {
    let active_email = state
        .active_account()
        .map(|a| a.email.as_str())
        .unwrap_or("none");
    let (ready, blocked) = state.ready_blocked_counts();
    let total = state.accounts.len();

    let (auto_label, auto_color) = if state.config.auto_switch {
        ("ON", Color::Green)
    } else {
        ("OFF", Color::Yellow)
    };

    let poll_str = match (state.is_pool_polling || state.is_active_polling, state.last_poll_ms) {
        (true, Some(ms)) => format!("{ms}ms (polling...)"),
        (true, None) => "polling...".to_string(),
        (false, Some(ms)) => format!("{ms}ms"),
        (false, None) => "-".to_string(),
    };

    let mut spans = vec![
        Span::styled(" Active: ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            active_email,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  |  "),
        Span::styled(
            format!("READY: {ready}"),
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("/"),
        Span::styled(
            format!("BLK: {blocked}"),
            Style::default().fg(if blocked > 0 { Color::Red } else { Color::DarkGray }),
        ),
        Span::styled(
            format!(" ({total})"),
            Style::default().fg(Color::DarkGray),
        ),
        Span::raw("  |  Auto: "),
        Span::styled(
            auto_label,
            Style::default().fg(auto_color).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  |  Family: "),
        Span::styled(
            state.config.watch_family.to_string(),
            Style::default()
                .fg(family_color(state.config.watch_family))
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  |  Poll: "),
        Span::styled(poll_str, Style::default().fg(Color::White)),
    ];

    if state.is_switching {
        spans.push(Span::raw("  |  "));
        spans.push(Span::styled(
            "SWITCHING...",
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let summary = Paragraph::new(Line::from(spans)).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" gravity-switch ")
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(summary, area);
}

fn render_accounts_table(f: &mut ratatui::Frame, area: Rect, state: &mut AppState) {
    let header_cells = [
        "",
        "Email",
        "Tier",
        "Status",
        "GEM 5H",
        "GEM WK",
        "CLD 5H",
        "CLD WK",
    ]
    .into_iter()
    .map(|h| {
        Cell::from(h).style(
            Style::default()
                .fg(Color::White)
                .add_modifier(Modifier::BOLD),
        )
    });
    let header = Row::new(header_cells)
        .style(Style::default().bg(Color::DarkGray))
        .height(1);

    let rows = state.accounts.iter().map(|acc| {
        let marker = if acc.is_active { "*" } else { " " };
        let marker_style = if acc.is_active {
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
        };

        let tier = acc.tier();
        let g5 = acc.gemini_5h();
        let gw = acc.gemini_weekly();
        let c5 = acc.claude_5h();
        let cw = acc.claude_weekly();

        let email_style = if acc.is_active {
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };

        Row::new(vec![
            Cell::from(marker).style(marker_style),
            Cell::from(acc.email.as_str()).style(email_style),
            Cell::from(tier.to_string()).style(tier_style(&tier)),
            Cell::from(acc.status.to_string()).style(status_style(&acc.status)),
            Cell::from(fmt_quota_bar(g5)).style(Style::default().fg(quota_color(g5))),
            Cell::from(fmt_quota_bar(gw)).style(Style::default().fg(quota_color(gw))),
            Cell::from(fmt_quota_bar(c5)).style(Style::default().fg(quota_color(c5))),
            Cell::from(fmt_quota_bar(cw)).style(Style::default().fg(quota_color(cw))),
        ])
    });

    let table = Table::new(
        rows,
        [
            Constraint::Length(2),
            Constraint::Min(24),
            Constraint::Length(7),
            Constraint::Length(20),
            Constraint::Length(11),
            Constraint::Length(11),
            Constraint::Length(11),
            Constraint::Length(11),
        ],
    )
    .header(header)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Accounts ")
            .border_style(Style::default().fg(Color::DarkGray)),
    )
    .row_highlight_style(
        Style::default()
            .bg(Color::Rgb(35, 45, 65))
            .add_modifier(Modifier::BOLD),
    )
    .highlight_symbol("> ");

    f.render_stateful_widget(table, area, &mut state.table_state);
}

fn render_detail_bar(f: &mut ratatui::Frame, area: Rect, state: &AppState) {
    let now = Utc::now();
    let lines = if let Some(acc) = state.selected_account() {
        let q = acc.quota.as_ref();
        let g5_r = format_reset_countdown_at(q.and_then(|s| s.gemini_5h_reset.as_deref()), now);
        let gw_r = format_reset_countdown_at(q.and_then(|s| s.gemini_weekly_reset.as_deref()), now);
        let c5_r = format_reset_countdown_at(q.and_then(|s| s.claude_5h_reset.as_deref()), now);
        let cw_r = format_reset_countdown_at(q.and_then(|s| s.claude_weekly_reset.as_deref()), now);

        let line1 = Line::from(vec![
            Span::styled(" Resets: ", Style::default().fg(Color::DarkGray)),
            Span::styled("GEM 5H ", Style::default().fg(Color::Gray)),
            Span::styled(g5_r, Style::default().fg(Color::Cyan)),
            Span::raw("  |  "),
            Span::styled("GEM WK ", Style::default().fg(Color::Gray)),
            Span::styled(gw_r, Style::default().fg(Color::Cyan)),
            Span::raw("  |  "),
            Span::styled("CLD 5H ", Style::default().fg(Color::Gray)),
            Span::styled(c5_r, Style::default().fg(Color::Magenta)),
            Span::raw("  |  "),
            Span::styled("CLD WK ", Style::default().fg(Color::Gray)),
            Span::styled(cw_r, Style::default().fg(Color::Magenta)),
        ]);

        let reason = acc
            .status_reason
            .as_deref()
            .or_else(|| q.and_then(|s| s.status_reason.as_deref()));

        let line2 = if matches!(
            acc.status,
            AccountStatus::ValidationRequired
                | AccountStatus::Expired
                | AccountStatus::Unknown
                | AccountStatus::RateLimited
                | AccountStatus::Forbidden
        ) {
            let reason_text = reason.unwrap_or("No details");
            Line::from(vec![
                Span::styled(" Reason: ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!("{} — {}", acc.status, reason_text),
                    status_style(&acc.status),
                ),
            ])
        } else if let Some(r) = reason {
            Line::from(vec![
                Span::styled(" Note: ", Style::default().fg(Color::DarkGray)),
                Span::styled(r, Style::default().fg(Color::Gray)),
            ])
        } else {
            Line::from(vec![
                Span::styled(" Selected: ", Style::default().fg(Color::DarkGray)),
                Span::styled(&acc.email, Style::default().fg(Color::White)),
                Span::styled(" (READY)", Style::default().fg(Color::Green)),
            ])
        };

        vec![line1, line2]
    } else {
        vec![Line::from(Span::styled(
            " No account selected",
            Style::default().fg(Color::DarkGray),
        ))]
    };

    let detail = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Selected Account ")
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(detail, area);
}

fn render_footer(f: &mut ratatui::Frame, area: Rect, state: &AppState) {
    let mut lines: Vec<Line> = Vec::with_capacity(4);
    lines.push(Line::from(vec![
        Span::styled("[j/k ↑/↓]", Style::default().fg(Color::Cyan)),
        Span::raw(" Select  "),
        Span::styled("[Enter/s]", Style::default().fg(Color::Cyan)),
        Span::raw(" Switch  "),
        Span::styled("[n]", Style::default().fg(Color::Cyan)),
        Span::raw(" Next-Best  "),
        Span::styled("[f]", Style::default().fg(Color::Cyan)),
        Span::raw(" Family  "),
        Span::styled("[r]", Style::default().fg(Color::Cyan)),
        Span::raw(" Refresh  "),
        Span::styled("[a]", Style::default().fg(Color::Cyan)),
        Span::raw(" Auto  "),
        Span::styled("[q]", Style::default().fg(Color::Cyan)),
        Span::raw(" Quit"),
    ]));

    let skip = state.logs.len().saturating_sub(3);
    for entry in state.logs.iter().skip(skip) {
        lines.push(Line::from(Span::styled(
            entry.as_str(),
            Style::default().fg(Color::Gray),
        )));
    }

    let footer = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" Status & Logs ")
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    f.render_widget(footer, area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{QuotaSnapshot, TokenData};
    use chrono::Duration as ChronoDuration;

    fn make_account(id: &str, email: &str, status: AccountStatus, is_active: bool) -> Account {
        Account {
            id: id.to_string(),
            email: email.to_string(),
            token: TokenData::default(),
            quota: Some(QuotaSnapshot {
                gemini_5h_pct: Some(80.0),
                gemini_weekly_pct: Some(60.0),
                claude_5h_pct: Some(40.0),
                claude_weekly_pct: Some(10.0),
                tier: AccountTier::Pro,
                ..Default::default()
            }),
            status,
            status_reason: None,
            is_active,
        }
    }

    #[test]
    fn test_app_state_navigation_and_toggles() {
        let accounts = vec![
            make_account("1", "a@example.com", AccountStatus::Ready, true),
            make_account("2", "b@example.com", AccountStatus::ValidationRequired, false),
            make_account("3", "c@example.com", AccountStatus::Expired, false),
        ];
        let mut state = AppState::new(accounts, DaemonConfig::default());

        assert_eq!(state.table_state.selected(), Some(0));
        assert_eq!(state.ready_blocked_counts(), (1, 2));

        state.select_next();
        assert_eq!(state.table_state.selected(), Some(1));
        state.select_next();
        assert_eq!(state.table_state.selected(), Some(2));
        state.select_next();
        assert_eq!(state.table_state.selected(), Some(0));

        state.select_prev();
        assert_eq!(state.table_state.selected(), Some(2));

        assert!(state.config.auto_switch);
        state.toggle_auto_switch();
        assert!(!state.config.auto_switch);

        assert_eq!(state.config.watch_family, WatchFamily::Both);
        state.cycle_watch_family();
        assert_eq!(state.config.watch_family, WatchFamily::Gemini);
        state.cycle_watch_family();
        assert_eq!(state.config.watch_family, WatchFamily::Claude);
        state.cycle_watch_family();
        assert_eq!(state.config.watch_family, WatchFamily::Both);
    }

    #[test]
    fn test_formatting_bars_colors_and_resets() {
        assert_eq!(fmt_quota_bar(Some(100.0)), "█████ 100%");
        assert_eq!(fmt_quota_bar(Some(80.0)), "████░  80%");
        assert_eq!(fmt_quota_bar(Some(0.0)), "░░░░░   0%");
        assert_eq!(fmt_quota_bar(None), "     -    ");

        assert_eq!(quota_color(Some(51.0)), Color::Green);
        assert_eq!(quota_color(Some(50.0)), Color::Yellow);
        assert_eq!(quota_color(Some(15.0)), Color::Yellow);
        assert_eq!(quota_color(Some(14.9)), Color::Red);
        assert_eq!(quota_color(None), Color::DarkGray);

        let now = Utc::now();
        let in_3h = (now + ChronoDuration::minutes(213)).to_rfc3339();
        assert_eq!(format_reset_countdown_at(Some(&in_3h), now), "3h33m");
        let in_6d = (now + ChronoDuration::hours(6 * 24 + 3)).to_rfc3339();
        assert_eq!(format_reset_countdown_at(Some(&in_6d), now), "6d3h");
        let past = (now - ChronoDuration::minutes(5)).to_rfc3339();
        assert_eq!(format_reset_countdown_at(Some(&past), now), "now");
        assert_eq!(format_reset_countdown_at(None, now), "-");
    }
}
